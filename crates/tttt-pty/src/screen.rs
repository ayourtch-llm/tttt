/// VT100 terminal screen buffer wrapping the vt100 crate.
///
/// Maintains a virtual terminal grid and interprets ANSI escape sequences
/// from PTY output to track the terminal state.
pub struct ScreenBuffer {
    parser: vt100::Parser,
    prev_screen: vt100::Screen,
    cols: u16,
    rows: u16,
    scrollback_lines: usize,
}

impl ScreenBuffer {
    /// Create a new screen buffer with the given dimensions.
    pub fn new(cols: u16, rows: u16) -> Self {
        Self::with_scrollback(cols, rows, 1000)
    }

    /// Create a new screen buffer with custom scrollback depth.
    pub fn with_scrollback(cols: u16, rows: u16, scrollback: usize) -> Self {
        let parser = vt100::Parser::new(rows, cols, scrollback);
        let prev_screen = parser.screen().clone();
        Self {
            parser,
            prev_screen,
            cols,
            rows,
            scrollback_lines: scrollback,
        }
    }

    /// Feed raw bytes from PTY output into the parser.
    pub fn process(&mut self, data: &[u8]) {
        self.parser.process(data);
    }

    pub(crate) fn process_with_replies(&mut self, data: &[u8], replies: &mut Vec<u8>) {
        self.parser.process_with_replies(data, replies);
    }

    /// Get the plain text contents of the visible screen.
    pub fn contents(&self) -> String {
        self.parser.screen().contents()
    }

    /// Get the screen contents with ANSI formatting codes.
    pub fn contents_formatted(&self) -> Vec<u8> {
        self.parser.screen().contents_formatted()
    }

    /// Get the ANSI diff between current screen and last snapshot.
    /// This is the key optimization for efficient rendering — only
    /// the changed bytes need to be written to the real terminal.
    pub fn contents_diff(&mut self) -> Vec<u8> {
        let diff = self.parser.screen().contents_diff(&self.prev_screen);
        self.prev_screen = self.parser.screen().clone();
        diff
    }

    /// Get current cursor position as (row, col), 0-indexed.
    pub fn cursor_position(&self) -> (u16, u16) {
        self.parser.screen().cursor_position()
    }

    /// Get screen dimensions.
    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// Resize the screen buffer.
    /// No-op if dimensions haven't changed (avoids unnecessary work).
    pub fn resize(&mut self, cols: u16, rows: u16) {
        if self.cols == cols && self.rows == rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.parser.set_size(rows, cols);
        self.prev_screen = self.parser.screen().clone();
    }

    /// Set scrollback buffer depth. Recreates the parser.
    /// No-op if depth hasn't changed (avoids wiping screen content).
    pub fn set_scrollback(&mut self, lines: usize) {
        if self.scrollback_lines == lines {
            return;
        }
        self.scrollback_lines = lines;
        self.parser = vt100::Parser::new(self.rows, self.cols, lines);
        self.prev_screen = self.parser.screen().clone();
    }

    /// Get the scrollback buffer depth.
    pub fn scrollback_lines(&self) -> usize {
        self.scrollback_lines
    }

    /// Access the underlying vt100 screen for advanced operations.
    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    /// Get lines from the scrollback buffer (text that scrolled off the visible screen).
    /// Returns up to `max_lines` lines in chronological order (oldest first).
    pub fn get_scrollback(&self, max_lines: usize) -> Vec<String> {
        self.parser.screen().scrollback_contents(max_lines)
    }

    /// Set the scroll viewing position (0 = live view, N = scrolled back N lines).
    /// This affects what screen.cell() returns — it shifts the visible window.
    pub fn set_scroll_offset(&mut self, offset: usize) {
        self.parser.set_scrollback(offset);
    }

    /// Get the current scroll position.
    pub fn scroll_offset(&self) -> usize {
        self.parser.screen().scrollback()
    }

    /// Get the maximum scroll offset (actual lines stored in scrollback, not capacity).
    pub fn max_scroll_offset(&self) -> usize {
        self.parser.screen().scrollback_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_creates_correct_dimensions() {
        let buf = ScreenBuffer::new(80, 24);
        assert_eq!(buf.size(), (80, 24));
    }

    #[test]
    fn test_with_scrollback() {
        let buf = ScreenBuffer::with_scrollback(80, 24, 5000);
        assert_eq!(buf.scrollback_lines(), 5000);
    }

    #[test]
    fn test_process_output_updates_contents() {
        let mut buf = ScreenBuffer::new(80, 24);
        buf.process(b"hello world");
        let contents = buf.contents();
        assert!(contents.contains("hello world"));
    }

    #[test]
    fn test_cursor_position_initial() {
        let buf = ScreenBuffer::new(80, 24);
        assert_eq!(buf.cursor_position(), (0, 0));
    }

    #[test]
    fn test_cursor_position_after_text() {
        let mut buf = ScreenBuffer::new(80, 24);
        buf.process(b"hello");
        assert_eq!(buf.cursor_position(), (0, 5));
    }

    #[test]
    fn test_cursor_position_after_newline() {
        let mut buf = ScreenBuffer::new(80, 24);
        buf.process(b"hello\r\nworld");
        assert_eq!(buf.cursor_position(), (1, 5));
    }

    #[test]
    fn test_resize() {
        let mut buf = ScreenBuffer::new(80, 24);
        buf.process(b"some content");
        let cursor_before = buf.cursor_position();
        buf.resize(120, 40);
        assert_eq!(buf.size(), (120, 40));
        // cursor position should be preserved after resize
        assert_eq!(buf.cursor_position(), cursor_before);
    }

    #[test]
    fn test_contents_diff_empty_on_no_change() {
        let mut buf = ScreenBuffer::new(80, 24);
        let diff = buf.contents_diff();
        // initial diff may contain cursor positioning; subsequent should be empty
        let diff2 = buf.contents_diff();
        assert!(diff2.is_empty(), "second diff with no changes should be empty, got {} bytes", diff2.len());
        let _ = diff; // suppress unused warning
    }

    #[test]
    fn test_contents_diff_nonempty_after_change() {
        let mut buf = ScreenBuffer::new(80, 24);
        let _ = buf.contents_diff(); // consume initial state
        buf.process(b"new text");
        let diff = buf.contents_diff();
        assert!(!diff.is_empty(), "diff should contain changes");
    }

    #[test]
    fn test_contents_formatted_includes_ansi() {
        let mut buf = ScreenBuffer::new(80, 24);
        // Send text with bold attribute
        buf.process(b"\x1b[1mBOLD\x1b[0m");
        let formatted = buf.contents_formatted();
        // Should contain ESC sequence
        assert!(formatted.windows(2).any(|w| w == b"\x1b["), "formatted output should contain ANSI codes");
    }

    #[test]
    fn test_set_scrollback() {
        let mut buf = ScreenBuffer::new(80, 24);
        buf.set_scrollback(2000);
        assert_eq!(buf.scrollback_lines(), 2000);
    }

    #[test]
    fn test_set_scrollback_same_preserves_content() {
        let mut buf = ScreenBuffer::with_scrollback(80, 24, 1000);
        buf.process(b"important content");
        assert!(buf.contents().contains("important content"));
        // Setting same scrollback depth should be a no-op
        buf.set_scrollback(1000);
        assert!(buf.contents().contains("important content"),
            "set_scrollback with same depth should not wipe content");
    }

    #[test]
    fn test_contents_diff_resets_baseline() {
        let mut buf = ScreenBuffer::new(80, 24);
        let _ = buf.contents_diff();
        buf.process(b"first");
        let diff1 = buf.contents_diff();
        assert!(!diff1.is_empty());
        // second diff without new input should be empty
        let diff2 = buf.contents_diff();
        assert!(diff2.is_empty());
        // new input should produce diff again
        buf.process(b"second");
        let diff3 = buf.contents_diff();
        assert!(!diff3.is_empty());
    }

    #[test]
    fn test_screen_access() {
        let buf = ScreenBuffer::new(80, 24);
        let screen = buf.screen();
        assert_eq!(screen.size(), (24, 80));
    }

    #[test]
    fn test_scrollback_empty() {
        let mut buf = ScreenBuffer::new(80, 24);
        let scrollback = buf.get_scrollback(100);
        assert!(scrollback.is_empty(), "no scrollback initially");
    }

    #[test]
    fn test_scrollback_after_overflow() {
        let mut buf = ScreenBuffer::with_scrollback(80, 5, 100);
        // Write 10 lines into a 5-row screen; first 5 should scroll off
        for i in 0..10 {
            buf.process(format!("line {}\r\n", i).as_bytes());
        }
        let scrollback = buf.get_scrollback(100);
        // Should have scrollback lines (the ones that scrolled off the visible area)
        assert!(!scrollback.is_empty(), "should have scrollback after overflow");
        // The earliest scrollback lines should contain "line 0", "line 1", etc.
        let joined = scrollback.join("\n");
        assert!(joined.contains("line 0"), "scrollback should contain earliest line, got: {}", joined);
    }

    #[test]
    fn test_scroll_offset_default_zero() {
        let buf = ScreenBuffer::new(80, 24);
        assert_eq!(buf.scroll_offset(), 0);
    }

    #[test]
    fn test_scroll_offset_set_and_get() {
        let mut buf = ScreenBuffer::with_scrollback(80, 5, 100);
        // Fill enough to create scrollback
        for i in 0..20 {
            buf.process(format!("line {}\r\n", i).as_bytes());
        }
        assert!(buf.max_scroll_offset() > 0, "should have scrollback");
        buf.set_scroll_offset(5);
        assert_eq!(buf.scroll_offset(), 5);
        buf.set_scroll_offset(0);
        assert_eq!(buf.scroll_offset(), 0);
    }

    #[test]
    fn test_scrollback_max_lines() {
        let mut buf = ScreenBuffer::with_scrollback(80, 5, 100);
        // Write 20 lines into a 5-row screen
        for i in 0..20 {
            buf.process(format!("line {:02}\r\n", i).as_bytes());
        }
        let all = buf.get_scrollback(100);
        let limited = buf.get_scrollback(3);
        assert!(all.len() > 3, "should have more than 3 scrollback lines, got {}", all.len());
        assert_eq!(limited.len(), 3, "should return at most 3 lines");
        // The limited lines should be the most recent scrollback lines
        // (most recent first means the last scrollback lines before visible screen)
        assert_eq!(limited[..], all[all.len()-3..]);
    }
}
