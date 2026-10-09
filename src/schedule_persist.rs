//! Scheduler persistence across full restarts (`--state-file`).
//!
//! Opt-in: without `--state-file PATH` nothing here runs and behaviour is
//! exactly as before. With it:
//!
//! - An advisory flock on `PATH.lock` guards against two tttt instances
//!   sharing one path; if the lock is held we run WITHOUT persistence and
//!   never crash.
//! - Every change to the cron/reminder set (create/delete/cancel, a reminder
//!   firing, a cron firing that moves next_fire) rewrites the file atomically
//!   (`PATH.tmp` → fsync file → rename → fsync directory).
//! - On a fresh start the file is loaded; reminders due while tttt was down
//!   fire once after the startup grace period (target session output-idle for
//!   10 s, or 90 s after start at most) with a "[late ..., was due ...]"
//!   prefix, unless they are older than `--late-reminder-max`, in which case
//!   they are reported in one "[missed while down]" inject. Overdue crons
//!   fire exactly once, then continue on their normal interval.
//! - After an execv live reload the SavedState WINS and the file is not read;
//!   it is rewritten from the restored set instead.

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tttt_pty::{PtyBackend, SessionManager};
use tttt_scheduler::{
    PersistedCron, PersistedReminder, PersistedState, Reminder, Scheduler, SchedulerEvent,
    STATE_VERSION,
};

/// A late/overdue fire is held until the target session has been quiet for
/// this long (the restarted agent may still be booting).
pub(crate) const GRACE_IDLE_SECS: u64 = 10;
/// ...but never held longer than this after start.
pub(crate) const GRACE_MAX_SECS: u64 = 90;

/// Which persistence work a startup should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersistStartup {
    /// No `--state-file`: nothing to do.
    Disabled,
    /// Fresh start: take the lock, load the file, classify late/missed/overdue.
    Fresh,
    /// execv reload: take the lock, do NOT read the file (SavedState wins);
    /// the file is rewritten from the restored set.
    Reload,
}

pub(crate) fn startup_mode(state_file: Option<&Path>, restored: bool) -> PersistStartup {
    match state_file {
        None => PersistStartup::Disabled,
        Some(_) if restored => PersistStartup::Reload,
        Some(_) => PersistStartup::Fresh,
    }
}

/// Result of reading the state file at startup.
pub(crate) enum LoadFileResult {
    Missing,
    Loaded(PersistedState),
    /// Unreadable/corrupt/unsupported: renamed to `PATH.bad-<epoch>`, start empty.
    Corrupt,
}

/// Owns the advisory lock on `PATH.lock` and knows how to write the state
/// file atomically. Held for the whole process lifetime; dropping it releases
/// the lock.
pub(crate) struct PersistHandle {
    path: PathBuf,
    _lock_file: std::fs::File,
    /// Last mutation count written to the file.
    pub(crate) last_saved_mutation: Option<u64>,
    /// Set when the file must be rewritten even though the scheduler's
    /// mutation count did not change (e.g. after loading, or when pending
    /// startup items were consumed).
    pub(crate) dirty: bool,
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}.{}", path.display(), suffix))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Convert a wall-clock fire time into a process-local `Instant`. Times in
/// the past (e.g. a reminder that came due during a reload) saturate to now
/// so they fire on the first tick instead of never.
pub(crate) fn instant_for_unix(unix: u64) -> Instant {
    let now = unix_now();
    if unix > now {
        Instant::now() + Duration::from_secs(unix - now)
    } else {
        Instant::now()
    }
}

impl PersistHandle {
    /// Take an exclusive, non-blocking flock on `PATH.lock`. Returns `None`
    /// when the lock is held (another tttt uses the same path) — the caller
    /// then runs without persistence. Never crashes.
    pub(crate) fn acquire(path: &Path) -> Option<PersistHandle> {
        let lock_path = suffixed(path, "lock");
        let file = match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(f) => f,
            Err(e) => {
                eprintln!(
                    "Warning: cannot open state lock {}: {} — running WITHOUT persistence",
                    lock_path.display(),
                    e
                );
                return None;
            }
        };
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            eprintln!(
                "Warning: state file lock {} is held by another tttt instance — running WITHOUT persistence",
                lock_path.display()
            );
            return None;
        }
        Some(PersistHandle {
            path: path.to_path_buf(),
            _lock_file: file,
            last_saved_mutation: None,
            dirty: true,
        })
    }

    /// Atomic write: `PATH.tmp` → fsync file → rename → fsync directory.
    /// Failures are logged, never fatal.
    pub(crate) fn write_state(&self, state: &PersistedState) {
        let json = match serde_json::to_string_pretty(state) {
            Ok(j) => j,
            Err(e) => {
                eprintln!(
                    "Warning: cannot serialize state file {}: {}",
                    self.path.display(),
                    e
                );
                return;
            }
        };
        let result = (|| -> std::io::Result<()> {
            use std::io::Write;
            let tmp = suffixed(&self.path, "tmp");
            {
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(json.as_bytes())?;
                f.sync_all()?;
            }
            std::fs::rename(&tmp, &self.path)?;
            if let Some(parent) = self.path.parent() {
                if let Ok(dir) = std::fs::File::open(parent) {
                    let _ = dir.sync_all();
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            eprintln!(
                "Warning: failed to write state file {}: {} — continuing without it",
                self.path.display(),
                e
            );
        }
    }

    /// Read the state file, applying the corrupt-file policy.
    pub(crate) fn load_state(&self) -> LoadFileResult {
        let bytes = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LoadFileResult::Missing,
            Err(e) => {
                eprintln!(
                    "Warning: cannot read state file {}: {} — treating it as corrupt",
                    self.path.display(),
                    e
                );
                self.quarantine_corrupt();
                return LoadFileResult::Corrupt;
            }
        };
        match serde_json::from_slice::<PersistedState>(&bytes) {
            Ok(state) if state.version <= STATE_VERSION => LoadFileResult::Loaded(state),
            Ok(state) => {
                eprintln!(
                    "Warning: state file {} has unsupported version {} (supported: <= {}) — treating it as corrupt",
                    self.path.display(),
                    state.version,
                    STATE_VERSION
                );
                self.quarantine_corrupt();
                LoadFileResult::Corrupt
            }
            Err(e) => {
                eprintln!(
                    "Warning: state file {} is corrupt ({}) — renamed aside, starting empty",
                    self.path.display(),
                    e
                );
                self.quarantine_corrupt();
                LoadFileResult::Corrupt
            }
        }
    }

    /// Rename a corrupt file to `PATH.bad-<epoch>` so the next start is empty
    /// but nothing is silently destroyed.
    fn quarantine_corrupt(&self) {
        let bad = suffixed(&self.path, &format!("bad-{}", unix_now()));
        match std::fs::rename(&self.path, &bad) {
            Ok(()) => eprintln!("Warning: corrupt state file moved to {}", bad.display()),
            Err(e) => eprintln!(
                "Warning: could not move corrupt state file {} aside: {}",
                self.path.display(),
                e
            ),
        }
    }
}

/// Work queued at startup: late reminder fires, overdue cron fires, and the
/// combined "[missed while down]" summary. Each is released once the startup
/// grace period passes for its target session.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PendingStartupItem {
    /// Reminder due while down (within --late-reminder-max): fire once with
    /// the "[late ..., was due ...]" prefix.
    LateReminder {
        entry: PersistedReminder,
        lateness_secs: u64,
    },
    /// Cron whose next_fire passed while down: fire once on the normal path,
    /// then re-arm it on its normal interval.
    OverdueCron { entry: PersistedCron },
    /// One combined inject listing ids + messages of reminders that were NOT
    /// fired (too late, or target session changed identity).
    MissedSummary { text: String, target: Option<String> },
}

impl PendingStartupItem {
    /// The session this item wants to be delivered to, before first-session
    /// fallback.
    pub(crate) fn target_session(&self) -> Option<&str> {
        match self {
            PendingStartupItem::LateReminder { entry, .. } => entry.session_id.as_deref(),
            PendingStartupItem::OverdueCron { entry } => entry.session_id.as_deref(),
            PendingStartupItem::MissedSummary { target, .. } => target.as_deref(),
        }
    }

    /// Grace rule: ready when the target session has been output-idle for
    /// `GRACE_IDLE_SECS`, or `GRACE_MAX_SECS` after start at most.
    /// `output_idle` is the target session's seconds since its last output
    /// (`None` when the session does not exist).
    pub(crate) fn is_ready(&self, now: Instant, started: Instant, output_idle: Option<f64>) -> bool {
        if now.duration_since(started) >= Duration::from_secs(GRACE_MAX_SECS) {
            return true;
        }
        matches!(output_idle, Some(idle) if idle >= GRACE_IDLE_SECS as f64)
    }

    /// The wall-clock entry this item contributes to the state file while it
    /// is still pending (so a crash before delivery re-classifies it the same
    /// way on the next start). `None` for consumed summaries.
    pub(crate) fn persisted_entry(&self) -> Option<PersistedStateEntry> {
        match self {
            PendingStartupItem::LateReminder { entry, .. } => {
                Some(PersistedStateEntry::Reminder(entry.clone()))
            }
            PendingStartupItem::OverdueCron { entry } => {
                Some(PersistedStateEntry::Cron(entry.clone()))
            }
            PendingStartupItem::MissedSummary { .. } => None,
        }
    }
}

pub(crate) enum PersistedStateEntry {
    Reminder(PersistedReminder),
    Cron(PersistedCron),
}

/// Partition pending startup items into (still-waiting, ready-to-deliver).
pub(crate) fn split_ready(
    items: Vec<PendingStartupItem>,
    now: Instant,
    started: Instant,
    mut output_idle: impl FnMut(Option<&str>) -> Option<f64>,
) -> (Vec<PendingStartupItem>, Vec<PendingStartupItem>) {
    let mut waiting = Vec::new();
    let mut ready = Vec::new();
    for item in items {
        let idle = output_idle(item.target_session());
        if item.is_ready(now, started, idle) {
            ready.push(item);
        } else {
            waiting.push(item);
        }
    }
    (waiting, ready)
}

/// "[late 13h02m, was due 2026-10-09 19:57] " — the prefix tells the reader
/// both how late the fire is AND when it was originally due, so a stale
/// action is recognisable at a glance.
pub(crate) fn late_prefix(lateness_secs: u64, was_due_unix: u64) -> String {
    format!(
        "[late {}, was due {}] ",
        format_lateness(lateness_secs),
        format_due_unix(was_due_unix)
    )
}

pub(crate) fn format_lateness(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}s", secs)
    }
}

pub(crate) fn format_due_unix(unix: u64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(unix as i64, 0).single() {
        Some(t) => t.format("%Y-%m-%d %H:%M").to_string(),
        None => format!("{unix}"),
    }
}

/// The single inject listing reminders that will NOT be fired.
pub(crate) fn missed_summary_text(items: &[(String, String)]) -> String {
    let list: Vec<String> = items
        .iter()
        .map(|(id, msg)| format!("{id} ({msg})"))
        .collect();
    format!("[missed while down] {}", list.join("; "))
}

/// True when the target session still exists but now runs a different
/// command. A session that no longer exists behaves like `None` (first
/// session) instead — the same fallback `CronJob` already uses.
pub(crate) fn session_identity_changed(
    session_id: &Option<String>,
    saved_command: &Option<String>,
    command_of: &mut impl FnMut(&str) -> Option<String>,
) -> bool {
    let (Some(id), Some(saved)) = (session_id, saved_command) else {
        return false;
    };
    match command_of(id) {
        None => false,
        Some(live) => live != *saved,
    }
}

/// Everything a startup needs to remember about persistence.
pub(crate) struct PersistSetup {
    pub handle: Option<PersistHandle>,
    pub pending: Vec<PendingStartupItem>,
}

/// Startup entry point, shared by the fresh-start and reload paths so both
/// are unit-testable.
///
/// - `state_file == None` → disabled, nothing is read or written.
/// - `restored == true` (execv reload) → lock only; the file is NOT read
///   (SavedState wins) and will be rewritten from the restored set.
/// - otherwise → lock, load, restore future entries into the scheduler with
///   their original ids, and build the pending late/overdue/missed items.
pub(crate) fn setup_persistence<B: PtyBackend>(
    state_file: Option<&Path>,
    restored: bool,
    sched: &Arc<Mutex<Scheduler>>,
    sessions: &Arc<Mutex<SessionManager<B>>>,
    late_max_secs: u64,
) -> PersistSetup {
    if startup_mode(state_file, restored) == PersistStartup::Disabled {
        return PersistSetup {
            handle: None,
            pending: Vec::new(),
        };
    }
    let Some(path) = state_file else {
        return PersistSetup {
            handle: None,
            pending: Vec::new(),
        };
    };
    let Some(handle) = PersistHandle::acquire(path) else {
        // Lock held: run without persistence, never crash.
        return PersistSetup {
            handle: None,
            pending: Vec::new(),
        };
    };

    if restored {
        // SavedState wins: the state file is NOT read here. It is rewritten
        // from the restored set on the first event-loop pass (the restore
        // calls bump the scheduler's mutation count).
        return PersistSetup {
            handle: Some(handle),
            pending: Vec::new(),
        };
    }

    let state = match handle.load_state() {
        LoadFileResult::Loaded(state) => state,
        LoadFileResult::Missing | LoadFileResult::Corrupt => {
            return PersistSetup {
                handle: Some(handle),
                pending: Vec::new(),
            };
        }
    };

    let outcome = sched.lock().unwrap().load_persisted(&state, late_max_secs);

    let mut command_of = |id: &str| -> Option<String> {
        let mgr = sessions.lock().unwrap();
        mgr.get(id).ok().map(|s| s.metadata().command)
    };

    // Everything that will NOT fire, for the single "[missed while down]"
    // inject: reminders beyond --late-reminder-max, plus late reminders whose
    // target session changed identity.
    let mut missed: Vec<(String, String)> = outcome
        .missed
        .into_iter()
        .map(|m| (m.id, m.message))
        .collect();

    let mut pending: Vec<PendingStartupItem> = Vec::new();

    for late in outcome.late {
        if session_identity_changed(&late.reminder.session_id, &late.session_command, &mut command_of)
        {
            missed.push((late.reminder.id.clone(), late.reminder.message.clone()));
        } else {
            pending.push(PendingStartupItem::LateReminder {
                entry: PersistedReminder {
                    id: late.reminder.id,
                    message: late.reminder.message,
                    session_id: late.reminder.session_id,
                    session_command: late.session_command,
                    fire_at_unix: late.was_due_unix,
                },
                lateness_secs: late.lateness_secs,
            });
        }
    }

    for mut entry in outcome.overdue_crons {
        if session_identity_changed(&entry.session_id, &entry.session_command, &mut command_of) {
            // A cron aimed at a session that now runs something else: deliver
            // like session None (first session) instead.
            entry.session_id = None;
        }
        pending.push(PendingStartupItem::OverdueCron { entry });
    }

    // Group all missed reminders into ONE inject (per target session; with
    // the usual single-session setup that is exactly one inject).
    if !missed.is_empty() {
        // Missed entries are informational only — always report them to the
        // first session, never to a session whose identity changed.
        let target = {
            let mgr = sessions.lock().unwrap();
            mgr.list().first().map(|m| m.id.clone())
        };
        pending.push(PendingStartupItem::MissedSummary {
            text: missed_summary_text(&missed),
            target,
        });
    }

    // The loaded set changed shape (missed entries consumed, late entries
    // re-serialized with their original due times): rewrite eagerly.
    let mut handle = handle;
    handle.dirty = true;
    PersistSetup {
        handle: Some(handle),
        pending,
    }
}

/// Rewrite the state file when the scheduler's mutation count changed or a
/// dirty flag was set. The snapshot is the scheduler's live set plus any
/// pending startup items (late reminders / overdue crons that have not been
/// delivered yet keep their original wall-clock times, so a crash before
/// delivery re-classifies them consistently on the next start). Without a
/// handle (no flag, or lock held) nothing is ever written.
pub(crate) fn maybe_write_state<B: PtyBackend>(
    handle: &mut Option<PersistHandle>,
    sched: &Arc<Mutex<Scheduler>>,
    sessions: &Arc<Mutex<SessionManager<B>>>,
    pending: &[PendingStartupItem],
) {
    let Some(h) = handle.as_mut() else {
        return;
    };
    let mutation = sched.lock().unwrap().mutation_count();
    if !h.dirty && h.last_saved_mutation == Some(mutation) {
        return;
    }
    let mut state = sched.lock().unwrap().to_persisted();
    {
        let mgr = sessions.lock().unwrap();
        let command_of = |id: &str| mgr.get(id).ok().map(|s| s.metadata().command);
        for r in &mut state.reminders {
            if let Some(sid) = &r.session_id {
                r.session_command = command_of(sid);
            }
        }
        for c in &mut state.crons {
            if let Some(sid) = &c.session_id {
                c.session_command = command_of(sid);
            }
        }
    }
    for item in pending {
        match item.persisted_entry() {
            Some(PersistedStateEntry::Reminder(r)) => state.reminders.push(r),
            Some(PersistedStateEntry::Cron(c)) => state.crons.push(c),
            None => {}
        }
    }
    h.write_state(&state);
    h.last_saved_mutation = Some(mutation);
    h.dirty = false;
}

/// Build the reminder event for a late fire, with the lateness prefix.
pub(crate) fn late_reminder_event(entry: &PersistedReminder, lateness_secs: u64) -> SchedulerEvent {
    let message = format!(
        "{}{}",
        late_prefix(lateness_secs, entry.fire_at_unix),
        entry.message
    );
    SchedulerEvent::ReminderFired(Reminder {
        id: entry.id.clone(),
        message,
        session_id: entry.session_id.clone(),
        fire_at: None,
    })
}

/// Build the cron job for an overdue fire (delivered once through the normal
/// path, then re-armed on its interval via `Scheduler::arm_cron`).
pub(crate) fn overdue_cron_job(entry: &PersistedCron) -> tttt_scheduler::CronJob {
    tttt_scheduler::CronJob {
        id: entry.id.clone(),
        expression: entry.expression.clone(),
        command: entry.command.clone(),
        session_id: entry.session_id.clone(),
        if_busy: entry.if_busy,
        interval: None,
        next_fire: None,
    }
}
