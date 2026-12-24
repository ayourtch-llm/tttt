//! Warn the root agent shortly before Claude Code auto-compacts.
//!
//! Claude Code shows `N% until auto-compact` in the status row directly above
//! its input box once the context is nearly full (from about 5%). When the
//! warning is enabled, tttt asks the agent once to write and commit a handoff
//! file and refresh into it with `tttt_clear_and_read_handoff_md`.

use crate::injected_enter::{framed_input_end, is_input_rule, prompt_input_column};
use std::path::Path;
use std::time::{Duration, Instant};
use tttt_pty::{PtyBackend, PtySession};

/// How often the screen is inspected.
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// The indicator must stay away this long before another warning is allowed,
/// so a brief repaint or a competing notice does not cause a second one.
const REARM_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reading {
    /// No input box on screen (dialog, startup, half-painted frame).
    Unknown,
    /// The input box is there, without the indicator.
    Absent,
    Percent(u8),
}

/// Parse `N% until auto-compact` out of a status row. The number must start
/// the row or follow a ` · ` separator, so quoted text does not count.
fn parse_status_row(row: &str) -> Option<u8> {
    let (before, _) = row.split_once("% until auto-compact")?;
    let lead = before.trim_end_matches(|c: char| c.is_ascii_digit());
    if !lead.trim().is_empty() && !lead.ends_with("· ") {
        return None;
    }
    before[lead.len()..].parse().ok().filter(|p| *p <= 100)
}

fn read_lines(lines: &[String]) -> Reading {
    let Some(prompt) = lines.iter().rposition(|l| prompt_input_column(l).is_some()) else {
        return Reading::Unknown;
    };
    if framed_input_end(lines, prompt).is_none() {
        return Reading::Unknown;
    }
    // Only the row touching the box: the conversation above it and the draft
    // inside it may legitimately contain the same words.
    lines[..prompt]
        .iter()
        .rposition(|l| is_input_rule(l))
        .and_then(|top| top.checked_sub(1))
        .and_then(|row| parse_status_row(&lines[row]))
        .map_or(Reading::Absent, Reading::Percent)
}

pub(crate) fn read_session<B: PtyBackend>(session: &PtySession<B>) -> Reading {
    if session.synchronized_output() {
        return Reading::Unknown;
    }
    let mut screen = session.screen().screen().clone();
    screen.set_scrollback(0);
    let cols = screen.size().1;
    read_lines(&screen.rows(0, cols).collect::<Vec<_>>())
}

/// Tracks one approach to auto-compaction, so that it is warned about once.
#[derive(Debug, Default)]
pub(crate) struct CompactWarn {
    last_check: Option<Instant>,
    warned: bool,
    absent_since: Option<Instant>,
}

impl CompactWarn {
    /// Rate limit for the screen inspection.
    pub(crate) fn check_due(&mut self, now: Instant) -> bool {
        if self.last_check.is_some_and(|t| now.duration_since(t) < CHECK_INTERVAL) {
            return false;
        }
        self.last_check = Some(now);
        true
    }

    /// Returns the percentage to warn about, at most once per approach.
    /// While `can_inject` is false the warning stays due.
    pub(crate) fn observe(
        &mut self,
        reading: Reading,
        threshold: u8,
        can_inject: bool,
        now: Instant,
    ) -> Option<u8> {
        match reading {
            Reading::Unknown => None,
            Reading::Percent(p) if p <= threshold => {
                self.absent_since = None;
                if self.warned || !can_inject {
                    return None;
                }
                self.warned = true;
                Some(p)
            }
            Reading::Absent | Reading::Percent(_) => {
                let since = *self.absent_since.get_or_insert(now);
                if now.duration_since(since) >= REARM_AFTER {
                    self.warned = false;
                }
                None
            }
        }
    }
}

/// The request typed into the agent. A configured `--inject-file` is the
/// handoff file; otherwise suggest `handoff.md`.
pub(crate) fn warning_text(percent: u8, handoff: Option<&Path>) -> String {
    let file = match handoff {
        Some(path) => path.display().to_string(),
        None => "handoff.md (or the handoff file this project already uses)".to_string(),
    };
    format!(
        "CONTEXT WARNING: {percent}% until auto-compact. Please write your current state, decisions, \
         any background work still running and the next steps to {file}, commit it, then call the \
         tttt_clear_and_read_handoff_md tool with that file to refresh into it."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = "────────────────────────────────────────";

    fn screen(status: &str, draft: &str) -> Vec<String> {
        [
            "⏺ Everything is saved.",
            "",
            "✻ Churned for 25s · done 19:03 · 2 shells still running",
            status,
            RULE,
            draft,
            RULE,
            "  ⏵⏵ bypass permissions on · 2 shells · ↓ to manage",
        ]
        .map(String::from)
        .to_vec()
    }

    #[test]
    fn reads_the_status_row_above_the_input_box() {
        // As seen in a real session, right-aligned with other notices after it.
        let row = "          1% until auto-compact · Update available · run brew upgrade claude-code@latest";
        assert_eq!(read_lines(&screen(row, "❯ ")), Reading::Percent(1));
        assert_eq!(read_lines(&screen("      5% until auto-compact", "❯ ")), Reading::Percent(5));
        assert_eq!(
            read_lines(&screen("  Some notice · 12% until auto-compact", "❯ draft")),
            Reading::Percent(12)
        );
    }

    #[test]
    fn ignores_the_phrase_anywhere_else() {
        assert_eq!(read_lines(&screen("   Update available", "❯ ")), Reading::Absent);
        // In the draft, in the conversation, or quoted right above the box.
        assert_eq!(read_lines(&screen("", "❯ 2% until auto-compact")), Reading::Absent);
        let mut lines = screen("", "❯ ");
        lines[0] = "2% until auto-compact".into();
        assert_eq!(read_lines(&lines), Reading::Absent);
        assert_eq!(
            read_lines(&screen("detect \"2% until auto-compact\"", "❯ ")),
            Reading::Absent
        );
        for bad in ["% until auto-compact", "999% until auto-compact", "101% until auto-compact"] {
            assert_eq!(read_lines(&screen(bad, "❯ ")), Reading::Absent, "{bad}");
        }
    }

    #[test]
    fn no_input_box_is_unknown() {
        assert_eq!(read_lines(&[]), Reading::Unknown);
        let dialog = ["2% until auto-compact", "Do you want to proceed?", "❯ 1. Yes", "  2. No"]
            .map(String::from);
        assert_eq!(read_lines(&dialog), Reading::Unknown);
    }

    #[test]
    fn input_box_on_the_first_row_has_no_status_row() {
        assert_eq!(read_lines(&screen("", "❯ ")[4..]), Reading::Absent);
    }

    #[test]
    fn warns_once_and_only_at_the_threshold() {
        let now = Instant::now();
        let mut warn = CompactWarn::default();
        assert_eq!(warn.observe(Reading::Percent(6), 5, true, now), None);
        assert_eq!(warn.observe(Reading::Percent(5), 5, true, now), Some(5));
        assert_eq!(warn.observe(Reading::Percent(4), 5, true, now), None);
    }

    #[test]
    fn stays_due_until_it_can_be_injected() {
        let now = Instant::now();
        let mut warn = CompactWarn::default();
        assert_eq!(warn.observe(Reading::Percent(5), 5, false, now), None);
        assert_eq!(warn.observe(Reading::Percent(4), 5, true, now), Some(4));
    }

    #[test]
    fn rearms_only_after_a_lasting_absence() {
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let mut warn = CompactWarn::default();
        assert_eq!(warn.observe(Reading::Percent(3), 5, true, t0), Some(3));
        // Two short gaps do not add up.
        assert_eq!(warn.observe(Reading::Absent, 5, true, at(1)), None);
        assert_eq!(warn.observe(Reading::Percent(3), 5, true, at(50)), None);
        assert_eq!(warn.observe(Reading::Absent, 5, true, at(51)), None);
        assert_eq!(warn.observe(Reading::Unknown, 5, true, at(100)), None);
        assert_eq!(warn.observe(Reading::Percent(2), 5, true, at(101)), None);
        // Compacted or cleared: gone for a minute, so the next one counts.
        assert_eq!(warn.observe(Reading::Absent, 5, true, at(102)), None);
        assert_eq!(warn.observe(Reading::Absent, 5, true, at(162)), None);
        assert_eq!(warn.observe(Reading::Percent(5), 5, true, at(163)), Some(5));
    }

    #[test]
    fn checks_are_rate_limited() {
        let t0 = Instant::now();
        let mut warn = CompactWarn::default();
        assert!(warn.check_due(t0));
        assert!(!warn.check_due(t0 + Duration::from_millis(500)));
        assert!(warn.check_due(t0 + Duration::from_secs(1)));
    }

    #[test]
    fn warning_names_the_file_and_the_refresh_tool() {
        let text = warning_text(2, None);
        assert!(text.contains("2% until auto-compact"), "{text}");
        assert!(text.contains("handoff.md"), "{text}");
        assert!(text.contains("commit"), "{text}");
        assert!(text.contains("tttt_clear_and_read_handoff_md"), "{text}");
        assert!(!text.contains('\n'));
        let text = warning_text(2, Some(Path::new("docs/STATE.md")));
        assert!(text.contains("docs/STATE.md"), "{text}");
        assert!(!text.contains("handoff.md ("), "{text}");
    }
}
