//! Persisted scheduler state (wall-clock based) for surviving full restarts.
//!
//! The state file stores unix-epoch seconds for reminder fire times and cron
//! next-fire times, plus identity fields. `Instant` values are process-local
//! and meaningless after a restart, so they are never serialized.

use serde::{Deserialize, Serialize};
use std::time::Instant;

use crate::error::Result;
use crate::{BusyPolicy, CronJob, Reminder, Scheduler};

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
    /// Unix epoch seconds at which the reminder should fire.
    pub fire_at_unix: u64,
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
/// `--late-reminder-max` window: it fires once after startup, prefixed with
/// the lateness and the original due time.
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
    /// Reminders due while down (within the lateness window); NOT added to the
    /// scheduler — the caller fires them once after the startup grace period.
    pub late: Vec<LateReminder>,
    /// Reminders beyond the lateness window; reported, never auto-fired.
    pub missed: Vec<MissedReminder>,
    /// Crons whose next_fire passed while down, exactly as persisted; NOT
    /// added to the scheduler — the caller fires each once after the startup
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
                reminders.push(PersistedReminder {
                    id: r.id.clone(),
                    message: r.message.clone(),
                    session_id: r.session_id.clone(),
                    session_command: None,
                    fire_at_unix: to_unix(r.fire_at),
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
    /// - Reminders due while down are classified as late (fires once after
    ///   startup, with a "[late ...]" prefix) or missed (beyond
    ///   `late_max_secs`; only reported).
    /// - Crons whose next_fire passed are returned once each (no catch-up
    ///   storm) and re-armed by the caller on their normal interval.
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
            let lateness = now_unix.saturating_sub(saved.fire_at_unix);
            if saved.fire_at_unix > now_unix {
                let fire_at = Instant::now() + std::time::Duration::from_secs(saved.fire_at_unix - now_unix);
                self.add_reminder_with_id(
                    saved.id.clone(),
                    saved.message.clone(),
                    saved.session_id.clone(),
                    fire_at,
                );
                outcome.future_reminders.push(saved.id.clone());
            } else if lateness <= late_max_secs {
                outcome.late.push(LateReminder {
                    reminder: Reminder {
                        id: saved.id.clone(),
                        message: saved.message.clone(),
                        session_id: saved.session_id.clone(),
                        fire_at: Some(Instant::now()),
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
                };
                self.cron_jobs.insert(job.id.clone(), job);
                self.mutation_count += 1;
                outcome.future_crons.push(saved.id.clone());
            } else {
                // Overdue: report exactly one fire regardless of how many
                // intervals passed while down. The caller fires it once after
                // the grace period, then re-arms it on its normal interval.
                // Kept as persisted (next_fire in the past) so a crash before
                // delivery re-classifies it the same way on the next start.
                outcome.overdue_crons.push(saved.clone());
            }
        }

        self.next_reminder_id = self.next_reminder_id.max(max_reminder);
        self.next_cron_id = self.next_cron_id.max(max_cron);
        outcome
    }

    /// Add a reminder preserving an explicit id (used when restoring). The id
    /// counter is moved above the given id.
    pub fn add_reminder_with_id(
        &mut self,
        id: String,
        message: String,
        session_id: Option<String>,
        fire_at: Instant,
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
        };
        self.cron_jobs.insert(id.clone(), job);
        self.mutation_count += 1;
        Ok(id)
    }

    /// Re-arm an overdue cron after its single catch-up fire: parse its
    /// interval, set next_fire to `now + interval`, and insert it with its
    /// original id. The id counter is moved above the given id.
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
                },
                PersistedReminder {
                    id: "reminder-2".into(),
                    message: "a bit late".into(),
                    session_id: None,
                    session_command: None,
                    fire_at_unix: now_unix - 30,
                },
                PersistedReminder {
                    id: "reminder-3".into(),
                    message: "way too late".into(),
                    session_id: None,
                    session_command: None,
                    fire_at_unix: now_unix - 100_000,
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
        // Late and missed reminders are NOT in the scheduler (the caller owns
        // their one-shot delivery).
        assert_eq!(sched.reminder_count(), 1);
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
        // Not auto-scheduled: delivery is the caller's job.
        assert_eq!(sched.cron_count(), 0);

        // After the caller fires it once and re-arms it, it continues on its
        // normal interval without a catch-up storm.
        let e = Instant::now();
        let job = CronJob {
            id: saved.id.clone(),
            expression: saved.expression.clone(),
            command: saved.command.clone(),
            session_id: saved.session_id.clone(),
            if_busy: saved.if_busy,
            interval: None,
            next_fire: None,
        };
        sched.arm_cron(job, e).unwrap();
        // Arming schedules the NEXT fire one interval out; the single
        // catch-up fire itself is delivered by the caller from the pending
        // item, not by tick.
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

    #[test]
    fn add_with_id_bumps_counters_for_restores() {
        let mut sched = Scheduler::new();
        let e = Instant::now();
        sched.add_reminder_with_id(
            "reminder-5".into(),
            "restored".into(),
            Some("pty-1".into()),
            e + Duration::from_secs(30),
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
