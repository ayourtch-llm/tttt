//! Delayed submission of injected terminal input.

use std::time::{Duration, Instant};
use tttt_log::{Direction, LogEvent, LogSink};
use tttt_pty::{
    process_special_keys, PtyBackend, PtySession, ScreenBuffer, SessionManager, SessionStatus,
};

const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

// Absolute offsets from the text write, independently of normal retry timing.
const STARTUP_CHECK_DELAYS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
];
const STARTUP_OUTPUT_IDLE: Duration = Duration::from_secs(1);

struct StartupRetry {
    injected_at: Instant,
    normal_finished: bool,
    checks: usize,
    retries: usize,
}

pub(crate) struct PendingEnter {
    session_id: String,
    text: String,
    fire_at: Instant,
    input_at: Instant,
    quiet_since: Option<Instant>,
    checks: usize,
    retries: usize,
    /// Sent as a bracketed paste, so the composer may show only a placeholder.
    pasted: bool,
    startup: Option<StartupRetry>,
}

impl PendingEnter {
    /// Call immediately after successfully sending the injection, under the
    /// session lock, so later keyboard input or another injection invalidates it.
    pub(crate) fn new<B: PtyBackend>(session: &PtySession<B>, text: &str, now: Instant) -> Self {
        Self {
            session_id: session.id.clone(),
            text: text.strip_prefix("[ENTER]").unwrap_or(text).to_owned(),
            fire_at: now + Duration::from_millis(100),
            input_at: session.last_input_time(),
            quiet_since: None,
            checks: 0,
            retries: 0,
            pasted: session
                .injection_bytes(text)
                .windows(6)
                .any(|w| w == b"\x1b[200~"),
            startup: None,
        }
    }

    /// Opt the exact configured STARTUP delivery into slow recovery.
    pub(crate) fn arm_startup_retry(&mut self, now: Instant) {
        self.startup = Some(StartupRetry {
            injected_at: now,
            normal_finished: false,
            checks: 0,
            retries: 0,
        });
    }

    fn stop_startup(&mut self, logger: &mut impl LogSink, reason: &str) {
        self.log(logger, format!("[STARTUP-ENTER] stopped: {reason}"));
        self.startup = None;
    }

    fn log(&self, logger: &mut impl LogSink, message: String) {
        let _ = logger.log_event(&LogEvent::new(
            self.session_id.clone(),
            Direction::Meta,
            message.into_bytes(),
        ));
    }

    fn give_up(&self, logger: &mut impl LogSink, reason: &str) {
        self.log(
            logger,
            format!("[ENTER-GAVE-UP] {reason} ({} retries)", self.retries),
        );
    }
}

/// Column after a known prompt, including an empty prompt whose trailing space
/// was trimmed by VT100. Some composers use a nonbreaking space instead.
/// Empty prompts must still separate input from history.
pub(crate) fn prompt_input_column(line: &str) -> Option<u16> {
    let trimmed = line.trim_start_matches(' ');
    let mut chars = trimmed.chars();
    if !matches!(chars.next()?, '❯' | '›' | '>' | '$' | '#')
        || !matches!(chars.next(), None | Some(' ' | '\u{a0}'))
    {
        return None;
    }
    Some(((line.len() - trimmed.len()) as u16).saturating_add(2))
}

pub(crate) fn is_input_rule(line: &str) -> bool {
    let line = line.trim();
    line.chars().count() >= 4 && line.chars().all(|c| c == '─' || c == '━')
}

fn normalized_input(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Claude Code's placeholder for a collapsed paste: `[Pasted text #N]`, or
/// `[Pasted text #N +M lines]`. Nothing else may share the composer.
fn is_paste_placeholder(input: &str) -> bool {
    let Some(inner) = input
        .strip_prefix("[Pasted text #")
        .and_then(|rest| rest.strip_suffix(']'))
    else {
        return false;
    };
    let (number, lines) = inner.split_once(' ').unwrap_or((inner, ""));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(number)
        && (lines.is_empty()
            || lines
                .strip_prefix('+')
                .and_then(|l| l.strip_suffix(" lines").or_else(|| l.strip_suffix(" line")))
                .is_some_and(digits))
}

/// A long bracketed paste collapses to a placeholder in Claude Code, so
/// `input_matches` can never see the injected text there and a lost Enter was
/// never retried. Accept the placeholder alone, only in a framed composer;
/// the caller's input-time and pending-input checks still rule out typing.
fn paste_placeholder_pending<B: PtyBackend>(session: &PtySession<B>) -> bool {
    let mut screen = session.screen().screen().clone();
    screen.set_scrollback(0);
    if session.synchronized_output() {
        return false;
    }
    let cols = screen.size().1;
    let lines: Vec<_> = screen.rows(0, cols).collect();
    let Some(start) = lines
        .iter()
        .rposition(|line| prompt_input_column(line).is_some())
    else {
        return false;
    };
    let input_col = prompt_input_column(&lines[start]).unwrap();
    let Some(end) = framed_input_end(&lines, start) else {
        return false;
    };
    if input_col >= cols {
        return false;
    }
    let actual = screen.contents_between(start as u16, input_col, end as u16, cols);
    is_paste_placeholder(&normalized_input(&actual))
}

/// Last input row of a composer framed by rules above and below the prompt,
/// with only blank rows between the top rule and the prompt.
pub(crate) fn framed_input_end(lines: &[String], start: usize) -> Option<usize> {
    let bottom = lines.iter().rposition(|line| is_input_rule(line))?;
    let top = lines[..bottom]
        .iter()
        .rposition(|line| is_input_rule(line))?;
    (top < start
        && start < bottom
        && lines[top + 1..start]
            .iter()
            .all(|line| line.trim().is_empty()))
    .then_some(bottom - 1)
}

/// Require the latest identifiable prompt connected to the cursor, or the last
/// framed composer, independently of cursor position or visibility. Unknown
/// layouts and input whose identifying prefix has scrolled away fail closed.
struct Composer {
    screen: vt100::Screen,
    start: usize,
    input_col: u16,
    end: u16,
    framed_end: Option<usize>,
}

fn input_composer<B: PtyBackend>(session: &PtySession<B>) -> Option<Composer> {
    let mut screen = session.screen().screen().clone();
    screen.set_scrollback(0);
    if session.synchronized_output() {
        return None;
    }
    let (row, col) = screen.cursor_position();
    let (_, cols) = screen.size();
    let lines: Vec<_> = screen.rows(0, cols).collect();
    let start = lines
        .iter()
        .rposition(|line| prompt_input_column(line).is_some())?;
    let input_col = prompt_input_column(&lines[start]).unwrap();
    if input_col >= cols {
        return None;
    }

    let framed_end = framed_input_end(&lines, start);
    let end = if let Some(end) = framed_end {
        end as u16
    } else {
        if start > usize::from(row)
            || screen.hide_cursor()
            || (start == usize::from(row) && col < input_col)
        {
            return None;
        }
        for (continuation, line) in lines
            .iter()
            .enumerate()
            .take(usize::from(row) + 1)
            .skip(start + 1)
        {
            if !screen.row_wrapped((continuation - 1) as u16)
                && (line.trim().is_empty() || !line.starts_with("  "))
            {
                return None;
            }
        }
        row
    };

    Some(Composer {
        screen,
        start,
        input_col,
        end,
        framed_end,
    })
}

fn input_matches<B: PtyBackend>(session: &PtySession<B>, text: &str) -> bool {
    let Some(Composer {
        screen,
        start,
        input_col,
        end,
        framed_end,
    }) = input_composer(session)
    else {
        return false;
    };
    let (rows, cols) = screen.size();
    // Include the prompt column: tabs and wide glyphs must render at the same
    // columns as the real input. A normal screen height also avoids the VT100
    // parser's single-row wrap edge case. Overflow loses the prefix and fails closed.
    let mut expected = ScreenBuffer::with_scrollback(cols, rows.max(2), 0);
    expected.process(&vec![b' '; usize::from(input_col)]);
    expected.process(&process_special_keys(text));
    let first_line = expected
        .screen()
        .rows(input_col, cols - input_col)
        .next()
        .unwrap_or_default();
    let expected_text = normalized_input(&expected.contents());
    let prefix: String = first_line.trim().chars().take(40).collect();
    // A very narrow fragment such as "[CRON" is not a message identity.
    if prefix.chars().count() < expected_text.chars().count().min(16) || prefix.is_empty() {
        return false;
    }
    let mut content_start = start;
    let mut input_lines = screen.rows(input_col, cols - input_col).skip(start);
    let mut actual_first = input_lines.next().unwrap_or_default();
    if let Some(end) = framed_end {
        // A leading Enter in a pasted injection can leave the prompt empty.
        // Only a frame lets us skip blank lines without entering output/history.
        while actual_first.trim().is_empty() && content_start < end {
            content_start += 1;
            if !screen
                .rows(0, input_col)
                .nth(content_start)
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                return false;
            }
            actual_first = input_lines.next().unwrap_or_default();
        }
    }
    if !actual_first.trim_start().starts_with(&prefix) {
        return false;
    }
    // Short messages must not match longer replacement drafts. For cursor-based
    // multiline input, also distinguish continuations from indented output.
    if expected_text.chars().count() <= 40 || (framed_end.is_none() && end as usize > start) {
        let actual = screen.contents_between(content_start as u16, input_col, end, cols);
        return normalized_input(&actual) == expected_text;
    }
    true
}

#[derive(Debug, PartialEq)]
enum StartupInput {
    Unknown,
    Empty,
    Incomplete,
    Matching,
    Different,
}

/// Compare every visible input character, allowing either hard or word wrapping
/// between rows. Only row boundaries may omit a space; text within a row must
/// match exactly after whitespace normalization. History/footer never participates.
fn startup_input<B: PtyBackend>(session: &PtySession<B>, text: &str) -> StartupInput {
    let Some(composer) = input_composer(session) else {
        return StartupInput::Unknown;
    };
    let (_, cols) = composer.screen.size();
    let mut expected = ScreenBuffer::with_scrollback(
        cols,
        u16::try_from(text.len().saturating_add(2)).unwrap_or(u16::MAX),
        0,
    );
    expected.process(&vec![b' '; usize::from(composer.input_col)]);
    expected.process(&process_special_keys(text));
    let expected = normalized_input(&expected.contents());
    let mut remaining = expected.as_str();
    let mut has_text = false;
    for row in composer.start..=usize::from(composer.end) {
        let col = if row == composer.start {
            composer.input_col
        } else {
            0
        };
        let line = composer
            .screen
            .rows(col, cols - col)
            .nth(row)
            .unwrap_or_default();
        let line = normalized_input(&line);
        if line.is_empty() {
            continue;
        }
        has_text = true;
        let Some(rest) = remaining.strip_prefix(&line) else {
            return StartupInput::Different;
        };
        remaining = rest.trim_start();
    }
    if !has_text {
        StartupInput::Empty
    } else if remaining.is_empty() && !expected.is_empty() {
        StartupInput::Matching
    } else {
        // A redraw may have produced only the beginning of the instruction.
        // It is not enough evidence to submit or to identify replacement text.
        StartupInput::Incomplete
    }
}

fn drain_startup_enter<B: PtyBackend>(
    enter: &mut PendingEnter,
    sessions: &mut SessionManager<B>,
    logger: &mut impl LogSink,
    now: Instant,
    input_waiting: &impl Fn(&str) -> bool,
) -> bool {
    let session = match sessions.get_mut(&enter.session_id) {
        Ok(session) => session,
        Err(error) => {
            enter.stop_startup(logger, &format!("target session gone: {error}"));
            return false;
        }
    };
    if session.status() != &SessionStatus::Running {
        enter.stop_startup(logger, "target session exited");
        return false;
    }
    if session.last_input_time() != enter.input_at || input_waiting(&enter.session_id) {
        enter.stop_startup(logger, "intervening input");
        return false;
    }
    if !enter.startup.as_ref().unwrap().normal_finished {
        if drain_normal_enter(enter, sessions, logger, now, input_waiting) {
            return true;
        }
        let Some(startup) = enter.startup.as_mut() else {
            return false;
        };
        startup.normal_finished = true;
    }
    let startup = enter.startup.as_ref().unwrap();
    if now < startup.injected_at + STARTUP_CHECK_DELAYS[startup.checks] {
        return true;
    }
    let session = sessions.get_mut(&enter.session_id).unwrap();
    let reason = match startup_input(session, &enter.text) {
        StartupInput::Different => {
            enter.stop_startup(logger, "composer holds different text");
            return false;
        }
        StartupInput::Unknown => "input composer not identifiable",
        StartupInput::Empty => "composer empty; no evidence of pending instruction",
        StartupInput::Incomplete => "composer shows only a prefix of startup instruction",
        StartupInput::Matching
            if session.idle_seconds_at(now) < STARTUP_OUTPUT_IDLE.as_secs_f64() =>
        {
            "matching input remains but session output is not idle for one second"
        }
        StartupInput::Matching => {
            if let Err(error) = session.send_keys("[ENTER]") {
                enter.stop_startup(logger, &format!("retry send error: {error}"));
                return false;
            }
            enter.input_at = session.last_input_time();
            let startup = enter.startup.as_mut().unwrap();
            startup.retries += 1;
            let retry = startup.retries;
            enter.log(logger, format!("[STARTUP-ENTER-RETRY {retry}] exact startup instruction remains in idle composer"));
            "retry sent; submission remains unconfirmed"
        }
    };
    let startup = enter.startup.as_mut().unwrap();
    // Consume missed deadlines too: a stalled event loop must not send a burst.
    while startup.checks < STARTUP_CHECK_DELAYS.len()
        && now >= startup.injected_at + STARTUP_CHECK_DELAYS[startup.checks]
    {
        startup.checks += 1;
    }
    if startup.checks == STARTUP_CHECK_DELAYS.len() {
        enter.log(logger, format!("[STARTUP-ENTER-GAVE-UP] {reason}"));
        return false;
    }
    enter.log(logger, format!("[STARTUP-ENTER] re-check: {reason}"));
    true
}

pub(crate) fn drain_delayed_enters<B: PtyBackend>(
    pending: &mut Vec<PendingEnter>,
    sessions: &mut SessionManager<B>,
    logger: &mut impl LogSink,
    now: Instant,
    input_waiting: impl Fn(&str) -> bool,
) {
    pending.retain_mut(|enter| {
        if enter.startup.is_some() {
            drain_startup_enter(enter, sessions, logger, now, &input_waiting)
        } else {
            drain_normal_enter(enter, sessions, logger, now, &input_waiting)
        }
    });
}

fn drain_normal_enter<B: PtyBackend>(
    enter: &mut PendingEnter,
    sessions: &mut SessionManager<B>,
    logger: &mut impl LogSink,
    now: Instant,
    input_waiting: &impl Fn(&str) -> bool,
) -> bool {
    if now < enter.fire_at {
        return true;
    }
    let Ok(session) = sessions.get_mut(&enter.session_id) else {
        if enter.quiet_since.is_none() {
            enter.log(
                logger,
                "[NOTIFICATION-DROPPED] delayed Enter: target session gone".into(),
            );
        } else {
            enter.give_up(logger, "target session gone");
        }
        return false;
    };
    let Some(quiet_since) = enter.quiet_since else {
        // Preserve the existing first Enter, including its 100 ms delay.
        // If ownership was already lost, never arm verification for it.
        let owned =
            session.last_input_time() == enter.input_at && !input_waiting(&enter.session_id);
        if let Err(error) = session.send_keys("[ENTER]") {
            enter.log(
                logger,
                format!("[NOTIFICATION-DROPPED] delayed Enter: send error: {error}"),
            );
            if enter.startup.is_some() {
                enter.stop_startup(logger, &format!("initial Enter send error: {error}"));
            }
            return false;
        }
        if !owned {
            enter.give_up(logger, "input changed before initial Enter");
            return false;
        }
        enter.input_at = session.last_input_time();
        enter.quiet_since = Some(enter.input_at);
        enter.fire_at = now + RETRY_DELAYS[0];
        return true;
    };
    if session.status() != &SessionStatus::Running {
        enter.give_up(logger, "target session exited");
        return false;
    }
    if session.last_input_time() != enter.input_at || input_waiting(&enter.session_id) {
        enter.give_up(logger, "intervening input");
        return false;
    }
    // A long injection sent as a bracketed paste may show only Claude Code's
    // "[Pasted text]" placeholder; that still counts as our input pending.
    let placeholder = enter.pasted && paste_placeholder_pending(session);
    let matching = if placeholder {
        true
    } else if enter.startup.is_some() {
        match startup_input(session, &enter.text) {
            StartupInput::Different => {
                enter.stop_startup(logger, "composer holds different text");
                return false;
            }
            StartupInput::Matching => true,
            _ => false,
        }
    } else {
        input_matches(session, &enter.text)
    };
    if !matching {
        // This includes successful submission: history is never sufficient
        // evidence to send another Enter. Do not claim submission succeeded.
        enter.log(
            logger,
            format!(
                "[ENTER-VERIFY] no matching input, stopping ({} retries)",
                enter.retries
            ),
        );
        return false;
    }
    if enter.checks == RETRY_DELAYS.len() {
        enter.give_up(logger, "matching input remains after final check");
        return false;
    }
    // Reuse the existing output-idle clock. Activity consumes a check but
    // does not send Enter. A late echo can settle before the next check;
    // continual output cannot keep this queue entry alive indefinitely.
    let quiet_for = now.saturating_duration_since(quiet_since).as_secs_f64();
    if session.idle_seconds_at(now) >= quiet_for {
        if let Err(error) = session.send_keys("[ENTER]") {
            enter.give_up(logger, &format!("retry send error: {error}"));
            if enter.startup.is_some() {
                enter.stop_startup(logger, &format!("normal retry send error: {error}"));
            }
            return false;
        }
        enter.retries += 1;
        enter.input_at = session.last_input_time();
        enter.log(
            logger,
            format!(
                "[ENTER-RETRY {}] matching injected input is still pending",
                enter.retries
            ),
        );
    }
    enter.checks += 1;
    enter.quiet_since = Some(now);
    enter.fire_at = now
        + RETRY_DELAYS
            .get(enter.checks)
            .copied()
            .unwrap_or(Duration::from_secs(1));
    true
}

/// Stop STARTUP recovery when the shared completion signal or shutdown arrives.
pub(crate) fn cancel_startup_enters(
    pending: &mut Vec<PendingEnter>,
    logger: &mut impl LogSink,
    reason: &str,
) {
    pending.retain_mut(|enter| {
        if enter.startup.is_some() {
            enter.stop_startup(logger, reason);
            false
        } else {
            true
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tttt_pty::{MockPty, PtySession};

    /// Echoes injected text, ignores the first Enter, then submits on the next.
    /// Accepted text remains in history above a fresh prompt, as in an agent UI.
    struct ScriptedPty {
        io: MockPty,
        enters: usize,
        submitted: bool,
        ignore_enters: usize,
        fail_writes: bool,
    }

    impl PtyBackend for ScriptedPty {
        fn write(&mut self, data: &[u8]) -> tttt_pty::Result<()> {
            if self.fail_writes {
                return Err(tttt_pty::PtyError::SessionExited);
            }
            self.io.write(data)?;
            if data == b"\r" {
                self.enters += 1;
                if self.enters > self.ignore_enters {
                    self.submitted = true;
                    self.io.queue_output("\r\nAccepted\r\n❯ ".as_bytes());
                }
            } else {
                self.io.queue_output("\x1b[2J\x1b[H❯ ".as_bytes());
                // Model an app that consumes the injection's leading CR.
                // The captured-screen tests replay the pasted-newline layout.
                self.io
                    .queue_output(data.strip_prefix(b"\r").unwrap_or(data));
            }
            Ok(())
        }

        fn read(&mut self, data: &mut [u8]) -> tttt_pty::Result<usize> {
            self.io.read(data)
        }

        fn resize(&mut self, cols: u16, rows: u16) -> tttt_pty::Result<()> {
            self.io.resize(cols, rows)
        }

        fn kill(&mut self) -> tttt_pty::Result<()> {
            self.io.kill()
        }

        fn try_wait(&mut self) -> tttt_pty::Result<Option<i32>> {
            self.io.try_wait()
        }
    }

    #[derive(Default)]
    struct RecordingLog(Vec<LogEvent>);

    impl LogSink for RecordingLog {
        fn log_event(&mut self, event: &LogEvent) -> tttt_log::Result<()> {
            self.0.push(event.clone());
            Ok(())
        }

        fn flush(&mut self) -> tttt_log::Result<()> {
            Ok(())
        }
    }

    struct Harness {
        sessions: SessionManager<ScriptedPty>,
        pending: Vec<PendingEnter>,
        logger: RecordingLog,
        start: Instant,
    }

    impl Harness {
        fn new(text: &str) -> Self {
            let backend = ScriptedPty {
                io: MockPty::new(80, 24),
                enters: 0,
                submitted: false,
                ignore_enters: 1,
                fail_writes: false,
            };
            let mut session = PtySession::new("target".into(), backend, "claude".into(), 80, 24);
            session.send_keys(text).unwrap();
            session.pump().unwrap();
            let start = Instant::now();
            let pending = vec![PendingEnter::new(&session, text, start)];
            let mut sessions = SessionManager::new();
            sessions.add_session(session).unwrap();
            Self {
                sessions,
                pending,
                logger: RecordingLog::default(),
                start,
            }
        }

        fn tick(&mut self, ms: u64) {
            self.tick_at(self.start + Duration::from_millis(ms));
        }

        fn tick_at(&mut self, now: Instant) {
            drain_delayed_enters(
                &mut self.pending,
                &mut self.sessions,
                &mut self.logger,
                now,
                |_| false,
            );
        }

        fn backend(&self) -> &ScriptedPty {
            self.sessions.get("target").unwrap().backend()
        }
    }

    const STARTUP_TEXT: &str = "STARTUP: Please read docs/startup-session-handoff-instructions.md and follow the instructions in it. When you have finished them, call the tttt_startup_done tool.";
    const STARTUP_SCREEN: &str = include_str!("../tests/fixtures/screen-startup-wrapped.txt");

    fn startup_harness() -> Harness {
        let mut h = Harness::new(STARTUP_TEXT);
        h.pending[0].arm_startup_retry(h.start);
        show_startup_screen(&mut h, "Starting Claude...");
        h.tick(100); // First Enter is ignored while the composer is absent.
        h.tick(1100); // Normal verification cannot identify input yet.
        h
    }

    fn show_startup_screen(h: &mut Harness, screen: &str) {
        let session = h.sessions.get_mut("target").unwrap();
        session.resize(50, 23).unwrap();
        session.backend_mut().io.queue_output(
            format!(
                "\x1b[2J\x1b[H{}\x1b[23;1H",
                screen.trim_end_matches('\n').replace('\n', "\r\n")
            )
            .as_bytes(),
        );
        session.pump().unwrap();
    }

    fn startup_logs(h: &Harness) -> String {
        assert!(h
            .logger
            .0
            .iter()
            .all(|event| event.direction == Direction::Meta));
        h.logger
            .0
            .iter()
            .map(|event| String::from_utf8_lossy(&event.data))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn startup_delayed_composer_retries_at_five_seconds() {
        let mut h = startup_harness();
        h.tick(3000);
        // A wide composer holds the same instruction on one row.
        let session = h.sessions.get_mut("target").unwrap();
        session.resize(180, 23).unwrap();
        session.inject_screen_data(
            format!(
                "\x1b[2J\x1b[H{}\r\n❯ {}\r\n{}\x1b[23;1H",
                "─".repeat(180),
                STARTUP_TEXT,
                "─".repeat(180)
            )
            .as_bytes(),
        );
        h.tick(4999);
        assert_eq!(h.backend().enters, 1);
        h.tick(5000);
        assert_eq!(h.backend().enters, 2, "late composer needs the slow retry");
        assert!(startup_logs(&h).contains("[STARTUP-ENTER-RETRY 1]"));
    }

    #[test]
    fn startup_four_line_framed_fixture_matches_and_retries() {
        let mut h = startup_harness();
        h.tick(3000);
        show_startup_screen(&mut h, STARTUP_SCREEN);
        let session = h.sessions.get("target").unwrap();
        assert_eq!(session.screen().size(), (50, 23));
        assert_eq!(
            STARTUP_SCREEN
                .lines()
                .filter(|line| line.starts_with("  "))
                .count(),
            3
        );
        let rendered: Vec<_> = session.screen().screen().rows(0, 50).collect();
        assert_eq!(rendered, STARTUP_SCREEN.lines().collect::<Vec<_>>());
        assert!(input_matches(session, STARTUP_TEXT));
        assert_eq!(startup_input(session, STARTUP_TEXT), StartupInput::Matching);
        h.tick(5000);
        assert_eq!(h.backend().enters, 2);
        assert!(startup_logs(&h).contains("[STARTUP-ENTER-RETRY 1]"));
    }

    #[test]
    fn startup_different_or_glued_composer_stops_without_enter() {
        for screen in [
            "────────────────────\n❯ human draft\n────────────────────".to_owned(),
            STARTUP_SCREEN.replace("❯ STARTUP", "❯ other STARTUP"),
            STARTUP_SCREEN.replace("tttt_startup_done", "tttt_startup_nope"),
        ] {
            let mut h = startup_harness();
            show_startup_screen(&mut h, &screen);
            for ms in [5000, 15000, 30000] {
                h.tick(ms);
            }
            assert_eq!(h.backend().enters, 1);
            assert!(h.pending.is_empty());
            assert!(
                startup_logs(&h).contains("[STARTUP-ENTER] stopped: composer holds different text")
            );
        }
    }

    #[test]
    fn startup_done_before_five_seconds_cancels_checks() {
        let mut h = startup_harness();
        cancel_startup_enters(
            &mut h.pending,
            &mut h.logger,
            "startup-done signal received",
        );
        show_startup_screen(&mut h, STARTUP_SCREEN);
        for ms in [5000, 15000, 30000] {
            h.tick(ms);
        }
        assert_eq!(h.backend().enters, 1);
        assert!(h.pending.is_empty());
        assert!(startup_logs(&h).contains("[STARTUP-ENTER] stopped: startup-done signal received"));
    }

    #[test]
    fn startup_submitted_empty_composer_never_retries() {
        let mut h = startup_harness();
        show_startup_screen(&mut h, "────────────────────\n❯ \n────────────────────");
        for ms in [5000, 15000, 30000] {
            h.tick(ms);
        }
        assert_eq!(h.backend().enters, 1);
        assert!(h.pending.is_empty());
        assert!(startup_logs(&h).contains("[STARTUP-ENTER-GAVE-UP] composer empty"));
    }

    #[test]
    fn startup_later_checks_are_absolute_and_unknown_layout_is_not_terminal() {
        for appears_at in [5000, 15000, 30000] {
            let mut h = startup_harness();
            for ms in [5000, 15000, 30000] {
                h.tick(ms - 1);
                assert_eq!(h.backend().enters, 1);
                if ms == appears_at {
                    show_startup_screen(&mut h, STARTUP_SCREEN);
                }
                h.tick(ms);
                if ms == appears_at {
                    assert_eq!(h.backend().enters, 2);
                    break;
                }
                assert_eq!(h.backend().enters, 1);
                assert_eq!(
                    h.pending.len(),
                    1,
                    "an unknown composer must remain eligible"
                );
            }
        }
        let mut h = startup_harness();
        for ms in [5000, 15000, 30000, 60000] {
            h.tick(ms);
        }
        assert_eq!(h.backend().enters, 1);
        assert!(h.pending.is_empty());
        let log = startup_logs(&h);
        assert_eq!(log.matches("[STARTUP-ENTER-GAVE-UP]").count(), 1);
        assert!(log.contains("input composer not identifiable"));
    }

    #[test]
    fn startup_retries_are_bounded_without_catching_up_in_a_burst() {
        let mut h = startup_harness();
        h.sessions
            .get_mut("target")
            .unwrap()
            .backend_mut()
            .ignore_enters = usize::MAX;
        show_startup_screen(&mut h, STARTUP_SCREEN);
        for (ms, enters) in [
            (5000, 2),
            (14999, 2),
            (15000, 3),
            (29999, 3),
            (30000, 4),
            (60000, 4),
        ] {
            h.tick(ms);
            assert_eq!(h.backend().enters, enters);
        }
        assert!(h.pending.is_empty());
        assert!(startup_logs(&h).contains("[STARTUP-ENTER-RETRY 3]"));
        assert!(startup_logs(&h).contains("submission remains unconfirmed"));

        let mut h = startup_harness();
        show_startup_screen(&mut h, STARTUP_SCREEN);
        h.tick(31000);
        h.tick(31001);
        assert_eq!(
            h.backend().enters,
            2,
            "one send for all overdue opportunities"
        );
        assert!(h.pending.is_empty());
    }

    #[test]
    fn startup_partial_composer_waits_for_a_complete_instruction() {
        let mut h = startup_harness();
        show_startup_screen(
            &mut h,
            &STARTUP_SCREEN.replace("  call the tttt_startup_done tool.", ""),
        );
        h.tick(5000);
        assert_eq!(h.backend().enters, 1);
        assert_eq!(
            h.pending.len(),
            1,
            "a partially drawn instruction is not replacement input"
        );
        assert!(startup_logs(&h).contains("composer shows only a prefix of startup instruction"));
        show_startup_screen(&mut h, STARTUP_SCREEN);
        h.tick(15000);
        assert_eq!(h.backend().enters, 2);
    }

    #[test]
    fn startup_busy_output_skips_a_check_then_recovers() {
        let mut h = startup_harness();
        show_startup_screen(&mut h, STARTUP_SCREEN); // pump updates the output clock
        let now = Instant::now();
        // Put the first slow deadline immediately after this output, on the
        // actual session clock, without sleeping or changing the idle detector.
        h.start = now - Duration::from_secs(5);
        h.pending[0].startup.as_mut().unwrap().injected_at = h.start;
        h.tick_at(now);
        assert_eq!(h.backend().enters, 1);
        assert_eq!(h.pending.len(), 1);
        assert!(startup_logs(&h).contains("output is not idle for one second"));
        h.tick(15000);
        assert_eq!(h.backend().enters, 2);
    }

    #[test]
    fn startup_intervening_input_cancels_even_before_its_echo_or_next_check() {
        for input in 0..4 {
            let mut h = startup_harness();
            show_startup_screen(&mut h, STARTUP_SCREEN);
            let session = h.sessions.get_mut("target").unwrap();
            match input {
                0 => session.send_raw(b"human").unwrap(),
                1 => {
                    session.try_send_raw(b"human").unwrap();
                }
                2 => session.send_keys("another injection").unwrap(),
                _ => {}
            }
            drain_delayed_enters(
                &mut h.pending,
                &mut h.sessions,
                &mut h.logger,
                h.start + Duration::from_secs(2),
                |_| input == 3,
            );
            assert!(h.pending.is_empty());
            h.tick(5000);
            assert_eq!(h.backend().enters, 1);
            assert!(startup_logs(&h).contains("[STARTUP-ENTER] stopped: intervening input"));
        }
    }

    #[test]
    fn startup_session_loss_and_write_error_log_underlying_reasons() {
        for (failure, reason) in [
            (0, "target session gone: session not found: target"),
            (1, "target session exited"),
            (2, "retry send error: session already exited"),
        ] {
            let mut h = startup_harness();
            show_startup_screen(&mut h, STARTUP_SCREEN);
            match failure {
                0 => h.sessions = SessionManager::new(),
                1 => h.sessions.get_mut("target").unwrap().kill().unwrap(),
                _ => {
                    h.sessions
                        .get_mut("target")
                        .unwrap()
                        .backend_mut()
                        .fail_writes = true
                }
            }
            h.tick(5000);
            assert!(h.pending.is_empty());
            assert!(startup_logs(&h).contains(reason), "{}", startup_logs(&h));
        }
        let mut h = Harness::new(STARTUP_TEXT);
        h.pending[0].arm_startup_retry(h.start);
        h.sessions
            .get_mut("target")
            .unwrap()
            .backend_mut()
            .fail_writes = true;
        h.tick(100);
        assert!(h.pending.is_empty());
        assert!(startup_logs(&h).contains("initial Enter send error: session already exited"));
    }

    #[test]
    fn startup_submitted_retry_does_not_use_matching_history() {
        let mut h = startup_harness();
        show_startup_screen(&mut h, STARTUP_SCREEN);
        h.tick(5000);
        assert!(h.backend().submitted);
        // Replay acceptance with the instruction now in history above an empty frame.
        show_startup_screen(
            &mut h,
            &format!("{STARTUP_TEXT}\nAccepted\n────────────────────\n❯ \n────────────────────"),
        );
        h.tick(15000);
        assert_eq!(h.pending.len(), 1);
        h.tick(30000);
        assert_eq!(h.backend().enters, 2);
        assert!(h.pending.is_empty());
    }

    #[test]
    fn startup_unknown_layouts_fail_closed_and_cursor_connected_prompt_works() {
        for screen in [
            format!("{STARTUP_TEXT}\x1b[?25l"),
            format!("❯ {STARTUP_TEXT}\x1b[?25l"),
            format!("{}\x1b[?2026h", STARTUP_SCREEN.replace('\n', "\r\n")),
        ] {
            let mut h = startup_harness();
            h.sessions
                .get_mut("target")
                .unwrap()
                .inject_screen_data(format!("\x1b[2J\x1b[H{screen}").as_bytes());
            for ms in [5000, 15000, 30000] {
                h.tick(ms);
            }
            assert_eq!(h.backend().enters, 1);
            assert!(startup_logs(&h).contains("input composer not identifiable"));
        }
        let mut h = startup_harness();
        h.sessions
            .get_mut("target")
            .unwrap()
            .inject_screen_data(format!("\x1b[2J\x1b[H❯ {STARTUP_TEXT}").as_bytes());
        h.tick(5000);
        assert_eq!(h.backend().enters, 2);
    }

    #[test]
    fn startup_full_text_guard_also_protects_normal_retries() {
        let mut h = Harness::new(STARTUP_TEXT);
        h.pending[0].arm_startup_retry(h.start);
        show_startup_screen(
            &mut h,
            &STARTUP_SCREEN.replace("tttt_startup_done", "tttt_startup_nope"),
        );
        assert!(
            input_matches(h.sessions.get("target").unwrap(), STARTUP_TEXT),
            "legacy prefix matcher cannot distinguish this replacement"
        );
        h.tick(100);
        h.tick(1100);
        assert_eq!(h.backend().enters, 1);
        assert!(h.pending.is_empty());
        assert!(startup_logs(&h).contains("composer holds different text"));
    }

    #[test]
    fn unarmed_startup_like_notification_keeps_normal_behavior() {
        let mut h = Harness::new(STARTUP_TEXT);
        show_startup_screen(&mut h, "Starting Claude...");
        h.tick(100);
        h.tick(1100);
        assert!(h.pending.is_empty());
        show_startup_screen(&mut h, STARTUP_SCREEN);
        for ms in [5000, 15000, 30000] {
            h.tick(ms);
        }
        assert_eq!(h.backend().enters, 1);
        assert!(!startup_logs(&h).contains("[STARTUP-ENTER"));
    }

    const OBSERVED_SCREEN: &str = include_str!("../tests/fixtures/screen-blank-prompt-cron.txt");
    const OBSERVED_INJECTION: &str = concat!(
        "[ENTER][CRON cron-2]: [CRON hourly] (1) Run `log-read ",
        "status --count`: if N>0 run `log-read status` ",
        "and act on the notes (set reminders for any ",
        "times he names); if exit is not 0, report it. ",
        "(2) bench: check a running bench arm (stall ",
        ">60 min → R1 recovery). Post to chat via #ops ",
        "only on a milestone."
    );

    fn observed_screen_harness(screen: &str) -> Harness {
        captured_screen_harness(screen, OBSERVED_INJECTION, (22, 18))
    }

    fn captured_screen_harness(screen: &str, injection: &str, cursor: (u16, u16)) -> Harness {
        let mut h = Harness::new(injection);
        let session = h.sessions.get_mut("target").unwrap();
        session.resize(50, 24).unwrap();
        // The capture is plain screen rows, so replay with CRLF. tttt reports
        // zero-based cursor coordinates; CUP uses one-based coordinates.
        session.backend_mut().io.queue_output(
            format!(
                "\x1b[2J\x1b[H{}\x1b[{};{}H",
                screen.replace('\n', "\r\n"),
                cursor.0 + 1,
                cursor.1 + 1,
            )
            .as_bytes(),
        );
        session.pump().unwrap();
        assert_eq!(session.cursor_position(), cursor);
        assert_eq!(session.screen().size(), (50, 24));
        let rendered: Vec<_> = session.screen().screen().rows(0, 50).collect();
        for (row, line) in screen.lines().enumerate() {
            assert_eq!(rendered[row], line, "captured row {row}");
        }
        h
    }

    #[derive(serde::Deserialize)]
    struct CapturedComposer {
        cursor: (u16, u16),
        screen: String,
        cron_command: String,
    }

    fn live_composer_capture() -> CapturedComposer {
        let capture: CapturedComposer =
            serde_json::from_str(include_str!("../tests/fixtures/screen-top-rule-cron.json"))
                .unwrap();
        assert_eq!(capture.cursor, (3, 26));
        assert_eq!(capture.screen.lines().nth(4), Some("❯\u{a0}"));
        assert!(is_input_rule(capture.screen.lines().nth(3).unwrap()));
        capture
    }

    #[test]
    fn live_screen_nbsp_prompt_and_top_rule_cursor_match_and_retry() {
        let capture = live_composer_capture();
        let injection = format!("[ENTER][CRON cron-1]: {}", capture.cron_command);
        let mut h = captured_screen_harness(&capture.screen, &injection, capture.cursor);
        assert!(input_matches(
            h.sessions.get("target").unwrap(),
            &h.pending[0].text,
        ));
        h.tick(100);
        assert_eq!(h.backend().enters, 1);
        assert!(!h.backend().submitted);
        h.tick(1100);
        assert_eq!(h.backend().enters, 2);
        assert!(h.backend().submitted);
        assert_eq!(h.logger.0.len(), 1);
        assert!(h.logger.0[0].data.starts_with(b"[ENTER-RETRY 1]"));
    }

    #[test]
    fn live_screen_top_rule_cursor_with_different_text_does_not_retry() {
        let capture = live_composer_capture();
        let injection = format!("[ENTER][CRON cron-1]: {}", capture.cron_command);
        // Preserve the cron ID, layout, and cursor; change only the command.
        let screen = capture.screen.replace("This is a test", "That is a test");
        let mut h = captured_screen_harness(&screen, &injection, capture.cursor);
        assert!(!input_matches(
            h.sessions.get("target").unwrap(),
            &h.pending[0].text,
        ));
        for ms in [100, 1100, 3100, 7100, 8100] {
            h.tick(ms);
        }
        assert_eq!(h.backend().enters, 1);
        assert!(!h.backend().submitted);
        assert!(h.pending.is_empty());
        assert_eq!(h.logger.0.len(), 1);
        assert_eq!(
            h.logger.0[0].data,
            b"[ENTER-VERIFY] no matching input, stopping (0 retries)"
        );
    }

    #[test]
    fn framed_composer_matches_independently_of_cursor_position_and_visibility() {
        let capture = live_composer_capture();
        let injection = format!("[ENTER][CRON cron-1]: {}", capture.cron_command);
        for separator in [' ', '\u{a0}'] {
            let screen = capture.screen.replace("❯\u{a0}", &format!("❯{separator}"));
            for cursor in [
                (0, 0),   // History above the frame.
                (3, 26),  // Top rule, as captured.
                (4, 0),   // Prompt glyph.
                (4, 1),   // Prompt separator, before the input column.
                (4, 49),  // Blank prompt line after the input column.
                (5, 0),   // Input continuation, before the input column.
                (13, 49), // Bottom rule.
                (23, 0),  // Below the frame.
            ] {
                for hidden in [false, true] {
                    let mut h = captured_screen_harness(&screen, &injection, cursor);
                    let session = h.sessions.get_mut("target").unwrap();
                    if hidden {
                        session.inject_screen_data(b"\x1b[?25l");
                    }
                    assert!(
                        input_matches(session, &h.pending[0].text),
                        "separator {separator:?}, cursor {cursor:?}, hidden={hidden}"
                    );
                    h.tick(100);
                    h.tick(1100);
                    assert_eq!(h.backend().enters, 2);
                    assert!(h.backend().submitted);
                }
            }
        }
    }

    #[test]
    fn incomplete_frame_with_cursor_above_prompt_does_not_retry() {
        let text = "[CRON job-7]: check the pending work";
        let rule = "────────────────────";
        for separator in [' ', '\u{a0}'] {
            for (top, bottom) in [("", ""), (rule, ""), ("", rule)] {
                let screen = format!("History\n{top}\n❯{separator}{text}\n{bottom}");
                let mut h = captured_screen_harness(&screen, text, (0, 0));
                assert!(!input_matches(h.sessions.get("target").unwrap(), text));
                h.tick(100);
                h.tick(1100);
                assert_eq!(h.backend().enters, 1);
                assert!(h.pending.is_empty());
            }
        }
    }

    #[test]
    fn observed_screen_blank_prompt_matches_and_retries() {
        let mut h = observed_screen_harness(OBSERVED_SCREEN);
        assert!(input_matches(
            h.sessions.get("target").unwrap(),
            &h.pending[0].text,
        ));
        h.tick(100);
        assert_eq!(h.backend().enters, 1);
        assert!(!h.backend().submitted);
        h.tick(1100);
        assert_eq!(h.backend().enters, 2);
        assert!(h.backend().submitted);
        assert_eq!(h.logger.0.len(), 1);
        assert!(h.logger.0[0].data.starts_with(b"[ENTER-RETRY 1]"));
    }

    #[test]
    fn observed_screen_blank_prompt_with_different_text_does_not_retry() {
        // Keep the same cron ID and line widths, but change the command text.
        let screen = OBSERVED_SCREEN.replace("(1) Run", "(1) Say");
        let mut h = observed_screen_harness(&screen);
        assert!(!input_matches(
            h.sessions.get("target").unwrap(),
            &h.pending[0].text,
        ));
        for ms in [100, 1100, 3100, 7100, 8100] {
            h.tick(ms);
        }
        assert_eq!(h.backend().enters, 1);
        assert!(!h.backend().submitted);
        assert!(h.pending.is_empty());
        assert_eq!(h.logger.0.len(), 1);
        assert_eq!(
            h.logger.0[0].data,
            b"[ENTER-VERIFY] no matching input, stopping (0 retries)"
        );
    }

    #[test]
    fn observed_screen_with_leading_whitespace_lines_matches_and_retries() {
        let screen = OBSERVED_SCREEN.replace("❯\u{a0}\n", "❯\u{a0}  \n    \n  \n");
        let mut h = observed_screen_harness(&screen);
        assert!(input_matches(
            h.sessions.get("target").unwrap(),
            &h.pending[0].text,
        ));
        h.tick(100);
        h.tick(1100);
        assert_eq!(h.backend().enters, 2);
        assert!(h.backend().submitted);
    }

    #[test]
    fn framed_blank_lines_preserve_whole_input_checks_for_short_messages() {
        for text in [
            "[REMINDER: ok]",
            "[REMINDER: \tcheck 界]",
            "[REMINDER: check\r\n  progress]",
        ] {
            for suffix in ["", " human draft"] {
                let mut h = Harness::new(text);
                let session = h.sessions.get_mut("target").unwrap();
                session.inject_screen_data(format!(
                    "\x1b[2J\x1b[H────────────────────\r\n❯ \t\r\n  \t\r\n  {text}{suffix}\r\n────────────────────\r\n  footer\x1b[?25l"
                ).as_bytes());
                assert_eq!(
                    input_matches(session, text),
                    suffix.is_empty(),
                    "text {text:?}, suffix {suffix:?}"
                );
            }
        }
    }

    #[test]
    fn blank_prompt_does_not_skip_nonblank_input_or_frame_boundaries() {
        let text = "[CRON job-7]: check the pending work and report any progress";
        let rule = "────────────────────";
        for screen in [
            format!("❯ \r\n  {text}"),
            format!("{rule}\r\n❯ \r\n  {text}"),
            format!("❯ \r\n  {text}\r\n{rule}"),
            format!("{rule}\r\n❯ \r\n  \r\n{rule}\r\n  {text}"),
            format!("{rule}\r\n❯ \r\n  human draft\r\n  {text}\r\n{rule}"),
            format!("{rule}\r\n❯ \r\nX {text}\r\n{rule}"),
            format!("{rule}\r\n❯ \r\nX \r\n  {text}\r\n{rule}"),
            format!("{rule}\r\n❯ \r\n  {text}\r\n{rule}\r\n{rule}\r\n❯ \r\n  \r\n{rule}"),
        ] {
            let mut h = Harness::new(text);
            let session = h.sessions.get_mut("target").unwrap();
            session.inject_screen_data(format!("\x1b[2J\x1b[H{screen}").as_bytes());
            assert!(!input_matches(session, text), "screen {screen:?}");
            h.tick(100);
            h.tick(1100);
            assert_eq!(h.backend().enters, 1, "screen {screen:?}");
            assert!(h.pending.is_empty());
        }
    }

    #[test]
    fn ignored_first_enter_is_retried_and_submits() {
        let mut h = Harness::new("[CRON job-7]: check the pending work");
        h.tick(99);
        assert_eq!(h.backend().enters, 0);
        h.tick(100);
        assert_eq!(h.backend().enters, 1);
        assert!(!h.backend().submitted);
        h.tick(1099);
        assert_eq!(h.backend().enters, 1);
        h.tick(1100);
        assert_eq!(
            h.backend().enters,
            2,
            "ignored Enter must be retried after one second"
        );
        assert!(h.backend().submitted);

        h.sessions.get_mut("target").unwrap().pump().unwrap();
        h.tick(3100);
        h.tick(7100);
        assert_eq!(
            h.backend().enters,
            2,
            "submitted text in history must not trigger another Enter"
        );
        assert!(h.pending.is_empty());
        assert!(h.logger.0.iter().any(|event| {
            event.session_id == "target"
                && event.direction == Direction::Meta
                && event.data.starts_with(b"[ENTER-RETRY 1]")
        }));
    }

    #[test]
    fn different_input_with_injection_in_history_is_not_submitted() {
        let text = "[CRON job-7]: check the pending work";
        let mut h = Harness::new(text);
        h.tick(100);
        // A redraw replaces the input without a tttt key write. This exercises
        // the screen guard independently of any input-activity cancellation.
        let session = h.sessions.get_mut("target").unwrap();
        session
            .backend_mut()
            .io
            .queue_output(format!("\x1b[2J\x1b[H❯ {text}\r\nAccepted\r\n❯ human draft").as_bytes());
        session.pump().unwrap();
        for ms in [1100, 3100, 7100, 11100] {
            h.tick(ms);
        }
        assert_eq!(h.backend().enters, 1, "never submit replacement input");
        assert!(!h.backend().submitted);
        assert!(h.pending.is_empty());
        assert!(!h
            .logger
            .0
            .iter()
            .any(|event| event.data.starts_with(b"[ENTER-RETRY")));
    }

    #[test]
    fn paste_placeholder_shape_is_exact() {
        for ok in ["[Pasted text #2]", "[Pasted text #12 +40 lines]", "[Pasted text #1 +1 line]"] {
            assert!(is_paste_placeholder(ok), "{ok}");
        }
        for bad in [
            "",
            "[Pasted text #]",
            "[Pasted text #2]short paste",
            "[Pasted text #2] [Pasted text #3]",
            "[Pasted text #x]",
            "[Pasted text #2 +lines]",
            "[Pasted text #2 40 lines]",
        ] {
            assert!(!is_paste_placeholder(bad), "{bad}");
        }
    }

    /// The target collapses the paste: the framed composer shows only Claude
    /// Code's placeholder, never the injected text (observed live 2026-12-19).
    fn placeholder_harness(paste_mode: bool) -> Harness {
        let text = "[CRON job-9]: a long hourly message that the composer collapses";
        let mut h = Harness::new(text);
        let session = h.sessions.get_mut("target").unwrap();
        session.backend_mut().ignore_enters = usize::MAX;
        if paste_mode {
            session.inject_screen_data(b"\x1b[?2004h");
        }
        session.backend_mut().io.queue_output(
            "\x1b[2J\x1b[HAccepted earlier\r\n────────────\r\n❯ [Pasted text #1 +3 lines] \r\n────────────\r\n  paste again to expand"
                .as_bytes(),
        );
        session.pump().unwrap();
        h.pending = vec![PendingEnter::new(session, text, h.start)];
        assert_eq!(h.pending[0].pasted, paste_mode);
        assert!(!input_matches(session, text));
        h
    }

    #[test]
    fn collapsed_paste_placeholder_still_gets_enter_retries() {
        let mut h = placeholder_harness(true);
        for (ms, enters) in [(100, 1), (1100, 2), (3100, 3), (7100, 4), (60000, 4)] {
            h.tick(ms);
            assert_eq!(h.backend().enters, enters, "at {ms} ms");
        }
        assert!(h.pending.is_empty());
        assert!(h
            .logger
            .0
            .iter()
            .any(|event| event.data.starts_with(b"[ENTER-RETRY 1]")));
    }

    #[test]
    fn placeholder_without_paste_injection_is_not_retried() {
        let mut h = placeholder_harness(false);
        for ms in [100, 1100, 3100, 7100] {
            h.tick(ms);
        }
        assert_eq!(h.backend().enters, 1, "a placeholder we did not paste is not ours");
        assert!(h.pending.is_empty());
    }

    #[test]
    fn three_retries_use_backoff_then_log_give_up_once() {
        let mut h = Harness::new("[REMINDER: check the pending work]");
        h.sessions
            .get_mut("target")
            .unwrap()
            .backend_mut()
            .ignore_enters = usize::MAX;
        for (ms, enters) in [
            (100, 1),
            (1099, 1),
            (1100, 2),
            (3099, 2),
            (3100, 3),
            (7099, 3),
            (7100, 4),
            (8099, 4),
            (8100, 4),
            (60000, 4),
        ] {
            h.tick(ms);
            assert_eq!(h.backend().enters, enters, "at {ms} ms");
        }
        assert!(h.pending.is_empty());
        let events: Vec<_> = h
            .logger
            .0
            .iter()
            .map(|event| {
                assert_eq!(event.direction, Direction::Meta);
                assert_eq!(event.session_id, "target");
                String::from_utf8_lossy(&event.data)
            })
            .collect();
        assert_eq!(events.len(), 4);
        for (index, event) in events[..3].iter().enumerate() {
            assert!(event.starts_with(&format!("[ENTER-RETRY {}]", index + 1)));
        }
        assert!(events[3].starts_with("[ENTER-GAVE-UP]"));
    }

    #[test]
    fn successful_initial_enter_does_not_retry_history() {
        let mut h = Harness::new("[CRON job-7]: check the pending work");
        h.sessions
            .get_mut("target")
            .unwrap()
            .backend_mut()
            .ignore_enters = 0;
        h.tick(100);
        h.sessions.get_mut("target").unwrap().pump().unwrap();
        h.tick(1100);
        assert!(h.backend().submitted);
        assert_eq!(h.backend().enters, 1);
        assert!(h.pending.is_empty());
        assert_eq!(h.logger.0.len(), 1);
        assert_eq!(
            h.logger.0[0].data,
            b"[ENTER-VERIFY] no matching input, stopping (0 retries)"
        );
    }

    #[test]
    fn no_matching_input_logs_stop_once_with_retry_count() {
        for retries in 0..=3 {
            for submitted in [false, true] {
                let mut h = Harness::new("[CRON job-7]: check the pending work");
                h.sessions
                    .get_mut("target")
                    .unwrap()
                    .backend_mut()
                    .ignore_enters = if submitted { retries } else { usize::MAX };
                h.tick(100);
                for ms in [1100, 3100, 7100].into_iter().take(retries) {
                    h.tick(ms);
                }

                let session = h.sessions.get_mut("target").unwrap();
                if submitted {
                    session.pump().unwrap();
                } else {
                    session.inject_screen_data(b"\x1b[2J\x1b[HUnknown input layout");
                }
                h.tick([1100, 3100, 7100, 8100][retries]);
                h.tick(60000);
                assert_eq!(h.backend().submitted, submitted);
                assert_eq!(h.backend().enters, retries + 1);
                assert!(h.pending.is_empty());
                let events: Vec<_> = h
                    .logger
                    .0
                    .iter()
                    .filter(|event| event.data.starts_with(b"[ENTER-VERIFY]"))
                    .collect();
                assert_eq!(events.len(), 1, "{retries} retries, submitted={submitted}");
                assert_eq!(events[0].session_id, "target");
                assert_eq!(events[0].direction, Direction::Meta);
                assert_eq!(
                    events[0].data,
                    format!("[ENTER-VERIFY] no matching input, stopping ({retries} retries)")
                        .as_bytes()
                );
            }
        }
    }

    #[test]
    fn late_echo_waits_for_output_silence_then_retries() {
        let mut h = Harness::new("[CRON job-7]: check the pending work");
        h.tick(100);
        // A cursor redraw counts as output even though the text is unchanged.
        let session = h.sessions.get_mut("target").unwrap();
        session.backend_mut().io.queue_output(b"\x1b[0m");
        session.pump().unwrap();
        h.tick(1100);
        assert_eq!(
            h.backend().enters,
            1,
            "output since Enter forbids this retry"
        );
        assert!(!h.pending.is_empty());
        h.tick(3100);
        assert_eq!(h.backend().enters, 2, "late echo has now settled");

        h.sessions.get_mut("target").unwrap().pump().unwrap();
        h.tick(7100);
        h.tick(60000);
        assert_eq!(h.backend().enters, 2);
        assert!(h.pending.is_empty());
        assert_eq!(h.logger.0.len(), 2);
        // The busy check consumed an opportunity but did not send a retry.
        assert_eq!(
            h.logger.0[1].data,
            b"[ENTER-VERIFY] no matching input, stopping (1 retries)"
        );
    }

    #[test]
    fn continuous_output_is_bounded_without_any_retry() {
        let mut h = Harness::new("[CRON job-7]: check the pending work");
        h.tick(100);
        for _ in 0..4 {
            let session = h.sessions.get_mut("target").unwrap();
            session.backend_mut().io.queue_output(b"\x1b[0m");
            session.pump().unwrap();
            // Pump timestamps use the real clock. Accelerate only the deadline
            // so every redraw occurs after the previous quiet interval began.
            let now = Instant::now();
            h.pending[0].fire_at = now;
            h.tick_at(now);
            assert_eq!(h.backend().enters, 1);
        }
        assert_eq!(h.backend().enters, 1);
        assert!(h.pending.is_empty());
        assert_eq!(h.logger.0.len(), 1);
        assert!(h.logger.0[0].data.starts_with(b"[ENTER-GAVE-UP]"));
    }

    #[test]
    fn intervening_input_cancels_even_before_its_echo() {
        for input_kind in 0..3 {
            let mut h = Harness::new("[CRON job-7]: check the pending work");
            h.tick(100);
            let session = h.sessions.get_mut("target").unwrap();
            match input_kind {
                0 => session.send_raw(b"human draft").unwrap(),
                1 => {
                    session.try_send_raw(b"human draft").unwrap();
                }
                _ => session.send_keys("another injection").unwrap(),
            }
            // Do not pump: the screen still contains the original injection.
            h.tick(1100);
            assert_eq!(h.backend().enters, 1);
            assert!(h.pending.is_empty());
            assert!(h.logger.0[0]
                .data
                .starts_with(b"[ENTER-GAVE-UP] intervening input"));
        }
    }

    #[test]
    fn wrapped_unicode_and_rendered_escape_text_matches() {
        for text in [
            "[REMINDER: café 界界 é ".to_owned() + &"long text ".repeat(20) + "]",
            r"[REMINDER: \x1b[31mcolored\x1b[0m café]".to_owned(),
        ] {
            let mut h = Harness::new(&text);
            assert!(input_matches(h.sessions.get("target").unwrap(), &text));
            h.tick(100);
            h.tick(1100);
            assert_eq!(h.backend().enters, 2);
        }
    }

    #[test]
    fn indented_multiline_input_matches_without_using_footer() {
        let text = "[REMINDER: check the pending work and report progress]\r\n  continued input";
        let mut h = Harness::new(text);
        let session = h.sessions.get_mut("target").unwrap();
        session.inject_screen_data(
            "\x1b[2J\x1b[H❯ [REMINDER: check the pending work and report progress]\r\n  continued input\r\n────────────────────\r\n  status footer\x1b[2;18H".as_bytes(),
        );
        assert!(input_matches(session, text));
        session.inject_screen_data(b"\x1b[4;16H");
        assert!(!input_matches(session, text), "footer cursor is not input");
    }

    #[test]
    fn hidden_cursor_unknown_layout_and_blank_input_do_not_match() {
        let text = "[CRON job-7]: check the pending work";
        for screen in [
            format!("❯ {text}\x1b[?25l"),
            format!("output: {text}"),
            format!("❯ {text}\r\n\r\n❯ "),
            format!("❯ {text}\x1b[?2026h"),
        ] {
            let mut h = Harness::new(text);
            let session = h.sessions.get_mut("target").unwrap();
            session.inject_screen_data(format!("\x1b[2J\x1b[H{screen}").as_bytes());
            assert!(!input_matches(session, text), "screen {screen:?}");
        }
    }

    #[test]
    fn gone_exited_and_failed_write_stop_verification() {
        for failure in 0..3 {
            let mut h = Harness::new("[CRON job-7]: check the pending work");
            h.tick(100);
            match failure {
                0 => h.sessions = SessionManager::new(),
                1 => h.sessions.get_mut("target").unwrap().kill().unwrap(),
                _ => {
                    h.sessions
                        .get_mut("target")
                        .unwrap()
                        .backend_mut()
                        .fail_writes = true
                }
            }
            h.tick(1100);
            assert!(h.pending.is_empty());
            assert_eq!(h.logger.0.len(), 1);
            assert!(h.logger.0[0].data.starts_with(b"[ENTER-GAVE-UP]"));
        }
    }

    #[test]
    fn cursor_in_history_cannot_identify_the_current_input() {
        let text = "[CRON job-7]: check the pending work";
        let mut h = Harness::new(text);
        let session = h.sessions.get_mut("target").unwrap();
        session.inject_screen_data(
            format!("\x1b[2J\x1b[H❯ {text}\r\nAccepted\r\n❯ human draft\x1b[1;20H").as_bytes(),
        );
        assert!(!input_matches(session, text));
    }

    #[test]
    fn short_message_must_match_the_whole_input() {
        let text = "[REMINDER: ok]";
        let mut h = Harness::new(text);
        let session = h.sessions.get_mut("target").unwrap();
        session.inject_screen_data(format!("\x1b[2J\x1b[H❯ {text} human draft").as_bytes());
        assert!(!input_matches(session, text));
    }

    #[test]
    fn framed_composer_can_identify_input_with_a_hidden_cursor() {
        let text = "[CRON job-7]: check the pending work";
        let mut h = Harness::new(text);
        let session = h.sessions.get_mut("target").unwrap();
        session.inject_screen_data(format!(
            "\x1b[2J\x1b[HOld conversation\r\n────────────────────\r\n❯ {text}\r\n────────────────────\r\n  status footer\x1b[?25l"
        ).as_bytes());
        assert!(input_matches(session, text));
        h.tick(100);
        h.tick(1100);
        assert_eq!(h.backend().enters, 2);
    }

    #[test]
    fn framed_history_does_not_identify_a_different_current_composer() {
        let text = "[CRON job-7]: check the pending work";
        let mut h = Harness::new(text);
        let session = h.sessions.get_mut("target").unwrap();
        session.inject_screen_data(format!(
            "\x1b[2J\x1b[H❯ {text}\r\nAccepted\r\n────────────────────\r\n❯ different input\r\n────────────────────\r\n  status footer\x1b[?25l"
        ).as_bytes());
        assert!(!input_matches(session, text));
    }

    #[test]
    fn matching_uses_the_actual_prompt_column_for_tabs() {
        let text = r"[REMINDER: \tcheck]";
        let mut h = Harness::new(text);
        assert!(input_matches(h.sessions.get("target").unwrap(), text));
        h.tick(100);
        h.tick(1100);
        assert_eq!(h.backend().enters, 2);
    }

    #[test]
    fn a_narrow_fragment_is_not_a_distinctive_prefix() {
        let text = "[CRON job-7]: check the pending work";
        let mut h = Harness::new(text);
        let session = h.sessions.get_mut("target").unwrap();
        session.resize(10, 24).unwrap();
        session.inject_screen_data(format!("\x1b[2J\x1b[H❯ {text}").as_bytes());
        assert!(!input_matches(session, text));
    }

    #[test]
    fn backpressured_keyboard_input_blocks_retry_before_a_pty_write() {
        let mut h = Harness::new("[CRON job-7]: check the pending work");
        h.tick(100);
        drain_delayed_enters(
            &mut h.pending,
            &mut h.sessions,
            &mut h.logger,
            h.start + Duration::from_millis(1100),
            |id| id == "target",
        );
        assert_eq!(h.backend().enters, 1);
        assert!(h.pending.is_empty());
        assert!(h.logger.0[0]
            .data
            .starts_with(b"[ENTER-GAVE-UP] intervening input"));
    }

    #[test]
    fn indented_output_is_not_a_continuation_of_pending_input() {
        let text = "[CRON job-7]: check the pending work and report any progress";
        let mut h = Harness::new(text);
        let session = h.sessions.get_mut("target").unwrap();
        session.inject_screen_data(
            format!("\x1b[2J\x1b[H❯ {text}\r\n  accepted and working").as_bytes(),
        );
        assert!(!input_matches(session, text));
    }

    #[test]
    fn scheduler_leading_enter_is_excluded_from_message_identity() {
        for text in [
            "[ENTER][CRON job-7]: check the pending work",
            "[ENTER][REMINDER: check the pending work]",
        ] {
            let mut h = Harness::new(text);
            h.tick(100);
            h.tick(1100);
            assert_eq!(h.backend().enters, 2);
            assert!(h.backend().submitted);
        }
    }

    #[test]
    fn failed_initial_enter_keeps_existing_drop_event_and_does_not_arm_retries() {
        for gone in [false, true] {
            let mut h = Harness::new("[CRON job-7]: check the pending work");
            if gone {
                h.sessions = SessionManager::new();
            } else {
                h.sessions
                    .get_mut("target")
                    .unwrap()
                    .backend_mut()
                    .fail_writes = true;
            }
            h.tick(100);
            h.tick(1100);
            assert!(h.pending.is_empty());
            assert_eq!(h.logger.0.len(), 1);
            assert!(h.logger.0[0].data.starts_with(b"[NOTIFICATION-DROPPED]"));
        }
    }

    #[test]
    fn a_late_event_loop_tick_does_not_burst_retries() {
        let mut h = Harness::new("[CRON job-7]: check the pending work");
        h.sessions
            .get_mut("target")
            .unwrap()
            .backend_mut()
            .ignore_enters = usize::MAX;
        h.tick(100);
        h.tick(10000);
        assert_eq!(h.backend().enters, 2);
        h.tick(10000);
        h.tick(11999);
        assert_eq!(h.backend().enters, 2);
        h.tick(12000);
        assert_eq!(h.backend().enters, 3);
    }

    #[test]
    fn cursor_above_last_prompt_does_not_match() {
        let text = "[CRON job-7]: check the pending work, then report on the queue state";
        let mut h = Harness::new(text);
        let session = h.sessions.get_mut("target").unwrap();
        session.inject_screen_data(
            format!("\x1b[2J\x1b[HSome output\r\nmore output\r\n❯ {text}\x1b[1;1H").as_bytes(),
        );
        assert!(!input_matches(session, text));
    }

    #[test]
    fn input_before_initial_enter_does_not_arm_verification() {
        let mut h = Harness::new("[CRON job-7]: check the pending work");
        h.sessions
            .get_mut("target")
            .unwrap()
            .send_raw(b"x")
            .unwrap();
        h.tick(100);
        assert_eq!(h.backend().enters, 1);
        assert!(h.pending.is_empty());
        assert!(h.logger.0[0]
            .data
            .starts_with(b"[ENTER-GAVE-UP] input changed before initial Enter"));
    }
}
