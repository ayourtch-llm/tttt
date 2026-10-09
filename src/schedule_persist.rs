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
//!   are inserted into the scheduler HELD (visible in reminder_list with the
//!   "[late ..., was due ...]" prefix and cancellable) and overdue crons are
//!   inserted HELD too (visible in cron_list, deletable — a delete cancels
//!   the held fire). Held entries are released by the app once the target
//!   session has been output-idle for 10 s, or 90 s after start at most: a
//!   late reminder fires once with the "[late ..., was due ...]" prefix, an
//!   overdue cron fires exactly once and then continues on its normal
//!   interval. Reminders older than `--late-reminder-max` are NOT fired;
//!   they are reported in one "[missed while down]" inject.
//! - When `--inject-file` is configured (FIX1b/FIX1c), held items for the
//!   root session are released only after the STARTUP inject has actually
//!   been typed into that session AND the agent has called the
//!   `tttt_startup_done` MCP tool (typing is not processing: the agent may
//!   still be reading its handoff). If the tool is never called, a fallback
//!   releases the items 1800 s after the typing. Missing file, failed
//!   delivery, items for other sessions and no-flag setups keep the plain
//!   rule above.
//! - After an execv live reload the SavedState WINS and the file is not read;
//!   it is rewritten from the restored set instead. Held entries survive the
//!   reload with their hold state (the sessions never died, but the grace
//!   rule still protects the restarted agent's boot).

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tttt_pty::{PtyBackend, SessionManager};
use tttt_scheduler::{late_prefix, PersistedCron, PersistedReminder, PersistedState, Reminder, Scheduler, SchedulerEvent, STATE_VERSION};

/// A late/overdue fire is held until the target session has been quiet for
/// this long (the restarted agent may still be booting).
pub(crate) const GRACE_IDLE_SECS: u64 = 10;
/// ...but never held longer than this after start.
pub(crate) const GRACE_MAX_SECS: u64 = 90;
/// FIX1c: when the STARTUP gate is armed, a held item for the root session
/// is released when the agent calls `tttt_startup_done` — the explicit
/// startup-done signal, because typing the STARTUP line is not processing
/// (the agent may still be reading its handoff when a held cron arrives).
/// If the agent never calls the tool, this is the fallback: the item is
/// released this many seconds after the STARTUP line was typed (30 min),
/// so a crashed or wedged agent cannot hold scheduled work forever.
pub(crate) const GRACE_DONE_FALLBACK_SECS: u64 = 1800;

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

    /// FIX1c grace for a root item while the STARTUP gate is live: the item
    /// is released as soon as the agent has called `tttt_startup_done` (the
    /// explicit startup-done signal — immediately at the next scheduler
    /// pass, once). If the signal never comes, the fallback releases the
    /// item `GRACE_DONE_FALLBACK_SECS` after the STARTUP line was typed.
    /// The FIX1b 10 s output-idle rule is gone for this gated case: typing
    /// the handoff is not processing, the signal replaces it.
    fn is_ready_after_startup_inject(
        &self,
        now: Instant,
        delivered_at: Instant,
        done_at: Option<Instant>,
    ) -> bool {
        if let Some(done_at) = done_at {
            return now >= done_at;
        }
        now.saturating_duration_since(delivered_at) >= Duration::from_secs(GRACE_DONE_FALLBACK_SECS)
    }
}

/// FIX1b/FIX1c: the `--inject-file` STARTUP handoff, used to gate the release
/// of held startup items for the root session: a restored fire must not
/// reach the agent before the STARTUP inject (its handoff) has been typed,
/// and (FIX1c) not before the agent has signalled `tttt_startup_done`.
/// Items aimed at other sessions, and every fallback case (no inject-file,
/// missing file, failed delivery) keep today's rule.
pub(crate) struct StartupInjectGate {
    /// The session the STARTUP inject is typed into (the root session).
    pub root_session: String,
    /// The first session — the fallback target of items with no session id;
    /// needed to decide which items the gate applies to.
    pub fallback_session: Option<String>,
    /// When the STARTUP text was actually typed into `root_session`; `None`
    /// while the watcher is armed but the prompt has not matched yet.
    pub delivered_at: Option<Instant>,
    /// FIX1c: when the agent called `tttt_startup_done`; `None` until then.
    pub done_at: Option<Instant>,
}

/// Partition pending startup items into (still-waiting, ready-to-deliver).
///
/// With `gate` (FIX1b: `--inject-file` configured and its watcher armed),
/// items whose effective target is the root session are released only after
/// the STARTUP inject has actually been typed there (`delivered_at`) AND,
/// since FIX1c, the agent has called `tttt_startup_done` (`done_at`) — or,
/// if the signal never comes, `GRACE_DONE_FALLBACK_SECS` after the typing.
/// While the inject is still pending they wait with no cap. All other items
/// (other target sessions, or no gate at all) follow today's rule.
pub(crate) fn split_ready(
    items: Vec<PendingStartupItem>,
    now: Instant,
    started: Instant,
    gate: Option<&StartupInjectGate>,
    mut output_idle: impl FnMut(Option<&str>) -> Option<f64>,
) -> (Vec<PendingStartupItem>, Vec<PendingStartupItem>) {
    let mut waiting = Vec::new();
    let mut ready = Vec::new();
    for item in items {
        let idle = output_idle(item.target_session());
        if let Some(g) = gate {
            let for_root = match item.target_session() {
                None => g.fallback_session.as_deref() == Some(g.root_session.as_str()),
                Some(sid) => sid == g.root_session,
            };
            if for_root {
                match g.delivered_at {
                    // STARTUP not typed yet: hold, with no cap (the fallback
                    // counts from the delivery, which has not happened).
                    None => {
                        waiting.push(item);
                        continue;
                    }
                    Some(delivered_at) => {
                        if item.is_ready_after_startup_inject(now, delivered_at, g.done_at) {
                            ready.push(item);
                        } else {
                            waiting.push(item);
                        }
                        continue;
                    }
                }
            }
        }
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
///
/// The formatters live in the scheduler crate (`tttt_scheduler::late_prefix`
/// and friends) so the MCP reminder_list can show held entries with the same
/// prefix the delivery will use.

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
///   their original ids, insert late reminders and overdue crons into the
///   scheduler HELD (visible + cancellable during the grace window), and
///   build the pending items (only the missed summary: the held entries live
///   in the scheduler, not app-side).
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

    let outcome = {
        let mut s = sched.lock().unwrap();
        let outcome = s.load_persisted(&state, late_max_secs);
        // Loaded session ids that point nowhere behave like None (first
        // session); ids whose session now runs a different command are
        // handled per-entry below.
        let mgr = sessions.lock().unwrap();
        s.rewrite_missing_session_ids(|sid| mgr.exists(sid));
        drop(mgr);
        outcome
    };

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

    for late in outcome.late {
        if session_identity_changed(&late.reminder.session_id, &late.session_command, &mut command_of)
        {
            // A late reminder aimed at a session that now runs something
            // else must NOT fire: pull the held entry back out and report it
            // as missed instead.
            let _ = sched.lock().unwrap().remove_reminder(&late.reminder.id);
            missed.push((late.reminder.id.clone(), late.reminder.message.clone()));
        }
        // Otherwise the reminder stays held in the scheduler (a session id
        // that no longer exists was already rewritten to None above — the
        // same first-session fallback CronJob uses).
    }

    for entry in outcome.overdue_crons {
        if session_identity_changed(&entry.session_id, &entry.session_command, &mut command_of) {
            // A cron aimed at a session that now runs something else: deliver
            // like session None (first session) instead.
            sched.lock().unwrap().set_cron_session(&entry.id, None);
        }
        // Otherwise the cron stays held in the scheduler (missing-session
        // fallback already applied above).
    }

    // Group all missed reminders into ONE inject (per target session; with
    // the usual single-session setup that is exactly one inject).
    let mut pending: Vec<PendingStartupItem> = Vec::new();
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

    // The loaded set changed shape (missed entries consumed): rewrite eagerly.
    let mut handle = handle;
    handle.dirty = true;
    PersistSetup {
        handle: Some(handle),
        pending,
    }
}

/// Snapshot the scheduler's HELD startup entries (late reminders / overdue
/// crons restored while tttt was down) as pending items for the grace check.
/// The entries themselves stay in the scheduler — during the window they are
/// the single source of truth (visible to cron_list/reminder_list, deletable)
/// and delivery removes/arms them.
pub(crate) fn held_startup_items(sched: &Scheduler) -> Vec<PendingStartupItem> {
    let mut items = Vec::new();
    for (r, _) in sched.list_reminders(Instant::now()) {
        if let Some(hold) = &r.startup_hold {
            items.push(PendingStartupItem::LateReminder {
                entry: PersistedReminder {
                    id: r.id.clone(),
                    message: r.message.clone(),
                    session_id: r.session_id.clone(),
                    session_command: None,
                    fire_at_unix: hold.was_due_unix,
                    startup_hold: r.startup_hold.clone(),
                },
                lateness_secs: hold.lateness_secs,
            });
        }
    }
    for j in sched.list_cron() {
        if j.startup_hold {
            items.push(PendingStartupItem::OverdueCron {
                entry: PersistedCron {
                    id: j.id.clone(),
                    expression: j.expression.clone(),
                    command: j.command.clone(),
                    session_id: j.session_id.clone(),
                    session_command: None,
                    if_busy: j.if_busy,
                    next_fire_unix: sched.unix_now(),
                },
            });
        }
    }
    items
}

/// Rewrite the state file when the cron/reminder set changed. The snapshot is
/// the scheduler's live set, which INCLUDES the held startup entries (a late
/// reminder keeps its original wall-clock due time via its hold metadata, an
/// overdue cron keeps next_fire = now), so a crash before delivery
/// re-classifies them consistently on the next start. Without a handle (no
/// flag, or lock held) nothing is ever written.
pub(crate) fn maybe_write_state<B: PtyBackend>(
    handle: &mut Option<PersistHandle>,
    sched: &Arc<Mutex<Scheduler>>,
    sessions: &Arc<Mutex<SessionManager<B>>>,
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
        startup_hold: None,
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
        startup_hold: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tttt_pty::{MockPty, PtySession};
    use tttt_scheduler::{format_lateness, BusyPolicy, SchedulerEvent};

    fn now_unix() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn sessions_with(entries: &[(&str, &str)]) -> Arc<Mutex<SessionManager<MockPty>>> {
        let mut mgr = SessionManager::new();
        for (id, command) in entries {
            let session = PtySession::new(
                id.to_string(),
                MockPty::new(80, 24),
                command.to_string(),
                80,
                24,
            );
            mgr.add_session(session).unwrap();
        }
        Arc::new(Mutex::new(mgr))
    }

    fn future_reminder(id: &str, in_secs: i64) -> PersistedReminder {
        PersistedReminder {
            id: id.to_string(),
            message: format!("message {id}"),
            session_id: None,
            session_command: None,
            fire_at_unix: (now_unix() as i64 + in_secs) as u64,
            startup_hold: None,
        }
    }

    fn write_state_file(path: &Path, state: &PersistedState) {
        std::fs::write(path, serde_json::to_string_pretty(state).unwrap()).unwrap();
    }

    // --- startup mode decision ---

    #[test]
    fn startup_mode_disabled_fresh_or_reload() {
        assert_eq!(startup_mode(None, false), PersistStartup::Disabled);
        assert_eq!(startup_mode(None, true), PersistStartup::Disabled);
        assert_eq!(startup_mode(Some(Path::new("/tmp/s.json")), false), PersistStartup::Fresh);
        // After an execv reload the SavedState wins: the file is not read.
        assert_eq!(startup_mode(Some(Path::new("/tmp/s.json")), true), PersistStartup::Reload);
    }

    // --- save + load round trip through the real file ---

    #[test]
    fn save_and_load_round_trip_keeps_ids_messages_session_if_busy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        let sessions = sessions_with(&[("pty-1", "claude")]);

        // Build a live set and write it.
        {
            let mut s = sched.lock().unwrap();
            let e = Instant::now();
            s.add_reminder("hello".into(), Some("pty-1".into()), e + Duration::from_secs(120));
            s.add_reminder("plain".into(), None, e + Duration::from_secs(240));
            s.add_cron("*/5".into(), "check x".into(), Some("pty-1".into()), BusyPolicy::Wait, e)
                .unwrap();
        }
        let mut handle: Option<PersistHandle> = PersistHandle::acquire(&path);
        maybe_write_state(&mut handle, &sched, &sessions);
        assert!(path.exists(), "state file must be written");
        // Release the writer's flock before the fresh-start setup takes it.
        drop(handle);

        // The persisted entries carry the target session's command.
        let written: PersistedState = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.reminders.len(), 2);
        assert_eq!(written.crons.len(), 1);
        assert_eq!(written.reminders[0].session_command, Some("claude".into()));
        assert_eq!(written.reminders[1].session_command, None);
        assert_eq!(written.crons[0].session_command, Some("claude".into()));
        assert_eq!(written.crons[0].if_busy, BusyPolicy::Wait);

        // A fresh start with the same sessions restores everything with the
        // same ids.
        let sched2 = Arc::new(Mutex::new(Scheduler::new()));
        let setup = setup_persistence(Some(&path), false, &sched2, &sessions, 3600);
        assert!(setup.handle.is_some());
        assert!(setup.pending.is_empty(), "future entries are not pending");
        {
            let s = sched2.lock().unwrap();
            assert_eq!(s.reminder_count(), 2);
            assert_eq!(s.cron_count(), 1);
            let now = Instant::now();
            let reminders = s.list_reminders(now);
            let by_id: std::collections::HashMap<&str, &str> = reminders
                .iter()
                .map(|(r, _)| (r.id.as_str(), r.message.as_str()))
                .collect();
            assert_eq!(by_id.get("reminder-1").copied(), Some("hello"));
            assert_eq!(by_id.get("reminder-2").copied(), Some("plain"));
            let r1 = reminders.iter().find(|(r, _)| r.id == "reminder-1").unwrap();
            assert_eq!(r1.0.session_id, Some("pty-1".into()));
            let cron = s.list_cron()[0];
            assert_eq!(cron.id, "cron-1");
            assert_eq!(cron.expression, "*/5");
            assert_eq!(cron.command, "check x");
            assert_eq!(cron.session_id, Some("pty-1".into()));
            assert_eq!(cron.if_busy, BusyPolicy::Wait);
        }
    }

    // --- no flag -> no file written ---

    #[test]
    fn no_state_file_flag_means_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        let sessions = sessions_with(&[("pty-1", "claude")]);
        {
            let mut s = sched.lock().unwrap();
            let e = Instant::now();
            s.add_reminder("x".into(), None, e + Duration::from_secs(60));
            s.add_cron("10s".into(), "y".into(), None, BusyPolicy::Drop, e).unwrap();
        }
        let setup = setup_persistence(None, false, &sched, &sessions, 3600);
        assert!(setup.handle.is_none());
        assert!(setup.pending.is_empty());
        // Even an explicit write attempt with no handle is a no-op.
        let mut handle: Option<PersistHandle> = None;
        maybe_write_state(&mut handle, &sched, &sessions);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "no files at all");
    }

    // --- late reminder: fires once, with the [late] prefix ---

    #[test]
    fn late_reminder_is_held_in_scheduler_and_snapshot_keeps_original_due() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        let sessions = sessions_with(&[("pty-1", "claude")]);
        write_state_file(
            &path,
            &PersistedState {
                version: STATE_VERSION,
                next_reminder_id: 2,
                next_cron_id: 1,
                reminders: vec![PersistedReminder {
                    id: "reminder-1".into(),
                    message: "launch the GPU job".into(),
                    session_id: Some("pty-1".into()),
                    session_command: Some("claude".into()),
                    fire_at_unix: now_unix() - 1800, // 30 min late, within max
                    startup_hold: None,
                }],
                crons: vec![],
            },
        );

        let setup = setup_persistence(Some(&path), false, &sched, &sessions, 3600);
        assert_eq!(setup.pending.len(), 0, "the reminder lives in the scheduler, not app-side");
        // Visible in the scheduler (reminder_list during the grace window).
        let (held_message, held_session, hold) = {
            let s = sched.lock().unwrap();
            assert_eq!(s.reminder_count(), 1);
            let listed = s.list_reminders(Instant::now());
            let (held, _) = listed.iter().find(|(r, _)| r.id == "reminder-1").expect("visible");
            (
                held.message.clone(),
                held.session_id.clone(),
                held.startup_hold.clone(),
            )
        };
        assert_eq!(held_message, "launch the GPU job");
        assert_eq!(held_session, Some("pty-1".into()));
        assert!(hold.is_some());

        // The delivered message carries BOTH the lateness and the original
        // due time, then the original message.
        let entry = hold.as_ref().map(|h| PersistedReminder {
            id: "reminder-1".into(),
            message: held_message.clone(),
            session_id: held_session.clone(),
            session_command: None,
            fire_at_unix: h.was_due_unix,
            startup_hold: Some(h.clone()),
        }).unwrap();
        let lateness = hold.as_ref().unwrap().lateness_secs;
        assert!((1798..=1802).contains(&lateness));
        let event = late_reminder_event(&entry, 13 * 3600 + 2 * 60);
        match &event {
            SchedulerEvent::ReminderFired(r) => {
                assert_eq!(r.id, "reminder-1");
                assert!(r.message.starts_with("[late 13h02m, was due "), "prefix format: {}", r.message);
                assert!(r.message.contains("was due 20"), "contains a plausible due time");
                assert!(r.message.ends_with("launch the GPU job"));
                assert_eq!(r.session_id, Some("pty-1".into()));
            }
            other => panic!("expected ReminderFired, got {other:?}"),
        }

        // While held, the entry stays in the file with its ORIGINAL due
        // time (via the hold metadata), so a crash before delivery
        // re-classifies it the same way. Reuse the setup's handle — the
        // lock is already ours.
        let mut handle = setup.handle;
        maybe_write_state(&mut handle, &sched, &sessions);
        let written: PersistedState =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.reminders.len(), 1);
        assert_eq!(written.reminders[0].fire_at_unix, now_unix() - 1800);
        assert!(written.reminders[0].startup_hold.is_some());
    }

    #[test]
    fn lateness_and_due_formats_match_the_brief_example() {
        assert_eq!(format_lateness(13 * 3600 + 2 * 60), "13h02m");
        assert_eq!(format_lateness(5 * 60 + 3), "5m03s");
        assert_eq!(format_lateness(45), "45s");
        let prefix = late_prefix(13 * 3600 + 2 * 60, 1_760_000_000);
        assert!(prefix.starts_with("[late 13h02m, was due "), "{prefix}");
        assert!(prefix.ends_with("] "));
    }

    // --- overdue cron fires once, not N times (10 s interval down 1 h) ---

    #[test]
    fn overdue_ten_second_cron_down_an_hour_queues_exactly_one_fire() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        let sessions = sessions_with(&[("pty-1", "claude")]);
        write_state_file(
            &path,
            &PersistedState {
                version: STATE_VERSION,
                next_reminder_id: 1,
                next_cron_id: 2,
                reminders: vec![],
                crons: vec![PersistedCron {
                    id: "cron-1".into(),
                    expression: "10s".into(),
                    command: "ping".into(),
                    session_id: None,
                    session_command: None,
                    if_busy: BusyPolicy::Drop,
                    next_fire_unix: now_unix() - 3600, // 360 intervals missed
                }],
            },
        );

        let setup = setup_persistence(Some(&path), false, &sched, &sessions, 3600);
        assert_eq!(setup.pending.len(), 0, "the cron lives in the scheduler, not app-side");
        // Held in the scheduler with its original id: visible, not firing.
        {
            let mut s = sched.lock().unwrap();
            assert_eq!(s.cron_count(), 1);
            assert_eq!(s.list_cron()[0].id, "cron-1");
            assert!(s.list_cron()[0].startup_hold);
            let e = Instant::now();
            assert!(s.tick(e + Duration::from_secs(1)).is_empty());
            assert!(s.tick(e + Duration::from_secs(60)).is_empty());
        }

        // Simulate the delivery path: fire once, then re-arm, then confirm
        // the cron continues on its interval without bursting.
        {
            let mut s = sched.lock().unwrap();
            let e = Instant::now();
            let job = s.list_cron()[0].clone();
            // The single catch-up fire is delivered by the app (the held
            // item); arming schedules the NEXT fire one interval out.
            s.arm_cron(job, e).unwrap();
            assert!(s.tick(e + Duration::from_secs(1)).is_empty());
            assert_eq!(s.tick(e + Duration::from_secs(10)).len(), 1);
            assert!(s.tick(e + Duration::from_secs(15)).is_empty());
            assert_eq!(s.tick(e + Duration::from_secs(22)).len(), 1);
        }
    }

    // --- reminder beyond --late-reminder-max: single [missed while down] inject ---

    #[test]
    fn reminder_beyond_late_max_is_not_fired_and_reported_in_one_inject() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        let sessions = sessions_with(&[("pty-1", "claude")]);
        write_state_file(
            &path,
            &PersistedState {
                version: STATE_VERSION,
                next_reminder_id: 3,
                next_cron_id: 1,
                reminders: vec![
                    PersistedReminder {
                        id: "reminder-1".into(),
                        message: "check GPUs".into(),
                        session_id: Some("pty-1".into()),
                        session_command: Some("claude".into()),
                        fire_at_unix: now_unix() - 7200,
                        startup_hold: None,
                    },
                    PersistedReminder {
                        id: "reminder-2".into(),
                        message: "ping bob".into(),
                        session_id: None,
                        session_command: None,
                        fire_at_unix: now_unix() - 100_000,
                        startup_hold: None,
                    },
                    // A future one, unaffected by the missed ones.
                    future_reminder("reminder-3", 300),
                ],
                crons: vec![],
            },
        );

        let setup = setup_persistence(Some(&path), false, &sched, &sessions, 3600);
        // The two too-late reminders are NOT queued as fires and NOT in the
        // scheduler; the future one is.
        assert_eq!(sched.lock().unwrap().reminder_count(), 1);
        assert!(!setup
            .pending
            .iter()
            .any(|i| matches!(i, PendingStartupItem::LateReminder { .. })));
        // ONE combined inject naming both ids and messages.
        let summaries: Vec<&PendingStartupItem> = setup
            .pending
            .iter()
            .filter(|i| matches!(i, PendingStartupItem::MissedSummary { .. }))
            .collect();
        assert_eq!(summaries.len(), 1);
        match summaries[0] {
            PendingStartupItem::MissedSummary { text, target } => {
                assert!(text.starts_with("[missed while down] "), "{text}");
                assert!(text.contains("reminder-1"), "{text}");
                assert!(text.contains("check GPUs"), "{text}");
                assert!(text.contains("reminder-2"), "{text}");
                assert!(text.contains("ping bob"), "{text}");
                assert_eq!(target.as_deref(), Some("pty-1"));
            }
            _ => unreachable!(),
        }
    }

    // --- session command mismatch ---

    #[test]
    fn session_command_mismatch_misses_reminder_and_sessions_none_for_cron() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        // pty-1 still exists but runs something else now.
        let sessions = sessions_with(&[("pty-1", "bash")]);
        write_state_file(
            &path,
            &PersistedState {
                version: STATE_VERSION,
                next_reminder_id: 2,
                next_cron_id: 2,
                reminders: vec![PersistedReminder {
                    id: "reminder-1".into(),
                    message: "aimed at sonnet".into(),
                    session_id: Some("pty-1".into()),
                    session_command: Some("sonnet".into()),
                    fire_at_unix: now_unix() - 60, // late but within max
                    startup_hold: None,
                }],
                crons: vec![PersistedCron {
                    id: "cron-1".into(),
                    expression: "30s".into(),
                    command: "tick".into(),
                    session_id: Some("pty-1".into()),
                    session_command: Some("sonnet".into()),
                    if_busy: BusyPolicy::Drop,
                    next_fire_unix: now_unix() - 10,
                }],
            },
        );

        let setup = setup_persistence(Some(&path), false, &sched, &sessions, 3600);
        // The mismatched reminder is treated as missed, not fired: the held
        // entry is pulled out of the scheduler again.
        {
            let s = sched.lock().unwrap();
            assert_eq!(s.reminder_count(), 0);
        }
        let summary = setup
            .pending
            .iter()
            .find_map(|i| match i {
                PendingStartupItem::MissedSummary { text, .. } => Some(text.clone()),
                _ => None,
            })
            .expect("mismatched reminder appears in the missed inject");
        assert!(summary.contains("reminder-1"), "{summary}");
        assert!(summary.contains("aimed at sonnet"), "{summary}");
        // The mismatched cron fires like session None (first session): it
        // stays held in the scheduler with the fallback target.
        {
            let s = sched.lock().unwrap();
            assert_eq!(s.cron_count(), 1);
            assert_eq!(s.list_cron()[0].id, "cron-1");
            assert_eq!(s.list_cron()[0].session_id, None, "cron falls back to session None");
            assert!(s.list_cron()[0].startup_hold);
        }
    }

    #[test]
    fn session_missing_behaves_like_none_not_mismatch() {
        let mut command_of = |id: &str| -> Option<String> {
            match id {
                "pty-1" => Some("claude".into()),
                _ => None,
            }
        };
        // Session gone entirely: NOT a mismatch (falls back like None).
        assert!(!session_identity_changed(
            &Some("pty-9".into()),
            &Some("sonnet".into()),
            &mut command_of
        ));
        // Same session, same command: fine.
        assert!(!session_identity_changed(
            &Some("pty-1".into()),
            &Some("claude".into()),
            &mut command_of
        ));
        // Same session, different command: mismatch.
        assert!(session_identity_changed(
            &Some("pty-1".into()),
            &Some("sonnet".into()),
            &mut command_of
        ));
        // No saved command (older entries): nothing to compare.
        assert!(!session_identity_changed(&Some("pty-1".into()), &None, &mut command_of));
        // No target session: never a mismatch.
        assert!(!session_identity_changed(&None, &Some("x".into()), &mut command_of));
    }

    #[test]
    fn loaded_session_id_that_no_longer_exists_falls_back_to_first_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        // Only pty-1 exists; the saved entries target the vanished pty-9.
        let sessions = sessions_with(&[("pty-1", "claude")]);
        write_state_file(
            &path,
            &PersistedState {
                version: STATE_VERSION,
                next_reminder_id: 2,
                next_cron_id: 2,
                reminders: vec![PersistedReminder {
                    id: "reminder-1".into(),
                    message: "aimed at a gone session".into(),
                    session_id: Some("pty-9".into()),
                    session_command: Some("sonnet".into()),
                    fire_at_unix: now_unix() - 60, // late but within max
                    startup_hold: None,
                }],
                crons: vec![PersistedCron {
                    id: "cron-1".into(),
                    expression: "30s".into(),
                    command: "tick".into(),
                    session_id: Some("pty-9".into()),
                    session_command: None,
                    if_busy: BusyPolicy::Drop,
                    next_fire_unix: now_unix() + 30,
                }],
            },
        );

        let setup = setup_persistence(Some(&path), false, &sched, &sessions, 3600);
        // Not treated as missed — delivered to the first session instead.
        assert!(!setup
            .pending
            .iter()
            .any(|i| matches!(i, PendingStartupItem::MissedSummary { .. })));
        // The late reminder is held in the scheduler with the first-session
        // fallback target.
        {
            let s = sched.lock().unwrap();
            let listed = s.list_reminders(Instant::now());
            let (held, _) = listed
                .iter()
                .find(|(r, _)| r.id == "reminder-1")
                .expect("late reminder held in the scheduler");
            assert_eq!(held.session_id, None);
            assert!(held.startup_hold.is_some());
        }
        // The future cron restored into the scheduler also falls back to the
        // first session.
        let s = sched.lock().unwrap();
        assert_eq!(s.cron_count(), 1);
        assert_eq!(s.list_cron()[0].session_id, None);
        assert_eq!(s.list_cron()[0].id, "cron-1");
    }

    // --- id counters continue above loaded ids (file-level) ---

    #[test]
    fn id_counters_continue_above_loaded_ids_after_setup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        let sessions = sessions_with(&[("pty-1", "claude")]);
        write_state_file(
            &path,
            &PersistedState {
                version: STATE_VERSION,
                next_reminder_id: 1, // stale on purpose
                next_cron_id: 1,     // stale on purpose
                reminders: vec![future_reminder("reminder-5", 120)],
                crons: vec![PersistedCron {
                    id: "cron-3".into(),
                    expression: "1m".into(),
                    command: "c".into(),
                    session_id: None,
                    session_command: None,
                    if_busy: BusyPolicy::Drop,
                    next_fire_unix: now_unix() + 60,
                }],
            },
        );

        let setup = setup_persistence(Some(&path), false, &sched, &sessions, 3600);
        assert!(setup.pending.is_empty());
        let e = Instant::now();
        let mut s = sched.lock().unwrap();
        assert_eq!(
            s.add_reminder("new".into(), None, e + Duration::from_secs(30)),
            "reminder-6",
            "counter continues above the loaded id despite the stale file counter"
        );
        assert_eq!(
            s.add_cron("10s".into(), "n".into(), None, BusyPolicy::Drop, e).unwrap(),
            "cron-4"
        );
    }

    // --- corrupt file -> .bad rename + empty start ---

    #[test]
    fn corrupt_state_file_is_renamed_bad_and_start_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, "{{{ not json at all").unwrap();
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        let sessions = sessions_with(&[("pty-1", "claude")]);

        let setup = setup_persistence(Some(&path), false, &sched, &sessions, 3600);
        assert!(setup.handle.is_some());
        assert!(setup.pending.is_empty());
        {
            let s = sched.lock().unwrap();
            assert_eq!(s.reminder_count(), 0);
            assert_eq!(s.cron_count(), 0);
        }
        // The original file is gone; a .bad-<epoch> copy exists.
        assert!(!path.exists());
        let bad: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("state.json.bad-"))
            .collect();
        assert_eq!(bad.len(), 1, "exactly one .bad-<epoch> copy: {bad:?}");
        let contents = std::fs::read_to_string(dir.path().join(&bad[0])).unwrap();
        assert_eq!(contents, "{{{ not json at all");
    }

    #[test]
    fn missing_state_file_starts_empty_without_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        let sessions = sessions_with(&[("pty-1", "claude")]);
        let setup = setup_persistence(Some(&path), false, &sched, &sessions, 3600);
        assert!(setup.handle.is_some());
        assert!(setup.pending.is_empty());
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "only the .lock file");
    }

    // --- lock held -> run without persistence ---

    #[test]
    fn held_lock_disables_persistence_without_crashing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        let sessions = sessions_with(&[("pty-1", "claude")]);
        // Another instance holds the lock.
        let _other = PersistHandle::acquire(&path).expect("first acquire succeeds");

        let setup = setup_persistence(Some(&path), false, &sched, &sessions, 3600);
        assert!(setup.handle.is_none(), "second instance runs without persistence");
        assert!(setup.pending.is_empty());
        // Nothing is written while disabled.
        let mut none: Option<PersistHandle> = None;
        maybe_write_state(&mut none, &sched, &sessions);
        assert!(!path.exists());

        // Once the holder goes away, persistence works again.
        drop(_other);
        let again = PersistHandle::acquire(&path);
        assert!(again.is_some(), "lock is released on drop");
    }

    // --- reload: SavedState wins, file not read, exactly N crons not 2N ---

    #[test]
    fn reload_with_state_file_flag_does_not_double_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        let sessions = sessions_with(&[("pty-1", "claude")]);
        // A file left over from before the reload, containing 2 crons.
        write_state_file(
            &path,
            &PersistedState {
                version: STATE_VERSION,
                next_reminder_id: 1,
                next_cron_id: 3,
                reminders: vec![],
                crons: vec![
                    PersistedCron {
                        id: "cron-1".into(),
                        expression: "10s".into(),
                        command: "a".into(),
                        session_id: None,
                        session_command: None,
                        if_busy: BusyPolicy::Drop,
                        next_fire_unix: now_unix() + 30,
                    },
                    PersistedCron {
                        id: "cron-2".into(),
                        expression: "1m".into(),
                        command: "b".into(),
                        session_id: None,
                        session_command: None,
                        if_busy: BusyPolicy::Wait,
                        next_fire_unix: now_unix() + 60,
                    },
                ],
            },
        );

        // Reload path: lock is taken, but the file is NOT read into the
        // scheduler.
        let setup = setup_persistence(Some(&path), true, &sched, &sessions, 3600);
        assert!(setup.handle.is_some());
        assert!(setup.pending.is_empty());
        assert_eq!(sched.lock().unwrap().cron_count(), 0, "file was not read");

        // The execv restore path re-creates the SAME 2 crons from SavedState.
        {
            let mut s = sched.lock().unwrap();
            let now = Instant::now();
            s.restore_cron("cron-1".into(), "10s".into(), "a".into(), None, BusyPolicy::Drop, false, now).unwrap();
            s.restore_cron("cron-2".into(), "1m".into(), "b".into(), None, BusyPolicy::Wait, false, now).unwrap();
        }
        assert_eq!(sched.lock().unwrap().cron_count(), 2);

        // The state file is then rewritten FROM the restored set: still
        // exactly 2 crons, never 4. Reuse the setup's handle — the lock is
        // already ours.
        let mut handle = setup.handle;
        maybe_write_state(&mut handle, &sched, &sessions);
        let written: PersistedState =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.crons.len(), 2, "not 2N");
        let ids: std::collections::HashSet<&str> =
            written.crons.iter().map(|c| c.id.as_str()).collect();
        assert!(ids.contains("cron-1") && ids.contains("cron-2"));
        // The rewritten entries are the RESTORED ones (next_fire in the
        // future), not the stale file entries.
        assert!(written.crons.iter().all(|c| c.next_fire_unix > now_unix() - 5));
    }

    // --- FIX1: pending startup items live in the scheduler during the grace window ---

    #[test]
    fn setup_during_grace_puts_overdue_cron_and_late_reminder_in_the_scheduler() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let sched = Arc::new(Mutex::new(Scheduler::new()));
        let sessions = sessions_with(&[("pty-1", "claude")]);
        write_state_file(
            &path,
            &PersistedState {
                version: STATE_VERSION,
                next_reminder_id: 2,
                next_cron_id: 2,
                reminders: vec![PersistedReminder {
                    id: "reminder-1".into(),
                    message: "late but alive".into(),
                    session_id: Some("pty-1".into()),
                    session_command: Some("claude".into()),
                    fire_at_unix: now_unix() - 120, // late, within max
                    startup_hold: None,
                }],
                crons: vec![PersistedCron {
                    id: "cron-1".into(),
                    expression: "30s".into(),
                    command: "tick".into(),
                    session_id: None,
                    session_command: None,
                    if_busy: BusyPolicy::Drop,
                    next_fire_unix: now_unix() - 60, // overdue
                }],
            },
        );

        let setup = setup_persistence(Some(&path), false, &sched, &sessions, 3600);
        {
            let mut s = sched.lock().unwrap();
            // Both items are visible with their original ids so list /
            // cancel / delete work during the window and an agent that
            // checks cron_list does NOT create a duplicate.
            assert_eq!(s.cron_count(), 1);
            assert_eq!(s.list_cron()[0].id, "cron-1");
            assert_eq!(s.list_cron()[0].command, "tick");
            assert_eq!(s.reminder_count(), 1);
            let listed = s.list_reminders(Instant::now());
            assert!(listed
                .iter()
                .any(|(r, _)| r.id == "reminder-1" && r.message == "late but alive"));
            // Held: nothing fires on a tick during the window.
            let e = Instant::now();
            assert!(s.tick(e + Duration::from_secs(5)).is_empty());
        }
        // The scheduler is the single source of truth during the window; the
        // items are NOT also queued as pending startup deliveries.
        assert!(!setup
            .pending
            .iter()
            .any(|i| matches!(i, PendingStartupItem::LateReminder { .. })));
        assert!(!setup
            .pending
            .iter()
            .any(|i| matches!(i, PendingStartupItem::OverdueCron { .. })));
    }

    // --- startup grace rule ---

    #[test]
    fn late_fire_waits_for_output_idle_or_the_90_second_cap() {
        assert_eq!(GRACE_IDLE_SECS, 10);
        assert_eq!(GRACE_MAX_SECS, 90);
        let started = Instant::now();
        let item = |sid: Option<&str>| -> PendingStartupItem {
            PendingStartupItem::LateReminder {
                entry: PersistedReminder {
                    id: "reminder-1".into(),
                    message: "m".into(),
                    session_id: sid.map(str::to_string),
                    session_command: None,
                    fire_at_unix: now_unix() - 30,
                    startup_hold: None,
                },
                lateness_secs: 30,
            }
        };

        // Not ready: session exists but was outputting 3 s ago.
        let (waiting, ready) = split_ready(
            vec![item(Some("pty-1"))],
            Instant::now(),
            started,
            None,
            |_| Some(3.0),
        );
        assert!(waiting.len() == 1 && ready.is_empty());

        // Ready: output-idle for 10 s.
        let (waiting, ready) = split_ready(
            vec![item(Some("pty-1"))],
            Instant::now(),
            started,
            None,
            |_| Some(10.0),
        );
        assert!(waiting.is_empty() && ready.len() == 1);

        // Not ready: target session does not exist yet, before the cap.
        let (waiting, ready) = split_ready(
            vec![item(Some("pty-1"))],
            Instant::now(),
            started,
            None,
            |_| None,
        );
        assert!(waiting.len() == 1 && ready.is_empty());

        // Hard cap: 90 s after start, delivered even if never idle.
        let later = started + Duration::from_secs(90);
        let (waiting, ready) = split_ready(vec![item(Some("pty-1"))], later, started, None, |_| None);
        assert!(waiting.is_empty() && ready.len() == 1);

        // First-session fallback (target None) uses the fallback session's
        // idle time, whatever the closure reports.
        let (waiting, ready) = split_ready(
            vec![item(None)],
            Instant::now(),
            started,
            None,
            |_| Some(11.0),
        );
        assert!(waiting.is_empty() && ready.len() == 1);

        // Overdue crons and the missed summary obey the same grace.
        let cron_item = PendingStartupItem::OverdueCron {
            entry: PersistedCron {
                id: "cron-1".into(),
                expression: "10s".into(),
                command: "c".into(),
                session_id: None,
                session_command: None,
                if_busy: BusyPolicy::Drop,
                next_fire_unix: now_unix() - 5,
            },
        };
        let summary_item = PendingStartupItem::MissedSummary {
            text: "[missed while down] reminder-9 (x)".into(),
            target: Some("pty-1".into()),
        };
        let (waiting, ready) = split_ready(
            vec![cron_item.clone(), summary_item.clone()],
            Instant::now(),
            started,
            None,
            |_| Some(1.0),
        );
        assert_eq!(waiting.len(), 2);
        let (waiting, ready) = split_ready(
            vec![cron_item, summary_item],
            Instant::now(),
            started,
            None,
            |_| Some(30.0),
        );
        assert!(waiting.is_empty() && ready.len() == 2);
    }

    // --- FIX1b: the startup hold is tied to the STARTUP inject ---

    fn gate(
        root: &str,
        fallback: Option<&str>,
        delivered_at: Option<Instant>,
        done_at: Option<Instant>,
    ) -> StartupInjectGate {
        StartupInjectGate {
            root_session: root.to_string(),
            fallback_session: fallback.map(str::to_string),
            delivered_at,
            done_at,
        }
    }

    fn overdue_cron_item(sid: Option<&str>) -> PendingStartupItem {
        PendingStartupItem::OverdueCron {
            entry: PersistedCron {
                id: "cron-1".into(),
                expression: "10s".into(),
                command: "tick".into(),
                session_id: sid.map(str::to_string),
                session_command: None,
                if_busy: BusyPolicy::Drop,
                next_fire_unix: now_unix() - 30,
            },
        }
    }

    #[test]
    fn startup_inject_gate_holds_root_items_until_the_inject_is_typed() {
        let started = Instant::now();
        // Armed, not typed yet: a held cron for the root session is NOT
        // released even after 90 s (and 180 s) from process start — the cap
        // counts from the STARTUP delivery, which has not happened.
        let g = gate("pty-1", Some("pty-1"), None, None);
        let (waiting, ready) = split_ready(
            vec![overdue_cron_item(Some("pty-1")), overdue_cron_item(None)],
            started + Duration::from_secs(90),
            started,
            Some(&g),
            |_| None,
        );
        assert!(ready.is_empty(), "no release before the STARTUP inject");
        assert_eq!(waiting.len(), 2, "explicit root target and first-session fallback both wait");

        let (waiting, ready) = split_ready(
            vec![overdue_cron_item(Some("pty-1"))],
            started + Duration::from_secs(180),
            started,
            Some(&g),
            |_| Some(60.0),
        );
        assert!(ready.is_empty() && waiting.len() == 1);
    }

    #[test]
    fn typed_plus_10s_idle_and_89s_hold_the_gated_item() {
        // FIX1c: typing is not processing. Once the STARTUP line has been
        // typed, output-idle alone NEVER releases a held root item — the
        // explicit tttt_startup_done signal (or the fallback cap) does. The
        // FIX1b 10 s-idle rule and the 90 s cap are gone for this case.
        let started = Instant::now();
        let item = PendingStartupItem::LateReminder {
            entry: PersistedReminder {
                id: "reminder-1".into(),
                message: "m".into(),
                session_id: Some("pty-1".into()),
                session_command: None,
                fire_at_unix: now_unix() - 30,
                startup_hold: None,
            },
            lateness_secs: 30,
        };
        // Typed 5 s after process start.
        let delivered = started + Duration::from_secs(5);
        let g = gate("pty-1", Some("pty-1"), Some(delivered), None);

        // Typed + 10 s output-idle: NOT released.
        let (waiting, ready) = split_ready(
            vec![item.clone()],
            delivered + Duration::from_secs(10),
            started,
            Some(&g),
            |_| Some(10.0),
        );
        assert!(ready.is_empty() && waiting.len() == 1, "idle alone must not release (FIX1c)");

        // The agent answered the handoff and went quiet again: still held.
        let (waiting, ready) = split_ready(
            vec![item.clone()],
            delivered + Duration::from_secs(30),
            started,
            Some(&g),
            |_| Some(10.0),
        );
        assert!(ready.is_empty() && waiting.len() == 1);

        // Typed + 10 s idle + 89 s after typing: still held.
        let (waiting, ready) = split_ready(
            vec![item],
            delivered + Duration::from_secs(89),
            started,
            Some(&g),
            |_| Some(89.0),
        );
        assert!(ready.is_empty() && waiting.len() == 1);
    }

    #[test]
    fn never_called_fallback_releases_1800s_after_typing_not_before() {
        // FIX1c fallback: when the agent never calls tttt_startup_done, the
        // held root items are released 1800 s after the STARTUP line was
        // typed — not at the old 90 s cap, and not on output-idle either.
        let started = Instant::now();
        let delivered = started + Duration::from_secs(5);
        let g = gate("pty-1", Some("pty-1"), Some(delivered), None);
        let item = overdue_cron_item(Some("pty-1"));

        // 89 s after typing (the old GRACE_MAX cap from the delivery): held.
        let (waiting, ready) = split_ready(
            vec![item.clone()],
            delivered + Duration::from_secs(89),
            started,
            Some(&g),
            |_| None,
        );
        assert!(ready.is_empty() && waiting.len() == 1, "the 90 s cap is gone for the gated case");

        // 1799 s after typing: still held.
        let (waiting, ready) = split_ready(
            vec![item.clone()],
            delivered + Duration::from_secs(1799),
            started,
            Some(&g),
            |_| None,
        );
        assert!(ready.is_empty() && waiting.len() == 1);

        // 1800 s after typing: released even though the signal never came.
        let (waiting, ready) = split_ready(
            vec![item],
            delivered + Duration::from_secs(1800),
            started,
            Some(&g),
            |_| None,
        );
        assert!(waiting.is_empty() && ready.len() == 1);
    }

    #[test]
    fn startup_inject_fallback_cap_counts_from_delivery_not_process_start() {
        let started = Instant::now();
        let item = overdue_cron_item(Some("pty-1"));
        // Typed 80 s after start: 15 s later the old process-start cap (90 s)
        // would have released long ago — the fallback counts from the typing.
        let delivered = started + Duration::from_secs(80);
        let g = gate("pty-1", Some("pty-1"), Some(delivered), None);
        let (waiting, ready) = split_ready(
            vec![item.clone()],
            started + Duration::from_secs(95),
            started,
            Some(&g),
            |_| Some(1.0),
        );
        assert!(ready.is_empty() && waiting.len() == 1, "90 s after START, not after delivery");

        // The old GRACE_MAX_SECS cap from the delivery is gone too: only the
        // 1800 s fallback (or the explicit signal) releases earlier.
        let (waiting, ready) = split_ready(
            vec![item],
            delivered + Duration::from_secs(GRACE_MAX_SECS),
            started,
            Some(&g),
            |_| None,
        );
        assert!(ready.is_empty() && waiting.len() == 1, "the 90 s cap is gone for the gated case");
    }

    #[test]
    fn other_sessions_keep_todays_rule_while_the_gate_is_armed() {
        let started = Instant::now();
        let item = PendingStartupItem::OverdueCron {
            entry: PersistedCron {
                id: "cron-2".into(),
                expression: "10s".into(),
                command: "tick".into(),
                session_id: Some("pty-2".into()),
                session_command: None,
                if_busy: BusyPolicy::Drop,
                next_fire_unix: now_unix() - 30,
            },
        };
        // Armed, not typed: an item for ANOTHER session follows today's rule
        // and is released by the 90 s process-start cap.
        let g = gate("pty-1", Some("pty-1"), None, None);
        let (waiting, ready) = split_ready(
            vec![item],
            started + Duration::from_secs(90),
            started,
            Some(&g),
            |_| None,
        );
        assert!(waiting.is_empty() && ready.len() == 1);
    }

    #[test]
    fn startup_done_signal_releases_the_gated_item_immediately() {
        // FIX1c: once the agent has called tttt_startup_done (after the
        // STARTUP line was typed), the held root items are released at the
        // next scheduler pass — no output-idle wait, no fallback delay.
        let started = Instant::now();
        let delivered = started + Duration::from_secs(5);
        let done = delivered + Duration::from_secs(3);
        let g = gate("pty-1", Some("pty-1"), Some(delivered), Some(done));
        let items = vec![
            overdue_cron_item(Some("pty-1")),
            overdue_cron_item(None), // first-session fallback root item
            PendingStartupItem::LateReminder {
                entry: PersistedReminder {
                    id: "reminder-1".into(),
                    message: "m".into(),
                    session_id: Some("pty-1".into()),
                    session_command: None,
                    fire_at_unix: now_unix() - 30,
                    startup_hold: None,
                },
                lateness_secs: 30,
            },
        ];
        // Released exactly at the call instant, even though the session is
        // still producing output (idle 0) — the signal replaces the idle rule.
        let (waiting, ready) = split_ready(items, done, started, Some(&g), |_| Some(0.0));
        assert!(waiting.is_empty(), "the signal releases immediately");
        assert_eq!(ready.len(), 3);
    }

    #[test]
    fn grace_done_fallback_const_is_1800_seconds() {
        // The documented fallback: 30 minutes after the STARTUP line was
        // typed, with or without the signal.
        assert_eq!(GRACE_DONE_FALLBACK_SECS, 1800);
    }
}
