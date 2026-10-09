//! Persisted scheduler state (wall-clock based) for surviving full restarts.
//!
//! The state file stores unix-epoch seconds for reminder fire times and cron
//! next-fire times, plus identity fields. `Instant` values are process-local
//! and meaningless after a restart, so they are never serialized.

use serde::{Deserialize, Serialize};
use std::time::Instant;

use crate::error::Result;
use crate::{BusyPolicy, CronJob, Reminder, Scheduler, StartupHold};

/// Current state-file format version.
pub const STATE_VERSION: u32 = 1;

/// A persisted one-shot reminder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedReminder {
    pub id: String,
    pub message: String,
    pub session_id: Option<String>,
    /// Command of the target session when the entry was saved. If after a
    /// restart the session with `session_id` runs a different command, the
    /// entry is treated as missed (reminder) / session-less (cron) instead of
    /// being delivered into an unrelated program.
    #[serde(default)]
    pub session_command: Option<String>,
    /// Unix epoch seconds at which the reminder should fire. For an entry
    /// restored while due (see `startup_hold`) this is the ORIGINAL due time,
    /// so a crash before delivery re-classifies it identically.
    pub fire_at_unix: u64,
    /// Startup-grace hold marker, present when the snapshot was taken while
    /// the entry was held (came due while tttt was down, delivery pending).
    /// Loading ignores the marker for classification (times decide) but
    /// reuses `lateness_secs` so the "[late ..., was due ...]" prefix stays
    /// stable across crashes.
    #[serde(default)]
    pub startup_hold: Option<StartupHold>,
}

/// A persisted recurring cron job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedCron {
    pub id: String,
    pub expression: String,
    pub command: String,
    pub session_id: Option<String>,
    #[serde(default)]
    pub session_command: Option<String>,
    pub if_busy: BusyPolicy,
    /// Unix epoch seconds of the next scheduled fire.
    pub next_fire_unix: u64,
}

/// The full cron/reminder set, as written to the state file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PersistedState {
    pub version: u32,
    /// Id counters; new ids are always allocated above every loaded id.
    #[serde(default)]
    pub next_reminder_id: u64,
    #[serde(default)]
    pub next_cron_id: u64,
    #[serde(default)]
    pub reminders: Vec<PersistedReminder>,
    #[serde(default)]
    pub crons: Vec<PersistedCron>,
}

/// A reminder that became due while tttt was down but within the
/// `--late-reminder-max` window: it is held in the scheduler (visible,
/// cancellable) until the startup grace releases it, then fires once with
/// the "[late ..., was due ...]" prefix.
#[derive(Debug, Clone, PartialEq)]
pub struct LateReminder {
    pub reminder: Reminder,
    /// Command of the target session when the entry was saved (for
    /// session-identity checks after restart).
    pub session_command: Option<String>,
    /// Seconds between the original due time and startup.
    pub lateness_secs: u64,
    /// Original due time (unix epoch seconds), for the "[late ..., was due ...]"
    /// prefix.
    pub was_due_unix: u64,
}

/// A reminder too late to fire automatically (beyond `--late-reminder-max`).
/// It is reported in the single "[missed while down]" inject instead.
#[derive(Debug, Clone, PartialEq)]
pub struct MissedReminder {
    pub id: String,
    pub message: String,
}

/// Result of loading a state file into a scheduler.
#[derive(Debug, Default)]
pub struct LoadOutcome {
    /// Reminders re-added to the scheduler for a future (not yet due) fire.
    pub future_reminders: Vec<String>,
    /// Crons re-added to the scheduler with a future next_fire.
    pub future_crons: Vec<String>,
    /// Reminders due while down (within the lateness window). Each is ALSO
    /// inserted into the scheduler as a HELD entry with its original id —
    /// visible in reminder_list and cancellable — but not fired by `tick()`;
    /// the caller delivers it once (with the "[late ..., was due ...]"
    /// prefix) after the startup grace period.
    pub late: Vec<LateReminder>,
    /// Reminders beyond the lateness window; reported, never auto-fired.
    pub missed: Vec<MissedReminder>,
    /// Crons whose next_fire passed while down, exactly as persisted. Each is
    /// ALSO inserted into the scheduler as a HELD entry with its original id —
    /// visible in list_cron and deletable (a delete cancels the held fire) —
    /// but not fired by `tick()`; the caller fires each once after the startup
    /// grace period and then re-arms it on its normal interval.
    pub overdue_crons: Vec<PersistedCron>,
    /// Crons skipped because their expression no longer parses.
    pub skipped_crons: Vec<String>,
}

impl Scheduler {
    /// Snapshot the current set as a [`PersistedState`] with wall-clock times.
    ///
    /// Entries with a fire time are included regardless of whether they are in
    /// the future; entries already consumed (fired/cancelled) are not.
    pub fn to_persisted(&self) -> PersistedState {
        let now_unix = self.unix_now();
        let to_unix = |at: Option<Instant>| -> u64 {
            match at {
                Some(t) => {
                    let ahead = t.saturating_duration_since(Instant::now()).as_secs();
                    now_unix.saturating_add(ahead)
                }
                None => now_unix,
            }
        };
        let mut reminders: Vec<PersistedReminder> = Vec::new();
        for (_key, rs) in &self.reminders {
            for r in rs {
                // A held (late) entry keeps its ORIGINAL due time so a crash
                // before delivery re-classifies it the same way on the next
                // start; ordinary entries use their (future) fire time.
                let fire_at_unix = match &r.startup_hold {
                    Some(hold) => hold.was_due_unix,
                    None => to_unix(r.fire_at),
                };
                reminders.push(PersistedReminder {
                    id: r.id.clone(),
                    message: r.message.clone(),
                    session_id: r.session_id.clone(),
                    session_command: None,
                    fire_at_unix,
                    startup_hold: r.startup_hold.clone(),
                });
            }
        }
        let crons = self
            .cron_jobs
            .values()
            .map(|j| PersistedCron {
                id: j.id.clone(),
                expression: j.expression.clone(),
                command: j.command.clone(),
                session_id: j.session_id.clone(),
                session_command: None,
                if_busy: j.if_busy,
                next_fire_unix: to_unix(j.next_fire),
            })
            .collect();
        PersistedState {
            version: STATE_VERSION,
            next_reminder_id: self.next_reminder_id,
            next_cron_id: self.next_cron_id,
            reminders,
            crons,
        }
    }

    /// Recreate entries from a loaded [`PersistedState`].
    ///
    /// - Every entry keeps its original id; the internal id counters are moved
    ///   above all loaded ids so newly created entries never collide.
    /// - Future reminders/crons are re-added directly.
    /// - Reminders due while down are classified as late (within
    ///   `late_max_secs`) or missed (beyond it; only reported). LATE ones are
    ///   inserted into the scheduler immediately, HELD: visible in
    ///   list_reminders and cancellable, but not fired by `tick()` until the
    ///   app releases them after the startup grace period.
    /// - Crons whose next_fire passed are returned once each (no catch-up
    ///   storm) AND inserted into the scheduler HELD with their original id:
    ///   visible in list_cron and deletable; on release the app fires each
    ///   once through the normal path and re-arms it on its normal interval.
    ///
    /// Session-command mismatch checking needs the live session list and is
    /// the caller's responsibility.
    pub fn load_persisted(&mut self, state: &PersistedState, late_max_secs: u64) -> LoadOutcome {
        let now_unix = self.unix_now();
        let mut outcome = LoadOutcome::default();

        // Id counters must land above every loaded id even if the stored
        // counters are stale or zero.
        let mut max_reminder = state.next_reminder_id;
        let mut max_cron = state.next_cron_id;

        for saved in &state.reminders {
            if let Some(n) = trailing_number(&saved.id) {
                max_reminder = max_reminder.max(n + 1);
            }
            let lateness = saved
                .startup_hold
                .as_ref()
                .map(|h| h.lateness_secs)
                .unwrap_or_else(|| now_unix.saturating_sub(saved.fire_at_unix));
            if saved.fire_at_unix > now_unix {
                let fire_at = Instant::now() + std::time::Duration::from_secs(saved.fire_at_unix - now_unix);
                self.add_reminder_with_id(
                    saved.id.clone(),
                    saved.message.clone(),
                    saved.session_id.clone(),
                    fire_at,
                    None,
                );
                outcome.future_reminders.push(saved.id.clone());
            } else if lateness <= late_max_secs {
                // Late: insert into the scheduler HELD with the original id so
                // reminder_list shows it and reminder_cancel can remove it
                // during the startup grace window; the app fires it once (with
                // the "[late ..., was due ...]" prefix) when the grace passes.
                let hold = StartupHold {
                    was_due_unix: saved.fire_at_unix,
                    lateness_secs: lateness,
                };
                self.add_reminder_with_id(
                    saved.id.clone(),
                    saved.message.clone(),
                    saved.session_id.clone(),
                    Instant::now(),
                    Some(hold),
                );
                outcome.late.push(LateReminder {
                    reminder: Reminder {
                        id: saved.id.clone(),
                        message: saved.message.clone(),
                        session_id: saved.session_id.clone(),
                        fire_at: Some(Instant::now()),
                        startup_hold: Some(StartupHold {
                            was_due_unix: saved.fire_at_unix,
                            lateness_secs: lateness,
                        }),
                    },
                    session_command: saved.session_command.clone(),
                    lateness_secs: lateness,
                    was_due_unix: saved.fire_at_unix,
                });
            } else {
                outcome.missed.push(MissedReminder {
                    id: saved.id.clone(),
                    message: saved.message.clone(),
                });
            }
        }

        for saved in &state.crons {
            if let Some(n) = trailing_number(&saved.id) {
                max_cron = max_cron.max(n + 1);
            }
            let interval = match crate::parse_interval(saved.expression.trim()) {
                Ok(d) if !d.is_zero() => d,
                _ => {
                    outcome.skipped_crons.push(saved.id.clone());
                    continue;
                }
            };
            if saved.next_fire_unix > now_unix {
                let next_fire = Instant::now()
                    + std::time::Duration::from_secs(saved.next_fire_unix - now_unix);
                let job = CronJob {
                    id: saved.id.clone(),
                    expression: saved.expression.clone(),
                    command: saved.command.clone(),
                    session_id: saved.session_id.clone(),
                    if_busy: saved.if_busy,
                    interval: Some(interval),
                    next_fire: Some(next_fire),
                    startup_hold: false,
                };
                self.cron_jobs.insert(job.id.clone(), job);
                self.mutation_count += 1;
                outcome.future_crons.push(saved.id.clone());
            } else {
                // Overdue: exactly one fire regardless of how many intervals
                // passed while down. Insert it into the scheduler now, HELD,
                // with its original id so cron_list shows it and cron_delete
                // can remove it during the startup grace window (a delete
                // cancels the held fire). next_fire = now keeps the snapshot
                // classifying it as overdue after a crash before delivery.
                // On release the app fires it once through the normal path,
                // then re-arms it on its normal interval.
                let job = CronJob {
                    id: saved.id.clone(),
                    expression: saved.expression.clone(),
                    command: saved.command.clone(),
                    session_id: saved.session_id.clone(),
                    if_busy: saved.if_busy,
                    interval: Some(interval),
                    next_fire: Some(Instant::now()),
                    startup_hold: true,
                };
                self.cron_jobs.insert(job.id.clone(), job);
                self.mutation_count += 1;
                outcome.overdue_crons.push(saved.clone());
            }
        }

        self.next_reminder_id = self.next_reminder_id.max(max_reminder);
        self.next_cron_id = self.next_cron_id.max(max_cron);
        outcome
    }

    /// Add a reminder preserving an explicit id (used when restoring). The id
    /// counter is moved above the given id. `startup_hold` marks a reminder
    /// that came due while tttt was down: it stays visible and cancellable
    /// but is not fired by `tick()` until the app releases it.
    #[allow(clippy::too_many_arguments)]
    pub fn add_reminder_with_id(
        &mut self,
        id: String,
        message: String,
        session_id: Option<String>,
        fire_at: Instant,
        startup_hold: Option<StartupHold>,
    ) -> String {
        if let Some(n) = trailing_number(&id) {
            self.next_reminder_id = self.next_reminder_id.max(n + 1);
        }
        let key = fire_at.saturating_duration_since(self.epoch).as_millis() as u64;
        let reminder = Reminder {
            id: id.clone(),
            message,
            session_id,
            fire_at: Some(fire_at),
            startup_hold,
        };
        self.reminders.entry(key).or_default().push(reminder);
        self.mutation_count += 1;
        id
    }

    /// Add a cron job preserving an explicit id and next_fire time (used when
    /// restoring). The id counter is moved above the given id.
    pub fn add_cron_with_id(
        &mut self,
        id: String,
        expression: String,
        command: String,
        session_id: Option<String>,
        if_busy: BusyPolicy,
        next_fire: Instant,
    ) -> Result<String> {
        let interval = parse_interval(&expression)?;
        if let Some(n) = trailing_number(&id) {
            self.next_cron_id = self.next_cron_id.max(n + 1);
        }
        let job = CronJob {
            id: id.clone(),
            expression,
            command,
            session_id,
            if_busy,
            interval: Some(interval),
            next_fire: Some(next_fire),
            startup_hold: false,
        };
        self.cron_jobs.insert(id.clone(), job);
        self.mutation_count += 1;
        Ok(id)
    }

    /// Re-arm an overdue cron after its single catch-up fire: parse its
    /// interval, set next_fire to `now + interval`, and insert it with its
    /// original id (replacing the held entry; the startup hold is cleared so
    /// it fires on its normal interval from now on). The id counter is moved
    /// above the given id.
    pub fn arm_cron(&mut self, job: CronJob, now: Instant) -> Result<String> {
        let interval = parse_interval(job.expression.trim())?;
        if interval.is_zero() {
            return Err(crate::SchedulerError::InvalidExpression(job.expression.clone()));
        }
        if let Some(n) = trailing_number(&job.id) {
            self.next_cron_id = self.next_cron_id.max(n + 1);
        }
        let id = job.id.clone();
        let mut job = job;
        job.interval = Some(interval);
        job.next_fire = Some(now + interval);
        job.startup_hold = false;
        self.cron_jobs.insert(id.clone(), job);
        self.mutation_count += 1;
        Ok(id)
    }

    /// Current wall-clock time, derived from the scheduler's epoch anchor.
    pub fn unix_now(&self) -> u64 {
        self.unix_at_epoch.saturating_add(self.epoch.elapsed().as_secs())
    }

    /// Replace session ids that fail the `exists` check with `None` (the
    /// first-session fallback), for entries restored from a state file after
    /// a restart. Session ids are positional, so an id from a previous run
    /// may point nowhere; the fallback is the same one `CronJob` delivery
    /// already uses. Returns the number of rewritten entries.
    pub fn rewrite_missing_session_ids(&mut self, exists: impl Fn(&str) -> bool) -> usize {
        let mut rewritten = 0;
        for (_key, rs) in self.reminders.iter_mut() {
            for r in rs.iter_mut() {
                if let Some(sid) = &r.session_id {
                    if !exists(sid) {
                        r.session_id = None;
                        rewritten += 1;
                    }
                }
            }
        }
        for job in self.cron_jobs.values_mut() {
            if let Some(sid) = &job.session_id {
                if !exists(sid) {
                    job.session_id = None;
                    rewritten += 1;
                }
            }
        }
        if rewritten > 0 {
            self.mutation_count += 1;
        }
        rewritten
    }
}

/// Extract the numeric suffix of ids like "reminder-12" / "cron-3".
pub(crate) fn trailing_number(id: &str) -> Option<u64> {
    let pos = id.rfind('-')?;
    id[pos + 1..].parse::<u64>().ok()
}

// parse_interval is defined in lib.rs; re-use it here.
use crate::parse_interval;

/// "[late 13h02m, was due 2026-10-09 19:57] " — the prefix tells the reader
/// both how late the fire is AND when it was originally due, so a stale
/// action is recognisable at a glance. Used when a held late reminder is
/// delivered AND by reminder_list, which shows held entries with the prefix.
pub fn late_prefix(lateness_secs: u64, was_due_unix: u64) -> String {
    format!(
        "[late {}, was due {}] ",
        format_lateness(lateness_secs),
        format_due_unix(was_due_unix)
    )
}

pub fn format_lateness(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}s", secs)
    }
}

pub fn format_due_unix(unix: u64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(unix as i64, 0).single() {
        Some(t) => t.format("%Y-%m-%d %H:%M").to_string(),
        None => format!("{unix}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn epoch_now_unix() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[test]
    fn trailing_number_parses_ids() {
        assert_eq!(trailing_number("reminder-12"), Some(12));
        assert_eq!(trailing_number("cron-3"), Some(3));
        assert_eq!(trailing_number("reminder-"), None);
        assert_eq!(trailing_number("weird"), None);
        assert_eq!(trailing_number("a-b-7"), Some(7));
    }

    #[test]
    fn to_persisted_round_trips_through_json() {
        let e = Instant::now();
        let mut sched = Scheduler::with_epoch(e);
        sched.add_reminder("hello".into(), Some("pty-2".into()), e + Duration::from_secs(90));
        sched.add_reminder("plain".into(), None, e + Duration::from_secs(300));
        sched
            .add_cron("*/5".into(), "check".into(), Some("pty-1".into()), BusyPolicy::Wait, e)
            .unwrap();

        let state = sched.to_persisted();
        assert_eq!(state.version, STATE_VERSION);
        assert_eq!(state.reminders.len(), 2);
        assert_eq!(state.crons.len(), 1);

        let json = serde_json::to_string(&state).unwrap();
        let back: PersistedState = serde_json::from_str(&json).unwrap();

        let now_unix = epoch_now_unix();
        // Reminder ids, messages, session ids survive; fire times stay close.
        let ids: Vec<&str> = back.reminders.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["reminder-1", "reminder-2"]);
        assert_eq!(back.reminders[0].message, "hello");
        assert_eq!(back.reminders[0].session_id, Some("pty-2".into()));
        assert!(back.reminders[0].fire_at_unix > now_unix);
        assert!(back.reminders[0].fire_at_unix <= now_unix + 91);
        assert_eq!(back.reminders[1].session_id, None);

        let cron = &back.crons[0];
        assert_eq!(cron.id, "cron-1");
        assert_eq!(cron.expression, "*/5");
        assert_eq!(cron.command, "check");
        assert_eq!(cron.session_id, Some("pty-1".into()));
        assert_eq!(cron.if_busy, BusyPolicy::Wait);
        assert!(cron.next_fire_unix > now_unix);
        assert!(cron.next_fire_unix <= now_unix + 301);
    }

    #[test]
    fn load_future_entries_keeps_ids_and_schedules() {
        let now_unix = epoch_now_unix();
        let state = PersistedState {
            version: STATE_VERSION,
            next_reminder_id: 4,
            next_cron_id: 2,
            reminders: vec![PersistedReminder {
                id: "reminder-3".into(),
                message: "still relevant".into(),
                session_id: Some("pty-1".into()),
                session_command: Some("claude".into()),
                fire_at_unix: now_unix + 120,
                startup_hold: None,
            }],
            crons: vec![PersistedCron {
                id: "cron-1".into(),
                expression: "30s".into(),
                command: "tick".into(),
                session_id: None,
                session_command: None,
                if_busy: BusyPolicy::Drop,
                next_fire_unix: now_unix + 60,
            }],
        };
        let mut sched = Scheduler::new();
        let outcome = sched.load_persisted(&state, 3600);
        assert_eq!(outcome.future_reminders, vec!["reminder-3"]);
        assert_eq!(outcome.future_crons, vec!["cron-1"]);
        assert!(outcome.late.is_empty() && outcome.missed.is_empty() && outcome.overdue_crons.is_empty());
        assert_eq!(sched.reminder_count(), 1);
        assert_eq!(sched.cron_count(), 1);

        // Id counters continue above the loaded ids.
        let e = Instant::now();
        assert_eq!(
            sched.add_reminder("new".into(), None, e + Duration::from_secs(10)),
            "reminder-4"
        );
        assert_eq!(
            sched
                .add_cron("10s".into(), "new".into(), None, BusyPolicy::Drop, e)
                .unwrap(),
            "cron-2"
        );
    }

    #[test]
    fn counters_continue_above_loaded_ids_even_with_stale_file_counters() {
        let now_unix = epoch_now_unix();
        let state = PersistedState {
            version: STATE_VERSION,
            next_reminder_id: 1,
            next_cron_id: 1,
            reminders: vec![PersistedReminder {
                id: "reminder-7".into(),
                message: "m".into(),
                session_id: None,
                session_command: None,
                fire_at_unix: now_unix + 100,
                startup_hold: None,
            }],
            crons: vec![PersistedCron {
                id: "cron-9".into(),
                expression: "1m".into(),
                command: "c".into(),
                session_id: None,
                session_command: None,
                if_busy: BusyPolicy::Drop,
                next_fire_unix: now_unix + 100,
            }],
        };
        let mut sched = Scheduler::new();
        let _ = sched.load_persisted(&state, 3600);
        let e = Instant::now();
        assert_eq!(
            sched.add_reminder("n".into(), None, e + Duration::from_secs(5)),
            "reminder-8"
        );
        assert_eq!(
            sched.add_cron("5s".into(), "n".into(), None, BusyPolicy::Drop, e).unwrap(),
            "cron-10"
        );
    }

    #[test]
    fn late_and_missed_classification_uses_late_max() {
        let now_unix = epoch_now_unix();
        let state = PersistedState {
            version: STATE_VERSION,
            next_reminder_id: 3,
            next_cron_id: 1,
            reminders: vec![
                PersistedReminder {
                    id: "reminder-1".into(),
                    message: "fresh".into(),
                    session_id: None,
                    session_command: None,
                    fire_at_unix: now_unix + 50,
                    startup_hold: None,
                },
                PersistedReminder {
                    id: "reminder-2".into(),
                    message: "a bit late".into(),
                    session_id: None,
                    session_command: None,
                    fire_at_unix: now_unix - 30,
                    startup_hold: None,
                },
                PersistedReminder {
                    id: "reminder-3".into(),
                    message: "way too late".into(),
                    session_id: None,
                    session_command: None,
                    fire_at_unix: now_unix - 100_000,
                    startup_hold: None,
                },
            ],
            crons: vec![],
        };
        let mut sched = Scheduler::new();
        let outcome = sched.load_persisted(&state, 3600);
        assert_eq!(outcome.future_reminders, vec!["reminder-1"]);
        assert_eq!(outcome.late.len(), 1);
        assert_eq!(outcome.late[0].reminder.id, "reminder-2");
        assert_eq!(outcome.late[0].reminder.message, "a bit late");
        assert!((25..=35).contains(&outcome.late[0].lateness_secs));
        assert_eq!(outcome.late[0].was_due_unix, now_unix - 30);
        assert_eq!(outcome.missed.len(), 1);
        assert_eq!(outcome.missed[0].id, "reminder-3");
        assert_eq!(outcome.missed[0].message, "way too late");
        // The late reminder IS in the scheduler as a held entry (visible,
        // cancellable, not fired by tick); the missed one is not.
        assert_eq!(sched.reminder_count(), 2);
        let listed = sched.list_reminders(Instant::now());
        let (held, _) = listed.iter().find(|(r, _)| r.id == "reminder-2").unwrap();
        assert!(held.startup_hold.is_some());
        assert!(listed.iter().all(|(r, _)| r.id != "reminder-3"));
    }

    #[test]
    fn overdue_cron_reports_exactly_one_fire_after_an_hour_down() {
        let now_unix = epoch_now_unix();
        // A 10 s-interval cron that was down for an hour: exactly one fire,
        // never ~360.
        let state = PersistedState {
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
                next_fire_unix: now_unix - 3600,
            }],
        };
        let mut sched = Scheduler::new();
        let outcome = sched.load_persisted(&state, 3600);
        assert!(outcome.future_crons.is_empty());
        assert_eq!(outcome.overdue_crons.len(), 1);
        let saved = &outcome.overdue_crons[0];
        assert_eq!(saved.id, "cron-1");
        assert_eq!(saved.expression, "10s");
        assert_eq!(saved.next_fire_unix, now_unix - 3600);
        // Inserted as a held entry: visible in list_cron, but the single
        // catch-up fire waits for the startup grace to release it.
        assert_eq!(sched.cron_count(), 1);
        assert!(sched.list_cron()[0].startup_hold);
        let e0 = Instant::now();
        assert!(sched.tick(e0 + Duration::from_secs(1)).is_empty());
        assert!(sched.tick(e0 + Duration::from_secs(60)).is_empty());

        // Release: the caller fires it once (from the pending item) and
        // re-arms it; the cron then continues on its normal interval without
        // a catch-up storm.
        let job = sched.list_cron()[0].clone();
        assert!(matches!(&job, j if j.id == "cron-1" && j.startup_hold));
        let e = Instant::now();
        sched.arm_cron(job, e).unwrap();
        assert!(!sched.list_cron()[0].startup_hold, "hold cleared on re-arm");
        // Arming schedules the NEXT fire one interval out; the single
        // catch-up fire itself is delivered by the caller, not by tick.
        assert!(sched.tick(e + Duration::from_secs(1)).is_empty());
        let events = sched.tick(e + Duration::from_secs(10));
        assert_eq!(events.len(), 1);
        // The overdue fire is a single event even though 360 intervals passed.
        assert!(matches!(events[0], crate::SchedulerEvent::CronFired(ref j) if j.id == "cron-1"));
        assert!(sched.tick(e + Duration::from_secs(15)).is_empty());
        assert_eq!(sched.tick(e + Duration::from_secs(22)).len(), 1);
    }

    #[test]
    fn unparsable_cron_expression_is_skipped_not_fatal() {
        let now_unix = epoch_now_unix();
        let state = PersistedState {
            version: STATE_VERSION,
            next_reminder_id: 1,
            next_cron_id: 2,
            reminders: vec![],
            crons: vec![PersistedCron {
                id: "cron-1".into(),
                expression: "not an interval!!!".into(),
                command: "c".into(),
                session_id: None,
                session_command: None,
                if_busy: BusyPolicy::Drop,
                next_fire_unix: now_unix + 100,
            }],
        };
        let mut sched = Scheduler::new();
        let outcome = sched.load_persisted(&state, 3600);
        assert!(outcome.future_crons.is_empty());
        assert_eq!(outcome.skipped_crons, vec!["cron-1"]);
        assert_eq!(sched.cron_count(), 0);
        // The id counter still moved above the skipped id.
        let e = Instant::now();
        assert_eq!(
            sched.add_cron("5s".into(), "n".into(), None, BusyPolicy::Drop, e).unwrap(),
            "cron-2"
        );
    }

    // --- FIX1: pending startup items are visible and cancellable in the
    // scheduler during the startup grace window ---

    #[test]
    fn overdue_cron_is_visible_with_original_id_and_held_during_grace() {
        let now_unix = epoch_now_unix();
        let state = PersistedState {
            version: STATE_VERSION,
            next_reminder_id: 1,
            next_cron_id: 2,
            reminders: vec![],
            crons: vec![PersistedCron {
                id: "cron-1".into(),
                expression: "10s".into(),
                command: "ping".into(),
                session_id: Some("pty-1".into()),
                session_command: Some("claude".into()),
                if_busy: BusyPolicy::Wait,
                next_fire_unix: now_unix - 120, // overdue: held during the grace window
            }],
        };
        let mut sched = Scheduler::new();
        let outcome = sched.load_persisted(&state, 3600);
        assert_eq!(outcome.overdue_crons.len(), 1);

        // cron_list during the grace window shows the overdue cron with its
        // original id, so an agent that checks (ours do: "verify crons, do
        // NOT recreate blindly") sees it and does NOT create a duplicate.
        assert_eq!(sched.cron_count(), 1);
        let listed = sched.list_cron()[0];
        assert_eq!(listed.id, "cron-1");
        assert_eq!(listed.expression, "10s");
        assert_eq!(listed.command, "ping");
        assert_eq!(listed.session_id, Some("pty-1".into()));
        assert_eq!(listed.if_busy, BusyPolicy::Wait);

        // ...but the scheduler must not fire it before the grace releases it.
        let e = Instant::now();
        assert!(sched.tick(e + Duration::from_secs(1)).is_empty());
        assert!(sched.tick(e + Duration::from_secs(60)).is_empty());
    }

    #[test]
    fn overdue_cron_delete_during_grace_cancels_the_held_fire() {
        let now_unix = epoch_now_unix();
        let state = PersistedState {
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
                next_fire_unix: now_unix - 120,
            }],
        };
        let mut sched = Scheduler::new();
        let _ = sched.load_persisted(&state, 3600);

        // cron_delete during the window removes the held entry: it must
        // never fire, not even once when the grace would have released it.
        assert!(sched.remove_cron("cron-1").is_ok());
        assert_eq!(sched.cron_count(), 0);
        let e = Instant::now();
        assert!(sched.tick(e + Duration::from_secs(1)).is_empty());
        assert!(sched.tick(e + Duration::from_secs(120)).is_empty());
    }

    #[test]
    fn late_reminder_is_visible_with_original_id_and_held_during_grace() {
        let now_unix = epoch_now_unix();
        let state = PersistedState {
            version: STATE_VERSION,
            next_reminder_id: 2,
            next_cron_id: 1,
            reminders: vec![PersistedReminder {
                id: "reminder-1".into(),
                message: "launch the GPU job".into(),
                session_id: Some("pty-1".into()),
                session_command: Some("claude".into()),
                fire_at_unix: now_unix - 1800, // late but within the max
                startup_hold: None,
            }],
            crons: vec![],
        };
        let mut sched = Scheduler::new();
        let outcome = sched.load_persisted(&state, 3600);
        assert_eq!(outcome.late.len(), 1);

        // reminder_list during the grace window shows the late reminder with
        // its original id and message, so it is visible and cancellable.
        assert_eq!(sched.reminder_count(), 1);
        let listed = sched.list_reminders(Instant::now());
        let (r, _) = listed.iter().find(|(r, _)| r.id == "reminder-1").expect("visible");
        assert_eq!(r.message, "launch the GPU job");
        assert_eq!(r.session_id, Some("pty-1".into()));

        // ...but it must not fire before the startup grace releases it.
        let e = Instant::now();
        assert!(sched.tick(e + Duration::from_secs(1)).is_empty());
        assert!(sched.tick(e + Duration::from_secs(60)).is_empty());
    }

    #[test]
    fn late_reminder_cancel_during_grace_means_it_never_fires() {
        let now_unix = epoch_now_unix();
        let state = PersistedState {
            version: STATE_VERSION,
            next_reminder_id: 2,
            next_cron_id: 1,
            reminders: vec![PersistedReminder {
                id: "reminder-1".into(),
                message: "cancellable".into(),
                session_id: None,
                session_command: None,
                fire_at_unix: now_unix - 30,
                startup_hold: None,
            }],
            crons: vec![],
        };
        let mut sched = Scheduler::new();
        let _ = sched.load_persisted(&state, 3600);

        assert!(sched.remove_reminder("reminder-1").is_ok());
        assert_eq!(sched.reminder_count(), 0);
        let e = Instant::now();
        assert!(sched.tick(e + Duration::from_secs(120)).is_empty());
    }

    #[test]
    fn snapshot_during_grace_reclassifies_identically_after_a_crash() {
        // A crash during the grace window must re-classify the held entries
        // the same way on the next start (see the overdue-cron insert above).
        let now_unix = epoch_now_unix();
        let state = PersistedState {
            version: STATE_VERSION,
            next_reminder_id: 2,
            next_cron_id: 2,
            reminders: vec![PersistedReminder {
                id: "reminder-1".into(),
                message: "still wanted".into(),
                session_id: None,
                session_command: None,
                fire_at_unix: now_unix - 30, // late, within max
                startup_hold: None,
            }],
            crons: vec![PersistedCron {
                id: "cron-1".into(),
                expression: "1m".into(),
                command: "tick".into(),
                session_id: None,
                session_command: None,
                if_busy: BusyPolicy::Drop,
                next_fire_unix: now_unix - 60, // overdue
            }],
        };
        let mut sched = Scheduler::new();
        let outcome = sched.load_persisted(&state, 3600);
        assert_eq!(outcome.late.len(), 1);
        assert_eq!(outcome.overdue_crons.len(), 1);

        // Snapshot while both entries are still held.
        let snap = sched.to_persisted();
        assert_eq!(snap.reminders.len(), 1);
        assert_eq!(
            snap.reminders[0].fire_at_unix,
            now_unix - 30,
            "held reminder keeps its original due time in the snapshot"
        );
        assert!(snap.reminders[0].startup_hold.is_some());
        assert_eq!(snap.crons.len(), 1);
        assert!(
            snap.crons[0].next_fire_unix <= epoch_now_unix(),
            "held overdue cron stays overdue in the snapshot"
        );

        // The next start after the crash classifies them the same way.
        let mut sched2 = Scheduler::new();
        let outcome2 = sched2.load_persisted(&snap, 3600);
        assert_eq!(outcome2.late.len(), 1);
        assert_eq!(outcome2.late[0].reminder.id, "reminder-1");
        assert_eq!(outcome2.late[0].was_due_unix, now_unix - 30);
        assert_eq!(outcome2.overdue_crons.len(), 1);
        assert_eq!(outcome2.overdue_crons[0].id, "cron-1");
        assert_eq!(sched2.reminder_count(), 1);
        assert_eq!(sched2.cron_count(), 1);
    }

    #[test]
    fn next_wake_ignores_held_startup_entries() {
        let now_unix = epoch_now_unix();
        let state = PersistedState {
            version: STATE_VERSION,
            next_reminder_id: 2,
            next_cron_id: 2,
            reminders: vec![PersistedReminder {
                id: "reminder-1".into(),
                message: "held".into(),
                session_id: None,
                session_command: None,
                fire_at_unix: now_unix - 30,
                startup_hold: None,
            }],
            crons: vec![PersistedCron {
                id: "cron-1".into(),
                expression: "1m".into(),
                command: "tick".into(),
                session_id: None,
                session_command: None,
                if_busy: BusyPolicy::Drop,
                next_fire_unix: now_unix - 60,
            }],
        };
        let mut sched = Scheduler::new();
        let _ = sched.load_persisted(&state, 3600);
        // Held entries cannot fire on their own; counting them as wakes would
        // busy-loop the event loop for the whole grace window.
        assert!(sched.next_wake().is_none());
        // An ordinary entry still drives the wake.
        let e = Instant::now();
        sched.add_reminder("live".into(), None, e + Duration::from_secs(10));
        assert!(sched.next_wake().is_some());
    }

    #[test]
    fn add_with_id_bumps_counters_for_restores() {
        let mut sched = Scheduler::new();
        let e = Instant::now();
        sched.add_reminder_with_id(
            "reminder-5".into(),
            "restored".into(),
            Some("pty-1".into()),
            e + Duration::from_secs(30),
            None,
        );
        assert_eq!(sched.reminder_count(), 1);
        assert_eq!(
            sched.add_reminder("next".into(), None, e + Duration::from_secs(40)),
            "reminder-6"
        );
        sched
            .add_cron_with_id("cron-4".into(), "10s".into(), "c".into(), None, BusyPolicy::Drop, e + Duration::from_secs(10))
            .unwrap();
        assert_eq!(
            sched.add_cron("5s".into(), "n".into(), None, BusyPolicy::Drop, e).unwrap(),
            "cron-5"
        );
    }
}
