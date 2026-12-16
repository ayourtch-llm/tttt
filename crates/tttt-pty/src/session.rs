use crate::backend::PtyBackend;
use crate::error::{PtyError, Result};
use crate::keys::process_special_keys;
use crate::screen::ScreenBuffer;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Unique identifier for a terminal session.
pub type SessionId = String;

/// Status of a terminal session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionStatus {
    Running,
    Exited(i32),
}

/// Metadata about a terminal session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMetadata {
    pub id: SessionId,
    pub command: String,
    pub status: SessionStatus,
    pub cols: u16,
    pub rows: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip)]
    pub created_at: Option<Instant>,
    /// True if this is the root session.
    #[serde(default)]
    pub root: bool,
    /// Working directory the session was launched in, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
}

/// A terminal session combining a PTY backend with a VT100 screen buffer.
///
/// The generic parameter `B` allows injecting a `MockPty` for testing.
/// The session is synchronous — the caller drives I/O via `pump()`.
pub struct PtySession<B: PtyBackend> {
    pub id: SessionId,
    pub name: Option<String>,
    backend: B,
    screen: ScreenBuffer,
    terminal_replies: Vec<u8>,
    status: SessionStatus,
    command: String,
    created_at: Instant,
    last_output_time: Instant,
    last_input_time: Instant,
    capture_file: Option<std::fs::File>,
    capture_path: Option<String>,
    capture_bytes: u64,
    /// True if this is the root session (the first session launched by tttt).
    root: bool,
    /// Working directory the session was launched in, if known.
    working_dir: Option<String>,
}

impl<B: PtyBackend> PtySession<B> {
    /// Create a new session with the given backend and dimensions.
    pub fn new(id: SessionId, backend: B, command: String, cols: u16, rows: u16) -> Self {
        Self {
            id,
            name: None,
            backend,
            screen: ScreenBuffer::new(cols, rows),
            terminal_replies: Vec::new(),
            status: SessionStatus::Running,
            command,
            created_at: Instant::now(),
            last_output_time: Instant::now(),
            last_input_time: Instant::now(),
            capture_file: None,
            capture_path: None,
            capture_bytes: 0,
            root: false,
            working_dir: None,
        }
    }

    /// Mark this session as the root session.
    pub fn set_root(&mut self, root: bool) {
        self.root = root;
    }

    /// Check if this is the root session.
    pub fn is_root(&self) -> bool {
        self.root
    }

    /// Set the optional name for this session.
    pub fn set_name(&mut self, name: String) {
        self.name = Some(name);
    }

    /// Record the working directory this session was launched in.
    pub fn set_working_dir(&mut self, dir: impl Into<String>) {
        self.working_dir = Some(dir.into());
    }

    /// Working directory the session was launched in, if known.
    pub fn working_dir(&self) -> Option<&str> {
        self.working_dir.as_deref()
    }

    /// Read available output from the PTY and feed it to the screen buffer.
    /// Returns the number of bytes read.
    pub fn pump(&mut self) -> Result<usize> {
        let (n, _) = self.pump_raw()?;
        Ok(n)
    }

    /// Read available output from the PTY, feed to screen buffer, and return raw bytes.
    /// Returns (bytes_read, raw_data). The raw data can be used for logging.
    pub fn pump_raw(&mut self) -> Result<(usize, Vec<u8>)> {
        if self.status != SessionStatus::Running {
            return Ok((0, Vec::new()));
        }
        let mut buf = [0u8; 32768];
        let n = self.backend.read(&mut buf)?;
        if n > 0 {
            // Bound the backlog if a child sends queries without reading replies.
            if self.terminal_replies.len() < buf.len() {
                self.screen
                    .process_with_replies(&buf[..n], &mut self.terminal_replies);
            } else {
                self.screen.process(&buf[..n]);
            }
            self.flush_terminal_replies();
            self.last_output_time = Instant::now();
            if let Some(ref mut file) = self.capture_file {
                file.write_all(&buf[..n])?;
                self.capture_bytes += n as u64;
            }
        }
        self.update_status()?;
        Ok((n, buf[..n].to_vec()))
    }

    /// Replies are terminal protocol traffic and must leave user idle time alone.
    pub fn flush_terminal_replies(&mut self) {
        if !self.terminal_replies.is_empty() {
            match self.backend.try_write(&self.terminal_replies) {
                Ok(n) => {
                    self.terminal_replies.drain(..n);
                }
                Err(_) => self.terminal_replies.clear(),
            }
        }
    }

    /// Begin capturing raw PTY output to a temp file.
    /// Returns (capture_id, file_path). Only one capture per session is allowed at a time.
    pub fn start_capture(&mut self) -> Result<(String, String)> {
        if self.capture_file.is_some() {
            return Err(PtyError::CaptureAlreadyActive);
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let capture_id = format!("{}-{}", self.id, ts);
        let file_path = format!("/tmp/tttt-capture-{}.raw", capture_id);
        let file = std::fs::File::create(&file_path)?;
        self.capture_file = Some(file);
        self.capture_path = Some(file_path.clone());
        self.capture_bytes = 0;
        Ok((capture_id, file_path))
    }

    /// Stop capturing raw PTY output.
    /// Returns (file_path, bytes_written).
    pub fn stop_capture(&mut self) -> Result<(String, u64)> {
        if self.capture_file.is_none() {
            return Err(PtyError::NoCaptureActive);
        }
        let file_path = self.capture_path.take().unwrap_or_default();
        let bytes = self.capture_bytes;
        self.capture_file = None;
        self.capture_bytes = 0;
        Ok((file_path, bytes))
    }

    /// Send keys to the PTY, processing special key sequences.
    pub fn send_keys(&mut self, keys: &str) -> Result<()> {
        if self.status != SessionStatus::Running {
            return Err(PtyError::SessionExited);
        }
        self.last_input_time = Instant::now();
        let data = process_special_keys(keys);
        self.backend.write(&data)
    }

    /// Encode auto-submitted text. A fast run of ordinary keystrokes can make
    /// a TUI treat even the subsequent Enter as a pasted newline. Give it an
    /// explicit paste boundary when requested, leaving the submit key separate.
    pub fn injection_bytes(&self, text: &str) -> Vec<u8> {
        if !self.screen.screen().bracketed_paste() {
            return process_special_keys(text);
        }
        let data = process_special_keys(&text.replace("\r\n", "\n"));

        // Scheduler messages start with a real Enter. Preserve key macros,
        // binary escapes and already-framed pastes as raw keystrokes.
        let (prefix, body) = data.split_at(usize::from(text.starts_with("[ENTER]")));
        if body.is_empty()
            || std::str::from_utf8(body).is_err()
            || body.iter().any(|b| b.is_ascii_control() && *b != b'\n')
        {
            return data;
        }
        [prefix, b"\x1b[200~", body, b"\x1b[201~"].concat()
    }

    pub fn send_injection(&mut self, text: &str) -> Result<()> {
        self.send_raw(&self.injection_bytes(text))
    }

    /// Send raw bytes to the PTY without special key processing.
    pub fn send_raw(&mut self, data: &[u8]) -> Result<()> {
        if self.status != SessionStatus::Running {
            return Err(PtyError::SessionExited);
        }
        self.last_input_time = Instant::now();
        self.backend.write(data)
    }

    /// Attempt one non-blocking raw write, returning the number of bytes sent.
    pub fn try_send_raw(&mut self, data: &[u8]) -> Result<usize> {
        if self.status != SessionStatus::Running {
            return Err(PtyError::SessionExited);
        }
        let n = self.backend.try_write(data)?;
        if n > 0 {
            self.last_input_time = Instant::now();
        }
        Ok(n)
    }

    /// Get the plain text contents of the screen.
    pub fn get_screen(&self) -> String {
        self.screen.contents()
    }

    /// Get the screen contents with ANSI formatting.
    pub fn get_screen_formatted(&self) -> Vec<u8> {
        self.screen.contents_formatted()
    }

    /// Get the ANSI diff since last call. Used by the TUI for efficient rendering.
    pub fn screen_diff(&mut self) -> Vec<u8> {
        self.screen.contents_diff()
    }

    /// Get cursor position as (row, col), 0-indexed.
    pub fn cursor_position(&self) -> (u16, u16) {
        self.screen.cursor_position()
    }

    /// Resize the terminal.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        self.backend.resize(cols, rows)?;
        self.screen.resize(cols, rows);
        Ok(())
    }

    /// Kill the session's process.
    pub fn kill(&mut self) -> Result<()> {
        self.backend.kill()?;
        self.update_status()?;
        Ok(())
    }

    /// Get current session status.
    pub fn status(&self) -> &SessionStatus {
        &self.status
    }

    /// Get session metadata.
    pub fn metadata(&self) -> SessionMetadata {
        SessionMetadata {
            id: self.id.clone(),
            command: self.command.clone(),
            status: self.status.clone(),
            cols: self.screen.size().0,
            rows: self.screen.size().1,
            name: self.name.clone(),
            created_at: Some(self.created_at),
            root: self.root,
            working_dir: self.working_dir.clone(),
        }
    }

    /// Feed raw bytes directly into the screen buffer (bypassing the PTY backend).
    /// Used to replay saved screen state after a live reload.
    pub fn inject_screen_data(&mut self, data: &[u8]) {
        self.screen.process(data);
    }

    /// Access the screen buffer directly.
    pub fn screen(&self) -> &ScreenBuffer {
        &self.screen
    }

    /// Check if the session's terminal has synchronized output mode active (DEC 2026).
    pub fn synchronized_output(&self) -> bool {
        self.screen.screen().synchronized_output()
    }

    /// Access the PTY backend (for getting raw fd, etc.).
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Replace the PTY backend (for respawning the child process in place).
    /// Resets session status to Running and clears the screen.
    pub fn replace_backend(&mut self, backend: B, cols: u16, rows: u16) {
        self.backend = backend;
        self.status = SessionStatus::Running;
        self.screen = ScreenBuffer::new(cols, rows);
    }

    /// Access the PTY backend mutably (for testing and live-reload state injection).
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Get scrollback buffer contents (text that scrolled off the visible screen).
    pub fn get_scrollback(&self, max_lines: usize) -> Vec<String> {
        self.screen.get_scrollback(max_lines)
    }

    /// Set scrollback buffer depth.
    pub fn set_scrollback(&mut self, lines: usize) {
        self.screen.set_scrollback(lines);
    }

    /// Set scroll viewing offset for the screen (0 = live, N = scrolled back).
    pub fn set_scroll_offset(&mut self, offset: usize) {
        self.screen.set_scroll_offset(offset);
    }

    /// Get current scroll offset.
    pub fn scroll_offset(&self) -> usize {
        self.screen.scroll_offset()
    }

    /// Get max scroll offset (scrollback line count).
    pub fn max_scroll_offset(&self) -> usize {
        self.screen.max_scroll_offset()
    }

    /// Seconds since the session last produced any output.
    pub fn idle_seconds(&self) -> f64 {
        self.idle_seconds_at(Instant::now())
    }

    /// Output silence at a caller-supplied event-loop time.
    pub fn idle_seconds_at(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.last_output_time).as_secs_f64()
    }

    /// Last input activity, shared by direct input and injected keys.
    pub fn last_input_time(&self) -> Instant {
        self.last_input_time
    }

    /// Seconds since the session last received any keyboard input.
    pub fn input_idle_seconds(&self) -> f64 {
        self.last_input_time.elapsed().as_secs_f64()
    }

    /// The last non-empty line of visible screen content, trimmed.
    /// Returns an empty string if the screen is blank.
    pub fn last_non_empty_line(&self) -> String {
        let contents = self.screen.contents();
        for line in contents.lines().rev() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        String::new()
    }

    /// Check and update the session status from the backend.
    fn update_status(&mut self) -> Result<()> {
        if self.status == SessionStatus::Running {
            if let Some(code) = self.backend.try_wait()? {
                self.status = SessionStatus::Exited(code);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MockPty;

    fn make_session() -> PtySession<MockPty> {
        let mock = MockPty::new(80, 24);
        PtySession::new("test-1".to_string(), mock, "bash".to_string(), 80, 24)
    }

    #[test]
    fn test_session_creation_running() {
        let session = make_session();
        assert_eq!(*session.status(), SessionStatus::Running);
        assert_eq!(session.id, "test-1");
    }

    #[test]
    fn test_session_metadata() {
        let session = make_session();
        let meta = session.metadata();
        assert_eq!(meta.id, "test-1");
        assert_eq!(meta.command, "bash");
        assert_eq!(meta.status, SessionStatus::Running);
        assert_eq!(meta.cols, 80);
        assert_eq!(meta.rows, 24);
    }

    #[test]
    fn test_session_working_dir() {
        let mut session = make_session();
        assert_eq!(session.working_dir(), None);
        assert_eq!(session.metadata().working_dir, None);
        session.set_working_dir("/proj/x");
        assert_eq!(session.working_dir(), Some("/proj/x"));
        assert_eq!(session.metadata().working_dir.as_deref(), Some("/proj/x"));
    }

    #[test]
    fn test_session_metadata_serde_working_dir_compat() {
        // None working_dir is skipped on serialize (old-client compatibility)
        let session = make_session();
        let json = serde_json::to_string(&session.metadata()).unwrap();
        assert!(!json.contains("working_dir"));
        // Metadata JSON from older versions (no working_dir) still parses
        let old_json = r#"{"id":"x","command":"sh","status":"Running","cols":80,"rows":24}"#;
        let meta: SessionMetadata = serde_json::from_str(old_json).unwrap();
        assert_eq!(meta.working_dir, None);
    }

    #[test]
    fn injection_respects_paste_mode_and_preserves_key_macros() {
        let mut session = make_session();
        session.inject_screen_data(b"\x1b[?2004h");
        assert_eq!(session.injection_bytes("hello"), b"\x1b[200~hello\x1b[201~");
        assert_eq!(
            session.injection_bytes("first\r\nsecond"),
            b"\x1b[200~first\nsecond\x1b[201~"
        );
        for keys in [
            "^C",
            "[UP]",
            "[PASTE_START]text[PASTE_END]",
            "a[ENTER]b",
            "\\xff",
        ] {
            assert_eq!(session.injection_bytes(keys), process_special_keys(keys));
        }
        session.send_keys("raw[ENTER]").unwrap();
        assert_eq!(session.backend().input_buf, b"raw\r");
        session.inject_screen_data(b"\x1b[?2004l");
        assert_eq!(session.injection_bytes("hello"), b"hello");
    }

    #[test]
    fn test_session_send_keys() {
        let mut session = make_session();
        session.send_keys("hello").unwrap();
        // Access the mock backend to verify
        // We need to check that "hello" was written
        // Since we can't easily access the backend, let's verify via a different path
        // send_keys processes special keys, "hello" has none
    }

    #[test]
    fn test_session_send_keys_special() {
        let mut session = make_session();
        session.send_keys("^C").unwrap();
        // Ctrl-C should become byte 0x03
    }

    #[test]
    fn test_session_send_raw() {
        let mut session = make_session();
        session.send_raw(b"\x03").unwrap();
    }

    #[test]
    fn test_session_pump_reads_output() {
        let mut mock = MockPty::new(80, 24);
        mock.queue_output(b"prompt$ ");
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        let n = session.pump().unwrap();
        assert_eq!(n, 8);
        assert!(session.get_screen().contains("prompt$"));
    }

    #[test]
    fn test_session_pump_empty() {
        let mut session = make_session();
        let n = session.pump().unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn test_session_get_screen() {
        let mut mock = MockPty::new(80, 24);
        mock.queue_output(b"hello world");
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        session.pump().unwrap();
        assert!(session.get_screen().contains("hello world"));
    }

    #[test]
    fn test_session_cursor_position() {
        let mut mock = MockPty::new(80, 24);
        mock.queue_output(b"hi");
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        session.pump().unwrap();
        assert_eq!(session.cursor_position(), (0, 2));
    }

    #[test]
    fn cursor_reports_follow_resized_pane_and_query_order() {
        let mut session = make_session();
        session.resize(100, 30).unwrap();
        let last_input = session.last_input_time();
        session.backend_mut().queue_output(b"\x1b[?1049h\x1b[29;91H\x1b[6");
        session.pump().unwrap();
        assert!(session.backend().input_buf.is_empty());

        let output = b"n\x1b[30;100Hx\x1b[6n\x1b[H\x1b[6n\x1b[?6n\x1b[5n";
        session.backend_mut().queue_output(output);
        assert_eq!(session.pump_raw().unwrap().1, output);
        assert_eq!(session.backend().input_buf, b"\x1b[29;91R\x1b[30;100R\x1b[1;1R");
        assert_eq!(session.last_input_time(), last_input);
    }

    #[test]
    fn cursor_reports_use_origin_and_survive_terminal_reset() {
        let mut session = make_session();
        session.backend_mut().queue_output(
            b"\x1b[5;20r\x1b[?6h\x1b[2;3H\x1b[6n\x1bc\x1b[6n",
        );
        session.pump().unwrap();
        assert_eq!(session.backend().input_buf, b"\x1b[2;3R\x1b[1;1R");
    }

    #[test]
    fn test_session_resize() {
        let mut session = make_session();
        session.resize(120, 40).unwrap();
        let meta = session.metadata();
        assert_eq!(meta.cols, 120);
        assert_eq!(meta.rows, 40);
    }

    #[test]
    fn test_session_kill() {
        let mut session = make_session();
        session.kill().unwrap();
        assert!(matches!(*session.status(), SessionStatus::Exited(_)));
    }

    #[test]
    fn test_session_send_keys_after_exit_fails() {
        let mut session = make_session();
        session.kill().unwrap();
        let result = session.send_keys("hello");
        assert!(result.is_err());
    }

    #[test]
    fn test_session_send_raw_after_exit_fails() {
        let mut session = make_session();
        session.kill().unwrap();
        let result = session.send_raw(b"hello");
        assert!(result.is_err());
    }

    #[test]
    fn test_session_pump_after_exit() {
        let mut session = make_session();
        session.kill().unwrap();
        let n = session.pump().unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn test_session_pump_raw_returns_bytes() {
        let mut mock = MockPty::new(80, 24);
        mock.queue_output(b"raw output data");
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        let (n, raw) = session.pump_raw().unwrap();
        assert_eq!(n, 15);
        assert_eq!(raw, b"raw output data");
        // Screen should also have the content
        assert!(session.get_screen().contains("raw output data"));
    }

    #[test]
    fn test_session_pump_raw_empty() {
        let mut session = make_session();
        let (n, raw) = session.pump_raw().unwrap();
        assert_eq!(n, 0);
        assert!(raw.is_empty());
    }

    #[test]
    fn test_session_screen_diff() {
        let mut mock = MockPty::new(80, 24);
        mock.queue_output(b"new text");
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        let _ = session.screen_diff(); // consume initial state
        session.pump().unwrap();
        let diff = session.screen_diff();
        assert!(!diff.is_empty());
    }

    #[test]
    fn test_session_set_scrollback() {
        let mut session = make_session();
        session.set_scrollback(5000);
        assert_eq!(session.screen().scrollback_lines(), 5000);
    }

    #[test]
    fn test_session_scroll_offset_default_zero() {
        let session = make_session();
        assert_eq!(session.scroll_offset(), 0);
    }

    #[test]
    fn test_session_scroll_offset_passthrough() {
        let mut mock = MockPty::new(80, 5);
        let mut output = String::new();
        for i in 0..20 {
            output.push_str(&format!("line {}\r\n", i));
        }
        mock.queue_output(output.as_bytes());
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 5);
        session.pump().unwrap();
        assert!(session.max_scroll_offset() > 0, "should have scrollback");
        session.set_scroll_offset(3);
        assert_eq!(session.scroll_offset(), 3);
        session.set_scroll_offset(0);
        assert_eq!(session.scroll_offset(), 0);
    }

    #[test]
    fn test_session_status_updates_on_pump() {
        let mut mock = MockPty::new(80, 24);
        mock.exit_code = Some(42);
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        session.pump().unwrap();
        assert_eq!(*session.status(), SessionStatus::Exited(42));
    }

    #[test]
    fn test_session_send_keys_large_message() {
        // Verify that large messages (>1KB) can be sent without error.
        // This exercises the write path that previously failed with EAGAIN on real PTYs.
        let mock = MockPty::new(80, 24);
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        let large_msg = "x".repeat(2000);
        session.send_keys(&large_msg).unwrap();
    }

    #[test]
    fn test_session_send_raw_large_message() {
        let mock = MockPty::new(80, 24);
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        let large_data = vec![b'A'; 4096];
        session.send_raw(&large_data).unwrap();
    }

    #[test]
    fn test_session_try_send_raw_reports_progress() {
        let mock = MockPty::new(80, 24);
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        assert_eq!(session.try_send_raw(b"abc").unwrap(), 3);
        assert_eq!(session.backend().input_buf, b"abc");
    }

    #[test]
    fn test_session_inject_screen_data() {
        let mut session = make_session();
        session.inject_screen_data(b"injected content");
        assert!(session.get_screen().contains("injected content"));
    }

    #[test]
    fn test_session_inject_screen_data_with_ansi() {
        let mut session = make_session();
        session.inject_screen_data(b"\x1b[1mBOLD\x1b[0m normal");
        let screen = session.get_screen();
        assert!(screen.contains("BOLD"));
        assert!(screen.contains("normal"));
    }

    #[test]
    fn test_start_capture_returns_capture_id_and_path() {
        let mut session = make_session();
        let (capture_id, file_path) = session.start_capture().unwrap();
        assert!(!capture_id.is_empty());
        assert!(file_path.starts_with("/tmp/tttt-capture-"));
        assert!(file_path.ends_with(".raw"));
        // cleanup
        let _ = std::fs::remove_file(&file_path);
    }

    #[test]
    fn test_start_capture_twice_returns_error() {
        let mut session = make_session();
        let (_, file_path) = session.start_capture().unwrap();
        let result = session.start_capture();
        assert!(matches!(result, Err(PtyError::CaptureAlreadyActive)));
        let _ = std::fs::remove_file(&file_path);
    }

    #[test]
    fn test_stop_capture_without_start_returns_error() {
        let mut session = make_session();
        let result = session.stop_capture();
        assert!(matches!(result, Err(PtyError::NoCaptureActive)));
    }

    #[test]
    fn test_capture_writes_pty_output() {
        let mut mock = MockPty::new(80, 24);
        mock.queue_output(b"captured data");
        let mut session = PtySession::new("cap1".to_string(), mock, "bash".to_string(), 80, 24);
        let (_, file_path) = session.start_capture().unwrap();
        session.pump().unwrap();
        let (returned_path, bytes) = session.stop_capture().unwrap();
        assert_eq!(returned_path, file_path);
        assert_eq!(bytes, 13);
        let contents = std::fs::read(&file_path).unwrap();
        assert_eq!(contents, b"captured data");
        let _ = std::fs::remove_file(&file_path);
    }

    #[test]
    fn test_capture_stops_writing_after_stop() {
        // Pump while capturing, stop, then pump again — only first bytes in file.
        let mut mock = MockPty::new(80, 24);
        mock.queue_output(b"before");
        let mut session = PtySession::new("cap2".to_string(), mock, "bash".to_string(), 80, 24);
        let (_, file_path) = session.start_capture().unwrap();
        // Pump once — captures "before"
        session.pump().unwrap();
        let (_, bytes) = session.stop_capture().unwrap();
        assert_eq!(bytes, 6);
        // Queue more output and pump after stop — should NOT be written to file
        session.backend_mut().queue_output(b"after");
        session.pump().unwrap();
        let contents = std::fs::read(&file_path).unwrap();
        assert_eq!(contents, b"before");
        let _ = std::fs::remove_file(&file_path);
    }

    #[test]
    fn test_capture_empty_session_zero_bytes() {
        let mut session = make_session();
        let (_, file_path) = session.start_capture().unwrap();
        session.pump().unwrap();
        let (_, bytes) = session.stop_capture().unwrap();
        assert_eq!(bytes, 0);
        let _ = std::fs::remove_file(&file_path);
    }

    #[test]
    fn test_idle_seconds_initially_small() {
        let session = make_session();
        assert!(session.idle_seconds() < 1.0);
    }

    #[test]
    fn test_idle_seconds_resets_after_output() {
        let mut mock = MockPty::new(80, 24);
        mock.queue_output(b"hello");
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        std::thread::sleep(std::time::Duration::from_millis(20));
        session.pump().unwrap();
        // After pumping output, idle_seconds should be near zero
        assert!(session.idle_seconds() < 0.5);
    }

    #[test]
    fn test_last_non_empty_line_with_content() {
        let mut mock = MockPty::new(80, 24);
        mock.queue_output(b"first line\r\nsecond line\r\n");
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        session.pump().unwrap();
        assert_eq!(session.last_non_empty_line(), "second line");
    }

    #[test]
    fn test_last_non_empty_line_skips_trailing_empty() {
        let mut mock = MockPty::new(80, 24);
        mock.queue_output(b"some text\r\n\r\n\r\n");
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        session.pump().unwrap();
        assert_eq!(session.last_non_empty_line(), "some text");
    }

    #[test]
    fn test_last_non_empty_line_empty_screen() {
        let session = make_session();
        assert_eq!(session.last_non_empty_line(), "");
    }

    #[test]
    fn test_last_non_empty_line_single_line() {
        let mut mock = MockPty::new(80, 24);
        mock.queue_output(b"prompt$ ");
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 24);
        session.pump().unwrap();
        assert_eq!(session.last_non_empty_line(), "prompt$");
    }

    #[test]
    fn test_session_get_scrollback() {
        let mut mock = MockPty::new(80, 5);
        // Queue output that overflows the 5-row screen
        let mut output = String::new();
        for i in 0..15 {
            output.push_str(&format!("line {}\r\n", i));
        }
        mock.queue_output(output.as_bytes());
        let mut session = PtySession::new("t1".to_string(), mock, "bash".to_string(), 80, 5);
        session.pump().unwrap();
        let scrollback = session.get_scrollback(100);
        assert!(!scrollback.is_empty(), "should have scrollback after overflow");
        let joined = scrollback.join("\n");
        assert!(joined.contains("line 0"), "scrollback should contain earliest line");
    }

    // === SessionMetadata PartialEq tests ===

    fn make_metadata(id: &str, name: Option<&str>, status: SessionStatus) -> SessionMetadata {
        SessionMetadata {
            id: id.to_string(),
            command: "bash".to_string(),
            status,
            cols: 80,
            rows: 24,
            name: name.map(|s| s.to_string()),
            created_at: None,
            root: false,
            working_dir: None,
        }
    }

    #[test]
    fn test_metadata_equal_when_identical() {
        let a = make_metadata("s1", Some("main"), SessionStatus::Running);
        let b = make_metadata("s1", Some("main"), SessionStatus::Running);
        assert_eq!(a, b);
    }

    #[test]
    fn test_metadata_different_name() {
        let a = make_metadata("s1", Some("main"), SessionStatus::Running);
        let b = make_metadata("s1", Some("worker"), SessionStatus::Running);
        assert_ne!(a, b);
    }

    #[test]
    fn test_metadata_name_added() {
        let a = make_metadata("s1", None, SessionStatus::Running);
        let b = make_metadata("s1", Some("named"), SessionStatus::Running);
        assert_ne!(a, b);
    }

    #[test]
    fn test_metadata_status_changed() {
        let a = make_metadata("s1", Some("main"), SessionStatus::Running);
        let b = make_metadata("s1", Some("main"), SessionStatus::Exited(0));
        assert_ne!(a, b);
    }

    #[test]
    fn test_metadata_different_count_detected_via_vec() {
        let v1 = vec![make_metadata("s1", None, SessionStatus::Running)];
        let v2 = vec![
            make_metadata("s1", None, SessionStatus::Running),
            make_metadata("s2", None, SessionStatus::Running),
        ];
        assert_ne!(v1, v2);
    }

    #[test]
    fn test_metadata_vec_equal_when_same() {
        let v1 = vec![
            make_metadata("s1", Some("a"), SessionStatus::Running),
            make_metadata("s2", None, SessionStatus::Exited(1)),
        ];
        let v2 = v1.clone();
        assert_eq!(v1, v2);
    }
}
