//! Live reload support via execv().
//!
//! Saves application state to a temp file, clears CLOEXEC on PTY master FDs,
//! and exec's the new binary. On startup, detects the restore file and
//! reconstructs the application state from inherited FDs.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::os::unix::io::RawFd;
use tttt_pty::SessionStatus;

use crate::config::Config;

/// Top-level state saved before execv().
#[derive(Serialize, Deserialize)]
pub struct SavedState {
    /// Format version for forward-compatibility.
    pub version: u32,

    /// Per-session state including PTY master FD numbers.
    pub sessions: Vec<SavedSession>,

    /// Currently active session ID.
    pub active_session: Option<String>,

    /// Ordered session list (tab order).
    pub session_order: Vec<String>,

    /// SessionManager's next_id counter.
    pub next_session_id: u64,

    /// Cron jobs to restore.
    pub cron_jobs: Vec<SavedCronJob>,

    /// Pending reminders to restore (wall-clock fire times). Reminders used
    /// to be ephemeral and lost on reload; they now survive. Entries still
    /// held by the startup grace window carry their hold metadata.
    #[serde(default)]
    pub reminders: Vec<SavedReminder>,

    /// "[missed while down]" summaries that had not been delivered before
    /// the reload; they are released after the reload by the same grace
    /// rule. They stay one-shot startup injects (never listed).
    #[serde(default)]
    pub missed_summaries: Vec<SavedMissedSummary>,

    /// Notification watchers to restore.
    pub watchers: Vec<SavedWatcher>,

    /// Scratchpad key-value store.
    pub scratchpad: HashMap<String, String>,

    /// Sidebar messages (REMINDERS section).
    #[serde(default)]
    pub sidebar_messages: Vec<String>,

    /// App configuration.
    pub config: Config,

    /// Terminal dimensions at time of save.
    pub screen_cols: u16,
    pub screen_rows: u16,

    /// If true, the root session should be killed and relaunched (SIGUSR2 reload).
    #[serde(default)]
    pub restart_root: bool,
}

/// Saved state for a single PTY session.
#[derive(Serialize, Deserialize)]
pub struct SavedSession {
    pub id: String,
    pub name: Option<String>,
    pub command: String,
    pub status: SessionStatus,
    pub cols: u16,
    pub rows: u16,
    /// Raw FD number of the PTY master. Must survive exec (CLOEXEC cleared).
    pub master_fd: RawFd,
    /// Child PID if known (for waitpid/kill after restore).
    pub child_pid: Option<i32>,
    /// Full screen contents with ANSI formatting, for replaying into a fresh vt100 parser.
    #[serde(with = "base64_bytes")]
    pub screen_contents_formatted: Vec<u8>,
    /// True if this is the root session (launched by tttt, not by MCP).
    #[serde(default)]
    pub root: bool,
    /// Working directory the session was launched in, if known.
    #[serde(default)]
    pub working_dir: Option<String>,
}

/// Saved cron job. `startup_hold` marks a cron whose single catch-up fire
/// was still held by the startup grace window when the state was saved: it
/// is restored held (visible, deletable) and released by the grace rule.
#[derive(Serialize, Deserialize)]
pub struct SavedCronJob {
    pub id: String,
    pub expression: String,
    pub command: String,
    pub session_id: Option<String>,
    #[serde(default)]
    pub if_busy: tttt_scheduler::BusyPolicy,
    #[serde(default)]
    pub startup_hold: bool,
}

/// Saved pending reminder. Fire time is wall-clock (unix epoch seconds):
/// `Instant` is process-local and meaningless after execv. `startup_hold`
/// keeps a reminder that came due while tttt was down held across the
/// reload (with its original due time and lateness for the "[late ...]"
/// prefix); `None` for ordinary reminders.
#[derive(Serialize, Deserialize)]
pub struct SavedReminder {
    pub id: String,
    pub message: String,
    pub session_id: Option<String>,
    pub fire_at_unix: u64,
    #[serde(default)]
    pub startup_hold: Option<tttt_scheduler::StartupHold>,
}

/// A "[missed while down]" summary inject saved across a reload.
#[derive(Serialize, Deserialize, Clone)]
pub struct SavedMissedSummary {
    pub text: String,
    pub target: Option<String>,
}

/// Saved notification watcher.
#[derive(Serialize, Deserialize)]
pub struct SavedWatcher {
    pub id: String,
    pub watch_session_id: String,
    pub pattern: String,
    pub inject_text: String,
    pub inject_session_id: String,
    pub one_shot: bool,
}

/// Current format version. v2 adds `reminders` (older v1 files still load:
/// the field is `#[serde(default)]`, so v1 restores simply have no reminders).
/// Later v2 additions are likewise `#[serde(default)]`: the per-entry startup
/// hold flags and `missed_summaries`, so any v2 file loads regardless of which
/// version of the v2 writer produced it.
pub const STATE_VERSION: u32 = 2;

/// Environment variable pointing to the restore state file.
pub const RESTORE_ENV_VAR: &str = "TTTT_RESTORE_FILE";

impl SavedState {
    /// Write this state to a temp file and return the path.
    pub fn write_to_file(&self) -> Result<String, Box<dyn std::error::Error>> {
        let path = format!("/tmp/tttt-restore-{}.json", std::process::id());
        let json = serde_json::to_string(self)?;
        std::fs::write(&path, json)?;
        Ok(path)
    }

    /// Read and delete a saved state file.
    pub fn read_from_file(path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let json = std::fs::read_to_string(path)?;
        let state: Self = serde_json::from_str(&json)?;
        let _ = std::fs::remove_file(path);
        if state.version > STATE_VERSION {
            return Err(format!(
                "saved state version {} is newer than supported version {}",
                state.version, STATE_VERSION
            )
            .into());
        }
        Ok(state)
    }
}

/// Clear CLOEXEC on a file descriptor so it survives execv().
pub fn clear_cloexec(fd: RawFd) -> Result<(), Box<dyn std::error::Error>> {
    nix::fcntl::fcntl(
        fd,
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
    )?;
    Ok(())
}

/// Resolve the path to re-exec. After `cargo build` replaces the binary,
/// `/proc/self/exe` reads "<path> (deleted)" — strip the suffix so we exec
/// the freshly built binary at the original path.
fn fix_deleted_exe_path(exe: std::path::PathBuf) -> std::path::PathBuf {
    let s = exe.to_string_lossy();
    let mut stripped = s.as_ref();
    while let Some(rest) = stripped.strip_suffix(" (deleted)") {
        stripped = rest;
    }
    if stripped.len() == s.len() {
        exe
    } else {
        std::path::PathBuf::from(stripped)
    }
}

/// Perform execv() to replace the current process.
///
/// This function does not return on success.
pub fn exec_self() -> Result<(), Box<dyn std::error::Error>> {
    let exe = fix_deleted_exe_path(std::env::current_exe()?);
    if !exe.exists() {
        return Err(format!("reload binary not found: {}", exe.display()).into());
    }
    let exe_cstr = std::ffi::CString::new(exe.to_string_lossy().as_bytes())?;
    let args: Vec<std::ffi::CString> = std::env::args()
        .map(|a| std::ffi::CString::new(a).unwrap())
        .collect();
    let args_ref: Vec<&std::ffi::CStr> = args.iter().map(|a| a.as_c_str()).collect();
    nix::unistd::execv(&exe_cstr, &args_ref)?;
    unreachable!("execv returned")
}

/// Serde helper for Vec<u8> as base64 in JSON.
mod base64_bytes {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use base64::{Engine, engine::general_purpose::STANDARD};

    pub fn serialize<S: Serializer>(data: &Vec<u8>, ser: S) -> Result<S::Ok, S::Error> {
        STANDARD.encode(data).serialize(ser)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(de)?;
        STANDARD.decode(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_saved_session_backwards_compat_no_working_dir() {
        // State files written by older binaries lack working_dir entirely.
        let json = r#"{
            "id": "pty-1",
            "name": null,
            "command": "bash",
            "status": "Running",
            "cols": 80,
            "rows": 24,
            "master_fd": 5,
            "child_pid": 123,
            "screen_contents_formatted": ""
        }"#;
        let restored: SavedSession = serde_json::from_str(json).unwrap();
        assert_eq!(restored.working_dir, None);
        assert!(!restored.root);
    }

    #[test]
    fn test_saved_session_working_dir_roundtrip() {
        let session = SavedSession {
            id: "pty-1".to_string(),
            name: None,
            command: "bash".to_string(),
            status: SessionStatus::Running,
            cols: 80,
            rows: 24,
            master_fd: 5,
            child_pid: None,
            screen_contents_formatted: Vec::new(),
            root: false,
            working_dir: Some("/proj/x".to_string()),
        };
        let json = serde_json::to_string(&session).unwrap();
        let restored: SavedSession = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.working_dir.as_deref(), Some("/proj/x"));
    }

    #[test]
    fn test_fix_deleted_exe_path() {
        use std::path::PathBuf;
        assert_eq!(
            fix_deleted_exe_path(PathBuf::from("/x/target/debug/tttt (deleted)")),
            PathBuf::from("/x/target/debug/tttt")
        );
        assert_eq!(
            fix_deleted_exe_path(PathBuf::from("/x/target/debug/tttt")),
            PathBuf::from("/x/target/debug/tttt")
        );
        // A staged "<name> (deleted)" file that itself got replaced gains a
        // second suffix; strip them all back to the real binary name.
        assert_eq!(
            fix_deleted_exe_path(PathBuf::from("/x/target/debug/tttt (deleted) (deleted)")),
            PathBuf::from("/x/target/debug/tttt")
        );
    }

    #[test]
    fn test_saved_state_roundtrip() {
        let state = SavedState {
            version: STATE_VERSION,
            sessions: vec![SavedSession {
                id: "pty-1".to_string(),
                name: Some("root".to_string()),
                command: "bash".to_string(),
                status: SessionStatus::Running,
                cols: 80,
                rows: 24,
                master_fd: 5,
                child_pid: Some(12345),
                screen_contents_formatted: b"\x1b[1mhello\x1b[0m world".to_vec(),
                root: true,
                working_dir: Some("/home/user/project".to_string()),
            }],
            active_session: Some("pty-1".to_string()),
            session_order: vec!["pty-1".to_string()],
            next_session_id: 2,
            cron_jobs: vec![SavedCronJob {
                id: "cron-1".to_string(),
                expression: "10s".to_string(),
                command: "check".to_string(),
                session_id: Some("pty-1".to_string()),
                if_busy: tttt_scheduler::BusyPolicy::Drop,
                    startup_hold: false,
            }],
            reminders: vec![SavedReminder {
                id: "reminder-1".to_string(),
                message: "check the ovens".to_string(),
                session_id: Some("pty-1".to_string()),
                fire_at_unix: 1_760_000_000,
                startup_hold: None,
            }],
            missed_summaries: vec![],
            watchers: vec![SavedWatcher {
                id: "notify-1".to_string(),
                watch_session_id: "pty-1".to_string(),
                pattern: r"❯\s*$".to_string(),
                inject_text: "[DONE]".to_string(),
                inject_session_id: "pty-1".to_string(),
                one_shot: true,
            }],
            scratchpad: {
                let mut m = HashMap::new();
                m.insert("key1".to_string(), "value1".to_string());
                m
            },
            sidebar_messages: vec!["hello".to_string(), "world".to_string()],
            config: Config::default(),
            screen_cols: 120,
            screen_rows: 40,
            restart_root: false,
        };

        let json = serde_json::to_string(&state).unwrap();
        let restored: SavedState = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.version, STATE_VERSION);
        assert!(!restored.restart_root);
        assert_eq!(restored.sessions.len(), 1);
        assert_eq!(restored.sessions[0].id, "pty-1");
        assert_eq!(restored.sessions[0].master_fd, 5);
        assert_eq!(restored.sessions[0].child_pid, Some(12345));
        assert_eq!(
            restored.sessions[0].screen_contents_formatted,
            b"\x1b[1mhello\x1b[0m world"
        );
        assert_eq!(restored.active_session, Some("pty-1".to_string()));
        assert_eq!(restored.cron_jobs.len(), 1);
        assert_eq!(restored.reminders.len(), 1);
        assert_eq!(restored.reminders[0].id, "reminder-1");
        assert_eq!(restored.reminders[0].fire_at_unix, 1_760_000_000);
        assert_eq!(restored.watchers.len(), 1);
        assert_eq!(restored.scratchpad.get("key1").unwrap(), "value1");
        assert_eq!(restored.sidebar_messages, vec!["hello", "world"]);
    }

    #[test]
    fn test_saved_state_v1_without_reminders_still_loads() {
        // A v1 state file (written before reminders were persisted) has no
        // `reminders` field; it must keep loading, with zero reminders.
        let json = format!(
            r#"{{
                "version": 1,
                "sessions": [],
                "active_session": null,
                "session_order": [],
                "next_session_id": 1,
                "cron_jobs": [],
                "watchers": [],
                "scratchpad": {{}},
                "config": {{}},
                "screen_cols": 80,
                "screen_rows": 24
            }}"#
        );
        let restored: SavedState = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.version, 1);
        assert!(restored.reminders.is_empty());
        assert!(restored.cron_jobs.is_empty());
    }

    #[test]
    fn test_saved_state_reminders_roundtrip() {
        let state = SavedState {
            version: STATE_VERSION,
            sessions: vec![],
            active_session: None,
            session_order: vec![],
            next_session_id: 1,
            cron_jobs: vec![],
            reminders: vec![
                SavedReminder {
                    id: "reminder-2".to_string(),
                    message: "ping".to_string(),
                    session_id: None,
                    fire_at_unix: 1234567890,
                startup_hold: None,
                },
                SavedReminder {
                    id: "reminder-7".to_string(),
                    message: "pong".to_string(),
                    session_id: Some("pty-3".to_string()),
                    fire_at_unix: 1234569999,
                startup_hold: None,
                },
            ],
            missed_summaries: vec![],
            watchers: vec![],
            scratchpad: HashMap::new(),
            sidebar_messages: vec![],
            config: Config::default(),
            screen_cols: 80,
            screen_rows: 24,
            restart_root: false,
        };
        let json = serde_json::to_string(&state).unwrap();
        let restored: SavedState = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.reminders.len(), 2);
        assert_eq!(restored.reminders[1].id, "reminder-7");
        assert_eq!(restored.reminders[1].session_id, Some("pty-3".to_string()));
        assert_eq!(restored.reminders[1].fire_at_unix, 1234569999);
    }

    #[test]
    fn test_saved_state_held_entries_and_missed_summaries_roundtrip() {
        // Held startup entries (from a fresh start still inside the grace
        // window) and undelivered missed summaries survive the execv with
        // their hold state intact.
        let state = SavedState {
            version: STATE_VERSION,
            sessions: vec![],
            active_session: None,
            session_order: vec![],
            next_session_id: 1,
            cron_jobs: vec![SavedCronJob {
                id: "cron-1".to_string(),
                expression: "30s".to_string(),
                command: "tick".to_string(),
                session_id: None,
                if_busy: tttt_scheduler::BusyPolicy::Drop,
                startup_hold: true,
            }],
            reminders: vec![SavedReminder {
                id: "reminder-2".to_string(),
                message: "was due".to_string(),
                session_id: None,
                fire_at_unix: 1_760_000_000,
                startup_hold: Some(tttt_scheduler::StartupHold {
                    was_due_unix: 1_760_000_000,
                    lateness_secs: 1800,
                }),
            }],
            missed_summaries: vec![SavedMissedSummary {
                text: "[missed while down] reminder-9 (x)".to_string(),
                target: Some("pty-1".to_string()),
            }],
            watchers: vec![],
            scratchpad: HashMap::new(),
            sidebar_messages: vec![],
            config: Config::default(),
            screen_cols: 80,
            screen_rows: 24,
            restart_root: false,
        };
        let json = serde_json::to_string(&state).unwrap();
        let restored: SavedState = serde_json::from_str(&json).unwrap();
        assert!(restored.cron_jobs[0].startup_hold);
        let hold = restored.reminders[0].startup_hold.as_ref().unwrap();
        assert_eq!(hold.was_due_unix, 1_760_000_000);
        assert_eq!(hold.lateness_secs, 1800);
        assert_eq!(restored.missed_summaries.len(), 1);
        assert_eq!(restored.missed_summaries[0].target, Some("pty-1".to_string()));
    }

    #[test]
    fn test_saved_state_file_roundtrip() {
        let state = SavedState {
            version: STATE_VERSION,
            sessions: vec![],
            active_session: None,
            session_order: vec![],
            next_session_id: 1,
            cron_jobs: vec![],
            reminders: vec![],
            missed_summaries: vec![],
            watchers: vec![],
            scratchpad: HashMap::new(),
            sidebar_messages: vec![],
            config: Config::default(),
            screen_cols: 80,
            screen_rows: 24,
            restart_root: false,
        };

        let path = state.write_to_file().unwrap();
        assert!(std::path::Path::new(&path).exists());

        let restored = SavedState::read_from_file(&path).unwrap();
        assert_eq!(restored.version, STATE_VERSION);
        // File should be deleted after read
        assert!(!std::path::Path::new(&path).exists());
    }
}
