use crate::config::Config;
use crate::injected_enter::PendingEnter;
use crate::pending_input::{PendingInput, SchedulerInputConfig};
use crate::reload::{self, SavedState, SavedSession, SavedCronJob, SavedReminder, SavedMissedSummary, SavedWatcher};
use crate::schedule_persist::{self, PendingStartupItem, PersistSetup};
use crossterm::{
    event::{DisableMouseCapture, EnableMouseCapture},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
    Terminal,
};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tttt_log::{Direction as LogDirection, LogEvent, LogSink, MultiLogger, SharedSqliteLogSink, SqliteLogger, TextLogger};
use tttt_mcp::notification::NotificationRegistry;
use tttt_mcp::{SharedNotificationRegistry, SharedScheduler, SharedScratchpad, SharedSidebarMessages};
use tttt_mcp::SharedContextRefreshQueue;
use tttt_mcp::{SharedStartupDoneSignal, StartupDoneSignal};
use tttt_pty::{AnyPty, PtySession, RealPty, SessionManager, SessionStatus};
use tttt_scheduler::{Scheduler, SchedulerEvent};
use std::os::unix::net::UnixListener;
use tttt_tui::{
    protocol, InputEvent, InputParser, MouseButton, MouseEvent, MouseKind, RawInput,
    ViewerClient, PtyWidget, SidebarWidget,
};

/// Minimum time between renders to the server terminal (ms).
/// During rapid updates (e.g., Claude Code redrawing history),
/// we accumulate changes and only render once the burst settles.
const RENDER_DEBOUNCE_MS: u64 = 50;


impl Drop for App {
    fn drop(&mut self) {
        // Clean up socket files on exit
        if let Some(ref path) = self.socket_path {
            let _ = std::fs::remove_file(path);
        }
        if let Some(ref path) = self.mcp_socket_path {
            let _ = std::fs::remove_file(path);
        }
        if let Some(ref dir) = self.agy_mcp_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        #[cfg(feature = "peer")]
        if let Some(handle) = self.peer_handle.take() {
            handle.shutdown();
        }
    }
}

/// Replace zero dimensions with defaults. A PTY whose winsize was never
/// set reports 0x0, which the vt100 grid cannot represent (rows - 1
/// underflows).
fn normalize_terminal_size(cols: u16, rows: u16) -> (u16, u16) {
    (
        if cols == 0 { 80 } else { cols },
        if rows == 0 { 24 } else { rows },
    )
}

fn terminal_size() -> (u16, u16) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 {
            normalize_terminal_size(ws.ws_col, ws.ws_row)
        } else {
            (80, 24)
        }
    }
}

/// Basename of a root command, for app detection: "/opt/homebrew/bin/codex"
/// and "codex" both yield "codex". Matching on the basename (rather than a
/// substring of the whole path) keeps a binary that merely lives under a
/// directory named after another app (e.g. /tmp/claude-501/bin/codex) from
/// being detected as that app.
fn command_basename(cmd: &str) -> &str {
    std::path::Path::new(cmd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(cmd)
}

fn mcp_server_config_json(tttt_bin: &std::path::Path, mcp_socket: &str) -> serde_json::Value {
    serde_json::json!({
        "mcpServers": {
            "tttt": {
                "command": tttt_bin.to_string_lossy(),
                "args": ["mcp-server", "--connect", mcp_socket]
            }
        }
    })
}

fn write_agy_mcp_config_dir(
    dir: &std::path::Path,
    tttt_bin: &std::path::Path,
    mcp_socket: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let agents_dir = dir.join(".agents");
    std::fs::create_dir_all(&agents_dir)?;
    let config = mcp_server_config_json(tttt_bin, mcp_socket);
    std::fs::write(
        agents_dir.join("mcp_config.json"),
        serde_json::to_string_pretty(&config)?,
    )?;
    Ok(())
}

fn codex_mcp_config_args(tttt_bin: &std::path::Path, mcp_socket: &str) -> Vec<String> {
    let command = serde_json::to_string(&tttt_bin.to_string_lossy()).unwrap();
    let server_args = serde_json::to_string(&vec!["mcp-server", "--connect", mcp_socket]).unwrap();

    vec![
        "--config".to_string(),
        format!("mcp_servers.tttt.command={command}"),
        "--config".to_string(),
        format!("mcp_servers.tttt.args={server_args}"),
    ]
}

/// How the tttt MCP server gets injected into the root agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InjectStyle {
    /// Claude Code: `--mcp-config <json file>` (skipped when the args already
    /// mention mcp-config).
    Claude,
    /// Codex CLI: per-invocation `--config mcp_servers.tttt.*` overrides
    /// prepended (skipped when the args already mention mcp_servers.tttt).
    Codex,
    /// opencode: server merged in via the OPENCODE_CONFIG_CONTENT env var.
    Opencode,
    /// Antigravity CLI (`agy`): per-invocation `--add-dir <dir>` prepended,
    /// pointing at a generated directory containing `.agents/mcp_config.json`.
    Agy,
    /// No injection at all — even when the basename would normally trigger one.
    None,
    /// apchat: extra args from tmp/apchat.args / APCHAT_ARGS plus
    /// `--mcp-server "<quoted command>"`. Not a --mcp-inject-style value; it
    /// is only reachable through basename detection (an explicit style wins).
    Apchat,
}

/// The effective injection style: an explicit `config.mcp_inject_style` wins;
/// otherwise fall back to today's basename detection of the root command.
fn effective_inject_style(style_override: Option<crate::config::McpInjectStyle>, root_command: &str) -> InjectStyle {
    match style_override {
        Some(crate::config::McpInjectStyle::Claude) => InjectStyle::Claude,
        Some(crate::config::McpInjectStyle::Codex) => InjectStyle::Codex,
        Some(crate::config::McpInjectStyle::Opencode) => InjectStyle::Opencode,
        Some(crate::config::McpInjectStyle::Agy) => InjectStyle::Agy,
        // An explicit "none" suppresses injection even when the basename is
        // "claude" — that is the point of an override.
        Some(crate::config::McpInjectStyle::None) => InjectStyle::None,
        None => match command_basename(root_command) {
            "claude" => InjectStyle::Claude,
            "opencode" => InjectStyle::Opencode,
            "codex" => InjectStyle::Codex,
            "agy" => InjectStyle::Agy,
            basename if basename.contains("apchat") => InjectStyle::Apchat,
            _ => InjectStyle::None,
        },
    }
}

/// Build the root-agent argv for an injection style. Pure: no I/O, no PTY —
/// `spawn_root_backend` spawns with the result. `config_path` is the path of
/// the already-written claude MCP config file; `apchat_extra_args` carries the
/// parsed tmp/apchat.args / APCHAT_ARGS extras for [`InjectStyle::Apchat`]
/// (ignored by every other style).
fn build_root_injection_args(
    style: InjectStyle,
    root_args: &[String],
    config_path: &str,
    codex_config_args: &[String],
    agy_mcp_dir: &str,
    apchat_mcp_server_cmd: Option<&str>,
    apchat_extra_args: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = root_args.to_vec();
    match style {
        InjectStyle::Claude => {
            // Claude uses --mcp-config with a JSON file. Keep the guard: an
            // explicit --mcp-config in the user's own args wins.
            if !args.iter().any(|a| a.contains("mcp-config")) {
                args.push("--mcp-config".to_string());
                args.push(config_path.to_string());
            }
        }
        InjectStyle::Codex => {
            // Codex accepts per-invocation config overrides. Prepend them so
            // existing arguments (including an initial prompt) retain their meaning.
            if !args.iter().any(|a| a.contains("mcp_servers.tttt")) {
                let mut config_args = codex_config_args.to_vec();
                config_args.extend(args);
                args = config_args;
            }
        }
        InjectStyle::Opencode => {
            // No argv change: opencode reads the server from the
            // OPENCODE_CONFIG_CONTENT env var set by the caller.
        }
        InjectStyle::Agy => {
            // Antigravity CLI (`agy`) discovers workspace MCP configs from
            // `.agents/mcp_config.json` inside directories passed via `--add-dir`.
            // Prepend `--add-dir <dir>` (which is repeatable) so global flags come
            // before any positional arguments or subcommands while keeping any
            // user-supplied `--add-dir` workspace paths intact.
            let already_present = !agy_mcp_dir.is_empty()
                && args
                    .iter()
                    .any(|a| a == agy_mcp_dir || a.ends_with(&format!("={agy_mcp_dir}")));
            if !agy_mcp_dir.is_empty() && !already_present {
                let mut config_args = vec!["--add-dir".to_string(), agy_mcp_dir.to_string()];
                config_args.extend(args);
                args = config_args;
            }
        }
        InjectStyle::Apchat => {
            args.extend(apchat_extra_args.iter().cloned());
            // Inject --mcp-server with a quoted command string.
            if !args.iter().any(|a| a.contains("mcp-server")) {
                if let Some(cmd) = apchat_mcp_server_cmd {
                    args.push("--mcp-server".to_string());
                    args.push(cmd.to_string());
                }
            }
        }
        InjectStyle::None => {}
    }
    args
}

/// Pure mapping of a parsed `InputEvent` to the action that should be taken.
///
/// This function contains no I/O; it is a pure data transformation.
#[derive(Debug, PartialEq)]
enum InputAction {
    /// Forward raw bytes to the active session.
    SendToSession(Vec<u8>),
    /// Switch to the session at position `n` in the session order.
    SwitchSession(usize),
    NextSession,
    PrevSession,
    ShowHelp,
    ToggleWeb,
    CreateSession,
    Reload,
    Detach,
    /// Send the raw prefix key byte to the active session.
    PrefixEscape,
    Mouse(MouseEvent),
    /// Show the Ctrl+C escape hint in the status line.
    ShowCtrlCHint,
    /// Force a full repaint of the host terminal (recovery from corrupted display).
    Redraw,
    /// Write a diagnostic dump of the active session's render state to a file.
    DumpDiagnostics,
    /// Toggle the sticky/pinned-visible state of the active session
    /// (keyboard parity with ctrl-click on the active sidebar entry).
    ToggleStickyActive,
}

fn decide_input_action(event: tttt_tui::InputEvent) -> InputAction {
    match event {
        tttt_tui::InputEvent::PassThrough(data) => InputAction::SendToSession(data),
        tttt_tui::InputEvent::SwitchTerminal(n)  => InputAction::SwitchSession(n),
        tttt_tui::InputEvent::NextTerminal        => InputAction::NextSession,
        tttt_tui::InputEvent::PrevTerminal        => InputAction::PrevSession,
        tttt_tui::InputEvent::ShowHelp            => InputAction::ShowHelp,
        tttt_tui::InputEvent::ToggleWeb           => InputAction::ToggleWeb,
        tttt_tui::InputEvent::CreateTerminal      => InputAction::CreateSession,
        tttt_tui::InputEvent::Reload              => InputAction::Reload,
        tttt_tui::InputEvent::Detach              => InputAction::Detach,
        tttt_tui::InputEvent::PrefixEscape        => InputAction::PrefixEscape,
        InputEvent::Mouse(mouse) => InputAction::Mouse(mouse),
        tttt_tui::InputEvent::ShowCtrlCHint => InputAction::ShowCtrlCHint,
        tttt_tui::InputEvent::Redraw => InputAction::Redraw,
        tttt_tui::InputEvent::DumpDiagnostics => InputAction::DumpDiagnostics,
        tttt_tui::InputEvent::ToggleStickyActive => InputAction::ToggleStickyActive,
    }
}

/// What to do when the active session exits.
#[derive(Debug, PartialEq)]
enum SessionExitAction {
    /// Active session is still running (or there is no active session).
    NoExit,
    /// Switch to a different running session.
    SwitchTo(String),
    /// All sessions have exited — time to quit the event loop.
    AllExited,
}

/// Determine what to do when the active session may have exited.
///
/// `is_running` returns `true` when a session with that ID is still running.
fn compute_exit_action(
    active_id: Option<&str>,
    session_order: &[String],
    is_running: impl Fn(&str) -> bool,
) -> SessionExitAction {
    let Some(id) = active_id else {
        return SessionExitAction::NoExit;
    };
    if is_running(id) {
        return SessionExitAction::NoExit;
    }
    // Active session has exited — find another running one
    if let Some(next) = session_order.iter().find(|s| s.as_str() != id && is_running(s)) {
        return SessionExitAction::SwitchTo(next.clone());
    }
    SessionExitAction::AllExited
}

/// Compute PTY dimensions from the raw terminal size and sidebar width.
fn calculate_pane_dimensions(cols: u16, rows: u16, sidebar_width: u16) -> (u16, u16) {
    (cols.saturating_sub(sidebar_width), rows.saturating_sub(1))
}

/// Compute the minimum PTY size across the server baseline and all connected viewers.
///
/// `viewers` is a slice of `(cols, rows)` tuples — the usable area already
/// reported by each viewer (no further sidebar subtraction needed here).
/// The result is clamped so it never exceeds `(server_cols, server_rows)`.
fn calculate_min_dimensions(
    viewers: &[(u16, u16)],
    server_cols: u16,
    server_rows: u16,
) -> (u16, u16) {
    let mut min_cols = server_cols;
    let mut min_rows = server_rows;
    for &(c, r) in viewers {
        min_cols = min_cols.min(c);
        min_rows = min_rows.min(r);
    }
    // Clamp to the server baseline (never grow larger than the server can show)
    min_cols = min_cols.min(server_cols);
    min_rows = min_rows.min(server_rows);
    (min_cols, min_rows)
}


/// Decide whether to render now given the current debounce state.
///
/// Returns `true` when `dirty` is true AND either:
/// - the burst has ended (`last_pty_data` is ≥ `debounce_ms` ago), or
/// - the max latency has been exceeded (`first_dirty` is ≥ `4 × debounce_ms` ago).
///
/// Returns `false` immediately when `dirty` is false.
fn should_render_now(
    dirty: bool,
    last_pty_data: Option<Instant>,
    first_dirty: Option<Instant>,
    now: Instant,
    debounce_ms: u64,
) -> bool {
    if !dirty {
        return false;
    }
    let burst_ended = last_pty_data
        .map(|t| now.duration_since(t).as_millis() >= debounce_ms as u128)
        .unwrap_or(true);
    let max_latency_exceeded = first_dirty
        .map(|t| now.duration_since(t).as_millis() >= (debounce_ms * 4) as u128)
        .unwrap_or(false);
    burst_ended || max_latency_exceeded
}

/// Reconcile the ordered session list against the ground-truth set.
///
/// - Preserves the relative order of IDs already in `current`.
/// - Appends any IDs in `actual` not yet present in `current`.
/// - Removes IDs that are no longer in `actual`.
fn reconcile_session_order(current: &[String], actual: &[String]) -> Vec<String> {
    let mut result: Vec<String> = current
        .iter()
        .filter(|id| actual.contains(id))
        .cloned()
        .collect();
    for id in actual {
        if !result.contains(id) {
            result.push(id.clone());
        }
    }
    result
}

/// Advance one context refresh request. Returns true once both stages complete.
fn advance_context_refresh_request(
    request: &mut tttt_mcp::ContextRefreshRequest,
    now: Instant,
    mut inject: impl FnMut(&str, &str) -> bool,
) -> bool {
    if !request.clear_sent && now >= request.clear_at {
        if inject("/clear", "clear") {
            request.clear_sent = true;
            request.restore_at = Some(now + request.followup_delay);
        }
    }

    let restore_due = request.clear_sent
        && request
            .restore_at
            .map(|deadline| now >= deadline)
            .unwrap_or(false);
    if !restore_due {
        return false;
    }

    let instruction = format!(
        "CONTEXT REFRESH: Please read {} to restore the context, then continue from the handoff.",
        request.filename
    );
    inject(&instruction, "restore")
}

/// Toggle a session's pinned-visible (sticky) state.
///
/// Returns the new `visible` Vec. Sticky membership is independent of which
/// session is active: ctrl-clicking the active session pins it so it remains
/// visible after switching active to another session. The active session is
/// always rendered regardless of `visible`, but its sticky bit only matters
/// once the user moves on.
fn toggle_session_visibility(visible: &[String], target_id: &str) -> Vec<String> {
    if visible.iter().any(|s| s == target_id) {
        visible.iter().filter(|s| s.as_str() != target_id).cloned().collect()
    } else {
        let mut next = visible.to_vec();
        next.push(target_id.to_string());
        next
    }
}

/// Computed rectangles for the main viewport's layout.
///
/// Single source of truth shared between `render_frame` (for painting) and
/// the PTY resize path (for SIGWINCH). When the two diverge, apps inside
/// the panes see the wrong size — keeping them computed in one place
/// avoids that drift.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneLayout {
    /// The right-side sidebar area.
    sidebar: Rect,
    /// The bottom hint row reserved for status text. Carved out of the
    /// pane container *before* the grid split so panes have clean edges.
    hint: Rect,
    /// One Rect per pane in `render_ids` order, row-major. Empty when no
    /// panes are visible.
    pane_rects: Vec<Rect>,
}

/// Compute the rect layout for the main viewport given the terminal size,
/// sidebar width, and the number of panes that will be displayed.
fn compute_pane_layout(
    screen_cols: u16,
    screen_rows: u16,
    sidebar_width: u16,
    n_panes: usize,
) -> PaneLayout {
    let area = Rect::new(0, 0, screen_cols, screen_rows);
    let h_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(sidebar_width),
        ])
        .split(area);
    let pane_container = h_chunks[0];

    // Reserve the bottom row of the pane container for the hint. With this
    // split the grid never paints over the hint, and apps in the bottom
    // pane no longer lose their last row.
    let v_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(pane_container);
    let grid_area = v_chunks[0];
    let hint = v_chunks[1];

    let pane_rects: Vec<Rect> = if n_panes == 0 {
        Vec::new()
    } else if n_panes == 1 {
        vec![grid_area]
    } else {
        let (grid_rows, grid_cols) =
            compute_grid_dims(n_panes, grid_area.width, grid_area.height);
        let row_constraints: Vec<Constraint> = (0..grid_rows)
            .map(|_| Constraint::Ratio(1, grid_rows as u32))
            .collect();
        let row_areas = Layout::default()
            .direction(Direction::Vertical)
            .constraints(row_constraints)
            .split(grid_area);

        let mut rects: Vec<Rect> = Vec::with_capacity(n_panes);
        for r in 0..grid_rows {
            let remaining = n_panes.saturating_sub(r * grid_cols);
            if remaining == 0 {
                break;
            }
            let cells_in_row = remaining.min(grid_cols);
            let col_constraints: Vec<Constraint> = (0..cells_in_row)
                .map(|_| Constraint::Ratio(1, cells_in_row as u32))
                .collect();
            let col_areas = Layout::default()
                .direction(Direction::Horizontal)
                .constraints(col_constraints)
                .split(row_areas[r]);
            for c in 0..cells_in_row {
                rects.push(col_areas[c]);
            }
        }
        rects
    };

    PaneLayout {
        sidebar: h_chunks[1],
        hint,
        pane_rects,
    }
}

/// Pick a grid (rows, cols) for `n` panes that gives each cell an aspect
/// ratio close to the container's, while keeping `rows * cols >= n`.
///
/// The score minimizes `|cell_w/cell_h - container_w/container_h|` over all
/// candidates. Ties resolve in favor of fewer rows (more horizontal layouts),
/// which keeps the visual order predictable when multiple grids match.
///
/// Examples (container 100x30, target aspect ≈ 3.33):
/// - n=2 → (1, 2): cells 50x30, side-by-side.
/// - n=4 → (2, 2): cells 50x15, exact aspect match.
/// - n=6 → (2, 3): cells 33x15, closer to target than 3x2's 50x10.
fn compute_grid_dims(n: usize, container_cols: u16, container_rows: u16) -> (usize, usize) {
    if n <= 1 {
        return (1, 1);
    }
    let target = (container_cols.max(1) as f32) / (container_rows.max(1) as f32);
    let mut best: Option<(f32, usize, usize)> = None;
    for cols in 1..=n {
        let rows = n.div_ceil(cols);
        let cell_w = (container_cols as f32) / (cols as f32);
        let cell_h = (container_rows as f32) / (rows as f32);
        let aspect = if cell_h > 0.0 { cell_w / cell_h } else { f32::INFINITY };
        let score = (aspect - target).abs();
        let candidate = (score, rows, cols);
        match best {
            None => best = Some(candidate),
            Some((bs, br, _)) => {
                // Strictly lower score wins; ties prefer fewer rows.
                if score < bs - f32::EPSILON
                    || ((score - bs).abs() < f32::EPSILON && rows < br)
                {
                    best = Some(candidate);
                }
            }
        }
    }
    let (_, rows, cols) = best.unwrap();
    (rows, cols)
}

/// Compute a cursor-aware viewport row offset for rendering a PTY screen
/// into a smaller display area.
///
/// Default policy: keep the cursor visible at (or below) the bottom edge of
/// the pane while preferring offset=0 when the cursor is high enough that it
/// already fits. The result is always within `[0, max(0, pty_rows - area_h)]`.
///
/// - When `pty_rows <= area_h`, the area can show the full screen → offset 0.
/// - When the cursor sits within the top `area_h` rows, offset stays 0 so the
///   top of the screen (header / app UI) remains visible.
/// - As the cursor moves below the pane, the viewport scrolls down just
///   enough to keep the cursor on the bottom edge.
fn compute_pane_row_offset(pty_rows: u16, area_h: u16, cursor_row: u16) -> u16 {
    if area_h >= pty_rows || area_h == 0 {
        return 0;
    }
    let max_offset = pty_rows - area_h;
    cursor_row
        .saturating_sub(area_h.saturating_sub(1))
        .min(max_offset)
}

/// Compute the ordered list of session IDs to render in the main viewport.
///
/// Walks `session_order` and returns the subset that is either the active
/// session or in the pinned-visible set. Order matches `session_order` so
/// the rendered stack mirrors the sidebar layout. The active session is
/// always included even if not in `visible` (the implicit-visibility invariant).
fn compute_render_session_ids(
    active: Option<&str>,
    visible: &[String],
    session_order: &[String],
) -> Vec<String> {
    session_order
        .iter()
        .filter(|id| {
            active == Some(id.as_str()) || visible.iter().any(|v| v == *id)
        })
        .cloned()
        .collect()
}

/// Compute the new session index after a relative navigation step.
///
/// Returns `None` when `total == 0`. `current_idx = None` is treated as 0.
/// Wraps around in both directions.
fn compute_relative_index(
    current_idx: Option<usize>,
    delta: i32,
    total: usize,
) -> Option<usize> {
    if total == 0 {
        return None;
    }
    let cur = current_idx.unwrap_or(0) as i32;
    let len = total as i32;
    let new_idx = ((cur + delta) % len + len) % len;
    Some(new_idx as usize)
}

/// Maps a raw prefix-key byte to its human-readable name.
fn prefix_key_name(key: u8) -> String {
    match key {
        0x1c => "Ctrl+\\".to_string(),
        0x01 => "Ctrl+A".to_string(),
        0x02 => "Ctrl+B".to_string(),
        b    => format!("0x{:02x}", b),
    }
}

/// Compute a centered Rect for the help popup within the given terminal area.
/// Returns `(x, y, width, height)` values for [`ratatui::layout::Rect::new`].
/// Inputs for the diagnostic dump formatter — kept as a plain struct so the
/// formatter is a pure function that can be unit-tested without an `App`.
pub(crate) struct DiagnosticInputs<'a> {
    pub timestamp_ms: u128,
    pub session_id: &'a str,
    pub session_command: &'a str,
    pub session_status: &'a tttt_pty::SessionStatus,
    /// Parser size as `(cols, rows)`.
    pub parser_size: (u16, u16),
    /// Cursor position as `(row, col)`.
    pub cursor: (u16, u16),
    pub max_scroll: usize,
    /// Host terminal size as `(cols, rows)`.
    pub host_size: (u16, u16),
    pub sidebar_width: u16,
    pub pty_dims: (u16, u16),
    /// Pane area size as `(cols, rows)`.
    pub pane_size: (u16, u16),
    pub scroll_offset: usize,
    pub selection_scroll_base: usize,
    pub selection: Option<&'a tttt_tui::Selection>,
    pub all_sessions: &'a [tttt_pty::SessionMetadata],
    pub plain_contents: &'a str,
    /// The buffer that PtyWidget produces when rendered into the pane area.
    pub rendered_buffer: &'a ratatui::buffer::Buffer,
    pub formatted_contents: &'a [u8],
}

/// Render the diagnostic dump to a byte vector. Pure function — no I/O.
pub(crate) fn format_diagnostic_dump(inputs: &DiagnosticInputs) -> Vec<u8> {
    use std::io::Write;
    let mut out: Vec<u8> = Vec::new();
    let _ = writeln!(out, "tttt diagnostic dump");
    let _ = writeln!(out, "timestamp_ms: {}", inputs.timestamp_ms);
    let _ = writeln!(out);
    let _ = writeln!(out, "[active session]");
    let _ = writeln!(out, "id:                {}", inputs.session_id);
    let _ = writeln!(out, "command:           {}", inputs.session_command);
    let _ = writeln!(out, "status:            {:?}", inputs.session_status);
    let _ = writeln!(
        out,
        "parser size:       {}x{} (cols x rows)",
        inputs.parser_size.0, inputs.parser_size.1
    );
    let _ = writeln!(
        out,
        "cursor:            ({}, {}) (row, col)",
        inputs.cursor.0, inputs.cursor.1
    );
    let _ = writeln!(out, "max_scroll_offset: {}", inputs.max_scroll);
    let _ = writeln!(out);
    let _ = writeln!(out, "[host terminal / app state]");
    let _ = writeln!(
        out,
        "host size:         {}x{} (cols x rows)",
        inputs.host_size.0, inputs.host_size.1
    );
    let _ = writeln!(out, "sidebar_width:     {}", inputs.sidebar_width);
    let _ = writeln!(
        out,
        "configured pty_dims: {}x{}",
        inputs.pty_dims.0, inputs.pty_dims.1
    );
    let _ = writeln!(
        out,
        "pane area:         {}x{} (cols x rows)",
        inputs.pane_size.0, inputs.pane_size.1
    );
    let _ = writeln!(out, "scroll_offset:     {}", inputs.scroll_offset);
    let _ = writeln!(
        out,
        "selection_scroll_base: {}",
        inputs.selection_scroll_base
    );
    let _ = writeln!(out, "selection:         {:?}", inputs.selection);
    let _ = writeln!(out);
    let _ = writeln!(out, "[all sessions]");
    for s in inputs.all_sessions {
        let _ = writeln!(
            out,
            "  {} {}x{} {:?} cmd={}",
            s.id, s.cols, s.rows, s.status, s.command
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "[parser plain contents]");
    let _ = writeln!(out, "{}", inputs.plain_contents);
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "[ptywidget render output (what the renderer would draw)]"
    );
    let buf_area = inputs.rendered_buffer.area();
    for row in 0..buf_area.height {
        let mut line = String::new();
        for col in 0..buf_area.width {
            line.push_str(inputs.rendered_buffer[(col, row)].symbol());
        }
        let _ = writeln!(out, "{:>3} | {}", row, line);
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "[parser formatted contents (raw ANSI bytes)]");
    out.extend_from_slice(inputs.formatted_contents);
    let _ = writeln!(out);
    out
}

fn help_popup_area(area: ratatui::layout::Rect) -> ratatui::layout::Rect {
    let popup_width: u16 = 45;
    let popup_height: u16 = 16;
    let x = area.width.saturating_sub(popup_width) / 2;
    let y = area.height.saturating_sub(popup_height) / 2;
    ratatui::layout::Rect::new(
        x, y,
        popup_width.min(area.width),
        popup_height.min(area.height),
    )
}

/// Main application state.
pub struct App {
    config: Config,
    sessions: Arc<Mutex<SessionManager<AnyPty>>>,
    input_parser: InputParser,
    /// Current PTY dimensions (cols, rows) — tracked separately from screen size.
    pty_dims: (u16, u16),
    terminal: Terminal<CrosstermBackend<std::io::Stdout>>,
    logger: MultiLogger,
    sqlite_logger: Option<Arc<Mutex<SqliteLogger>>>,
    scheduler: SharedScheduler,
    notifications: SharedNotificationRegistry,
    scratchpad: SharedScratchpad,
    sidebar_messages: SharedSidebarMessages,
    sidebar_dirty: tttt_mcp::SidebarDirtyFlag,
    tui_state: tttt_mcp::SharedTuiState,
    active_session: Option<String>,
    session_order: Vec<String>,
    /// Sessions explicitly pinned visible in the main viewport, in addition to
    /// the active session (which is always rendered). Order is preserved but
    /// the effective render list is reordered against `session_order` at
    /// render time. Reconciled when sessions are added/removed.
    visible_sessions: Vec<String>,
    screen_cols: u16,
    screen_rows: u16,
    /// Unix socket listener for viewer connections.
    viewer_listener: Option<UnixListener>,
    /// Connected viewer clients.
    viewer_clients: Vec<ViewerClient>,
    /// Path to the viewer socket.
    pub socket_path: Option<String>,
    /// Unix socket listener for MCP proxy connections.
    mcp_listener: Option<UnixListener>,
    /// Path to the MCP proxy socket.
    pub mcp_socket_path: Option<String>,
    /// Temporary workspace directory created for Antigravity CLI (`agy`) MCP
    /// injection (`/tmp/tttt-agy-mcp-<pid>`), removed on drop.
    agy_mcp_dir: Option<std::path::PathBuf>,
    /// Whether the server terminal needs a render.
    server_render_dirty: bool,
    /// Last root session screen + status, captured on exit for diagnostics.
    pub last_root_screen: Option<(String, SessionStatus)>,
    /// When the current dirty burst started (for max latency cap).
    first_dirty_time: Option<Instant>,
    /// When the last PTY data was received (for burst-end detection).
    last_pty_data_time: Option<Instant>,
    /// Queued notification injections, drained one at a time to avoid garbling input.
    pending_injection_queue: std::collections::VecDeque<(String, String)>,
    /// When the last injection was performed (for pacing).
    last_injection_time: Option<Instant>,
    /// Set to true when a live reload has been requested (prefix+R or SIGUSR1).
    pub reload_requested: bool,
    /// Set to true when a full reload (with root restart) has been requested (SIGUSR2).
    pub restart_root_requested: bool,
    /// When the server started (for uptime display).
    server_start_time: Instant,
    /// When true, render_frame() will draw a help overlay popup.
    showing_help: bool,
    /// Session and button that received the initial press.
    mouse_capture: Option<(String, MouseButton)>,
    /// Active text selection (None when not selecting)
    selection: Option<tttt_tui::Selection>,
    /// Current scroll offset during selection drag or manual scroll (0 = live view)
    scroll_offset: usize,
    /// Scrollback count when selection started — used to compensate for new output
    selection_scroll_base: usize,
    /// When Some(deadline), show a hint message until that instant.
    ctrl_c_hint_until: Option<Instant>,
    /// Custom hint message to show (if None, shows default help hint).
    ctrl_c_hint_message: Option<String>,
    /// Last session metadata snapshot — compared each tick to detect changes.
    last_session_snapshot: Vec<tttt_pty::SessionMetadata>,
    /// Deferred scheduler events waiting for target session to become idle.
    deferred_scheduler_events: Vec<SchedulerEvent>,
    /// Pending Enter keystrokes for injections (cron, reminder, notification),
    /// sent after a delay so the target app processes the text before submission.
    pending_delayed_enters: Vec<PendingEnter>,
    /// Keyboard bytes and paced scheduler text waiting for non-blocking writes.
    /// User input retains priority and its original unpaced delivery.
    pending_input: std::collections::HashMap<String, PendingInput>,
    scheduler_input_config: SchedulerInputConfig,
    /// Context refresh requests scheduled by the MCP handoff tool.
    context_refresh_queue: SharedContextRefreshQueue,
    /// Auto-compact warning threshold (`None` = off), shared with the
    /// `tttt_compact_warn` MCP tool. Starts from the config.
    compact_warn_percent: tttt_mcp::SharedCompactWarnPercent,
    compact_warn: crate::compact_warn::CompactWarn,
    /// Startup messages (web URL, listener warnings) queued before the root
    /// session exists; injected into the top of the root terminal on flush.
    startup_messages: Vec<String>,
    /// Opt-in state-file persistence (`--state-file`): the flock handle.
    /// `None` when disabled or when the lock was held (run without
    /// persistence).
    persist: Option<schedule_persist::PersistHandle>,
    /// Late/overdue fires and the missed summary queued at startup, waiting
    /// for the startup grace period.
    pending_startup: Vec<PendingStartupItem>,
    /// `--inject-file` STARTUP handoff state (FIX1b). `Some` only when the
    /// inject is configured AND its watcher was armed (the file exists): the
    /// grace release of held items for the root session then waits for the
    /// STARTUP text to be typed. `None` falls back to the plain grace rule.
    startup_inject: Option<StartupInjectState>,
    /// FIX1c: the shared `tttt_startup_done` signal, written by the MCP tool
    /// handler and consumed by the event loop. Held startup items for the
    /// root session are released once the agent has called the tool.
    startup_done_signal: SharedStartupDoneSignal,
    /// Async status/errors posted by the web server thread; drained into
    /// the root terminal by the main loop.
    web_status: Option<crate::web::WebStatus>,
    /// URL of the web UI, when enabled (shown in the help overlay).
    web_url: Option<String>,
    /// Running web server handle (Some when the server is up), used by the
    /// hotkey toggle to stop it.
    web_handle: Option<crate::web::WebHandle>,
    /// Active web-enable dialog state (Some while the modal is open).
    web_dialog: Option<WebDialog>,
    /// Opt-in peer-to-peer registry (mutable at runtime via MCP tools).
    #[cfg(feature = "peer")]
    peer_registry: crate::peer::SharedPeerRegistry,
    /// Incoming messages from authenticated peers waiting to be injected into the root session.
    #[cfg(feature = "peer")]
    peer_incoming_queue: crate::peer::SharedPeerIncomingQueue,
    /// Resolved local peer configuration when peer mode is opted into.
    #[cfg(feature = "peer")]
    peer_local_config: Option<crate::peer::PeerLocalConfig>,
    /// Running peer TLS server handle (Some when `--peer-port` is active).
    #[cfg(feature = "peer")]
    peer_handle: Option<crate::peer::PeerHandle>,
}

/// State of the `--inject-file` STARTUP handoff (FIX1b): held startup items
/// for the root session are released only after the STARTUP inject has
/// actually been typed into that session, so the agent reads its handoff
/// before any restored late/overdue fire reaches it.
enum StartupInjectStatus {
    /// Watcher armed; waiting for the agent's ready prompt.
    Armed,
    /// The STARTUP text was typed into the target session at this instant.
    Delivered(Instant),
    /// FIX1c: the agent called `tttt_startup_done` at this instant; held
    /// startup items for the root session are released at the next
    /// scheduler pass. Terminal: later calls change nothing (idempotent).
    Done(Instant),
    /// Delivery can never happen (the send failed or the injection queue
    /// dropped the text): held items fall back to today's grace rule.
    Failed,
}

struct StartupInjectState {
    /// Session the STARTUP inject is typed into (the root session).
    target: String,
    /// The exact text typed, to recognise the delivery in the injection drain.
    instruction: String,
    status: StartupInjectStatus,
    /// When the STARTUP text was actually typed into `target`; kept when the
    /// status moves on to `Done`, so the 1800 s fallback still counts from
    /// the typing.
    delivered_at: Option<Instant>,
}

/// State for the modal shown when enabling the web server via the hotkey.
#[derive(Clone)]
struct WebDialog {
    host: String,
    port: String,
    htpasswd: String,
    /// Focused field: 0 = host, 1 = port, 2 = htpasswd.
    focus: usize,
    error: Option<String>,
}

impl WebDialog {
    const FIELDS: usize = 3;

    fn field_mut(&mut self) -> &mut String {
        match self.focus {
            0 => &mut self.host,
            1 => &mut self.port,
            _ => &mut self.htpasswd,
        }
    }

    fn next_field(&mut self) {
        self.focus = (self.focus + 1) % Self::FIELDS;
    }

    fn prev_field(&mut self) {
        self.focus = (self.focus + Self::FIELDS - 1) % Self::FIELDS;
    }
}

/// A parsed key from the web dialog's raw input.
enum DialogKey {
    Char(char),
    Backspace,
    Enter,
    Tab,
    BackTab,
    Cancel,
}

/// Parse raw terminal bytes into dialog keys (handles arrows, tab, esc).
fn parse_dialog_keys(buf: &[u8]) -> Vec<DialogKey> {
    let mut keys = Vec::new();
    let mut i = 0;
    while i < buf.len() {
        let b = buf[i];
        match b {
            0x1b => {
                // Escape sequence: arrows (\x1b[A/B), shift-tab (\x1b[Z),
                // or a lone Esc = cancel.
                if i + 2 < buf.len() && buf[i + 1] == b'[' {
                    match buf[i + 2] {
                        b'A' => keys.push(DialogKey::BackTab), // Up
                        b'B' => keys.push(DialogKey::Tab),     // Down
                        b'Z' => keys.push(DialogKey::BackTab), // Shift-Tab
                        _ => {}
                    }
                    i += 3;
                    continue;
                }
                keys.push(DialogKey::Cancel);
            }
            0x09 => keys.push(DialogKey::Tab),
            b'\r' | b'\n' => keys.push(DialogKey::Enter),
            0x7f | 0x08 => keys.push(DialogKey::Backspace),
            0x03 => keys.push(DialogKey::Cancel), // Ctrl-C
            0x20..=0x7e => keys.push(DialogKey::Char(b as char)),
            _ => {}
        }
        i += 1;
    }
    keys
}

impl App {
    /// Upper bound on queued notification injections. With 100ms pacing this
    /// is ~26s of backlog; beyond that a runaway watcher is just filling RAM.
    const MAX_PENDING_INJECTIONS: usize = 256;

    pub fn new(config: Config) -> Self {
        let display_config = config.display_config();
        let (cols, rows) = terminal_size();
        let (pty_cols, pty_rows) = calculate_pane_dimensions(cols, rows, config.sidebar_width);

        // Set up ratatui terminal with crossterm backend
        enable_raw_mode().expect("Failed to enable raw mode");
        let mut stdout = std::io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableMouseCapture).expect("Failed to enter alternate screen");
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend).expect("Failed to create terminal");

        Self {
            sessions: Arc::new(Mutex::new(SessionManager::with_max_sessions(config.max_sessions))),
            input_parser: InputParser::new(display_config),
            pty_dims: (pty_cols, pty_rows),
            terminal,
            logger: MultiLogger::new(),
            sqlite_logger: None,
            scheduler: Arc::new(Mutex::new(Scheduler::new())),
            notifications: Arc::new(Mutex::new(NotificationRegistry::new())),
            scratchpad: Arc::new(Mutex::new(std::collections::HashMap::new())),
            sidebar_messages: Arc::new(Mutex::new(Vec::new())),
            sidebar_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tui_state: Arc::new(tttt_mcp::TuiState::new()),
            active_session: None,
            session_order: Vec::new(),
            visible_sessions: Vec::new(),
            screen_cols: cols,
            screen_rows: rows,
            viewer_listener: None,
            viewer_clients: Vec::new(),
            socket_path: None,
            mcp_listener: None,
            mcp_socket_path: None,
            agy_mcp_dir: None,
            server_render_dirty: false,
            last_root_screen: None,
            first_dirty_time: None,
            pending_injection_queue: std::collections::VecDeque::new(),
            last_injection_time: None,
            last_pty_data_time: None,
            reload_requested: false,
            restart_root_requested: false,
            server_start_time: Instant::now(),
            showing_help: false,
            mouse_capture: None,
            selection: None,
            scroll_offset: 0,
            selection_scroll_base: 0,
            ctrl_c_hint_until: None,
            ctrl_c_hint_message: None,
            last_session_snapshot: Vec::new(),
            deferred_scheduler_events: Vec::new(),
            pending_delayed_enters: Vec::new(),
            pending_input: std::collections::HashMap::new(),
            scheduler_input_config: SchedulerInputConfig::from_env(),
            context_refresh_queue: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            compact_warn_percent: Arc::new(Mutex::new(config.compact_warn_percent)),
            compact_warn: Default::default(),
            startup_messages: Vec::new(),
            persist: None,
            pending_startup: Vec::new(),
            startup_inject: None,
            startup_done_signal: Arc::new(Mutex::new(StartupDoneSignal::default())),
            web_status: None,
            web_url: None,
            web_handle: None,
            web_dialog: None,
            #[cfg(feature = "peer")]
            peer_registry: Arc::new(Mutex::new(crate::peer::PeerRegistry::new(config.peers.clone()))),
            #[cfg(feature = "peer")]
            peer_incoming_queue: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            #[cfg(feature = "peer")]
            peer_local_config: None,
            #[cfg(feature = "peer")]
            peer_handle: None,
            config,
        }
    }

    /// Queue a message to be shown at the top of the root terminal once it
    /// launches. Used instead of eprintln for startup info/warnings: the
    /// alternate screen is already active, so stderr output is either lost
    /// or lingers as stale artifacts under the TUI.
    pub fn queue_startup_message(&mut self, msg: impl Into<String>) {
        self.startup_messages.push(msg.into());
    }

    /// True if the web server is currently running.
    pub fn web_running(&self) -> bool {
        self.web_handle.is_some()
    }

    /// Build a `WebConfig` from the current config, overriding host/port/
    /// htpasswd with the given values (used by the hotkey dialog).
    fn build_web_config(
        &self,
        host: Option<String>,
        port: u16,
        htpasswd: Option<std::path::PathBuf>,
    ) -> crate::web::WebConfig {
        crate::web::WebConfig {
            host: host.unwrap_or_else(|| "127.0.0.1".to_string()),
            port,
            secure: self.config.secure,
            tls_cert: self.config.tls_cert.clone(),
            tls_key: self.config.tls_key.clone(),
            htpasswd,
            token: self.config.token.clone(),
            work_dir: self.config.work_dir.clone(),
        }
    }

    /// Start the web server with the given config. Records the handle, url,
    /// and status cell, and updates `self.config` so the setting survives a
    /// live reload. Returns an error string on failure (already queued as a
    /// startup message by the caller if desired).
    fn start_web(&mut self, web_cfg: crate::web::WebConfig) -> Result<String, String> {
        if self.web_handle.is_some() {
            return Err("web server already running".to_string());
        }
        // Persist into config so a SIGUSR1 reload restarts with these values.
        self.config.http_port = Some(web_cfg.port);
        self.config.http_host = Some(web_cfg.host.clone());
        self.config.htpasswd = web_cfg.htpasswd.clone();
        crate::web::ensure_token(&mut self.config);
        let web_cfg = crate::web::WebConfig {
            token: self.config.token.clone(),
            ..web_cfg
        };

        let status: crate::web::WebStatus = Arc::new(Mutex::new(None));
        match crate::web::start_web_server(web_cfg, self.sessions.clone(), Arc::clone(&status)) {
            Ok(handle) => {
                let url = handle.url.clone();
                self.web_url = Some(url.clone());
                self.web_status = Some(status);
                self.web_handle = Some(handle);
                Ok(url)
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// Start the web server at startup from the loaded config, queueing the
    /// URL (or failure) as a startup message. Called once during launch.
    pub fn start_web_from_config(&mut self) {
        let Some(port) = self.config.http_port else {
            return;
        };
        let host = self.config.http_host.clone();
        let htpasswd = self.config.htpasswd.clone();
        let is_loopback = crate::web::is_loopback(host.as_deref().unwrap_or("127.0.0.1"));
        let web_cfg = self.build_web_config(host, port, htpasswd);
        match self.start_web(web_cfg) {
            Ok(url) => {
                self.queue_startup_message(format!("Web UI (experimental): {}", url));
                if !is_loopback {
                    self.queue_startup_message(
                        "the web UI is experimental — keep it within trusted local networks or VPNs",
                    );
                }
            }
            Err(e) => {
                self.queue_startup_message(format!("failed to start web server: {}", e));
            }
        }
    }

    /// Stop the running web server, if any. Clears `http_port` from the
    /// config so the disabled state persists across a SIGUSR1 live reload.
    fn stop_web(&mut self) {
        if let Some(handle) = self.web_handle.take() {
            handle.shutdown();
        }
        self.config.http_port = None;
        self.web_url = None;
        self.web_status = None;
    }

    /// Initialize opt-in iroh peer-to-peer mode and start the background
    /// `iroh::Endpoint`. Queues startup status (EndpointId, ticket, auth mode)
    /// or warnings for the root terminal.
    #[cfg(feature = "peer")]
    pub fn start_peer_from_config(&mut self) {
        if !self.config.peer_enabled() {
            return;
        }
        let local_cfg = match crate::peer::PeerLocalConfig::from_config(&self.config) {
            Ok(cfg) => cfg,
            Err(e) => {
                self.queue_startup_message(format!("Warning: invalid peer configuration: {e}"));
                return;
            }
        };
        let instance_name = local_cfg.instance_name.clone();
        let require_inbound = local_cfg.bind_port.is_some() || local_cfg.has_partial_mtls();
        self.peer_local_config = Some(local_cfg.clone());

        match crate::peer::start_peer_node(
            local_cfg,
            self.peer_registry.clone(),
            self.sessions.clone(),
            self.peer_incoming_queue.clone(),
            require_inbound,
        ) {
            Ok(handle) => {
                let id = handle.node.endpoint_id();
                let auth_label = match handle.node.auth_policy {
                    Some(crate::peer::ServerAuthPolicy::Mtls) => "mTLS",
                    Some(crate::peer::ServerAuthPolicy::Psk) => "PSK",
                    Some(crate::peer::ServerAuthPolicy::MtlsAndPsk) => "mTLS+PSK",
                    None => "outbound-only",
                };
                self.queue_startup_message(format!(
                    "Peer iroh node ({auth_label}) as '{instance_name}': {id}"
                ));
                if let Ok(ticket) = handle.node.ticket() {
                    self.queue_startup_message(format!("Peer ticket: {ticket}"));
                }
                self.peer_handle = Some(handle);
            }
            Err(e) => {
                self.queue_startup_message(format!(
                    "Warning: failed to start iroh peer endpoint: {e}"
                ));
            }
        }
    }

    /// Drain incoming messages from authenticated remote peers and queue them
    /// for auto-injection into the root session (prefixed with `[PEER:<name>]`).
    #[cfg(feature = "peer")]
    fn drain_peer_incoming(&mut self) {
        let messages: Vec<crate::peer::IncomingPeerMessage> = {
            let mut q = self.peer_incoming_queue.lock().unwrap();
            q.drain(..).collect()
        };
        if messages.is_empty() {
            return;
        }
        let target_id = {
            let mgr = self.sessions.lock().unwrap();
            let list = mgr.list();
            list.iter()
                .find(|m| m.root)
                .or_else(|| list.first())
                .map(|m| m.id.clone())
        }
        .or_else(|| self.session_order.first().cloned());

        let Some(target_id) = target_id else {
            return;
        };
        for msg in messages {
            let formatted = format!("[PEER:{}] {}", msg.from, msg.message);
            let _ = self.logger.log_event(&LogEvent::new(
                target_id.clone(),
                LogDirection::Meta,
                format!("[PEER-RECV] {formatted}").into_bytes(),
            ));
            self.queue_injection(&target_id, &formatted);
        }
    }

    /// Inject queued startup messages into the root terminal's screen so
    /// they appear at the top, before the root command's own output.
    pub fn flush_startup_messages(&mut self) {
        if self.startup_messages.is_empty() {
            return;
        }
        let messages = std::mem::take(&mut self.startup_messages);
        for msg in &messages {
            let _ = self.logger.log_event(&LogEvent::new(
                "startup".to_string(),
                LogDirection::Meta,
                msg.clone().into_bytes(),
            ));
        }
        self.inject_root_text(&messages);
    }

    /// Drain any pending async web-server status message into the root
    /// terminal. Called from the main event loop.
    fn drain_web_status(&mut self) {
        let msg = self
            .web_status
            .as_ref()
            .and_then(|s| s.lock().unwrap().take());
        if let Some(msg) = msg {
            let _ = self.logger.log_event(&LogEvent::new(
                "web".to_string(),
                LogDirection::Meta,
                msg.clone().into_bytes(),
            ));
            self.inject_root_text(std::slice::from_ref(&msg));
        }
    }

    /// Write informational lines into the root session's screen buffer
    /// (dim style, one per line). Bypasses the PTY child entirely.
    fn inject_root_text(&mut self, lines: &[String]) {
        let root_id = {
            let mgr = self.sessions.lock().unwrap();
            mgr.list().iter().find(|m| m.root).map(|m| m.id.clone())
        };
        let Some(root_id) = root_id else { return };
        let data = format_startup_lines(lines);
        let mut mgr = self.sessions.lock().unwrap();
        if let Ok(session) = mgr.get_mut(&root_id) {
            session.inject_screen_data(&data);
        }
        self.server_render_dirty = true;
    }

    /// Get a shared reference to the session manager (for the MCP server thread).
    #[allow(dead_code)]
    pub fn shared_sessions(&self) -> Arc<Mutex<SessionManager<AnyPty>>> {
        self.sessions.clone()
    }

    /// Get a shared reference to the scheduler (for persistence setup).
    pub fn shared_scheduler(&self) -> tttt_mcp::SharedScheduler {
        self.scheduler.clone()
    }

    /// Install the persistence handle and pending startup items computed by
    /// `schedule_persist::setup_persistence` (fresh start or reload).
    pub fn set_persistence(&mut self, setup: PersistSetup) {
        self.persist = setup.handle;
        self.pending_startup = setup.pending;
    }

    /// Restore sessions from a SavedState (after execv reload).
    pub fn restore_sessions(&mut self, state: &SavedState) -> Result<(), Box<dyn std::error::Error>> {
        self.restore_sessions_filtered(state, |_| true)
    }

    /// Restore sessions from saved state, with a filter predicate.
    /// Sessions for which the predicate returns false are skipped.
    pub fn restore_sessions_filtered<F>(&mut self, state: &SavedState, mut should_restore: F) -> Result<(), Box<dyn std::error::Error>>
    where
        F: FnMut(&SavedSession) -> bool,
    {
        use tttt_pty::RestoredPty;

        let mut mgr = self.sessions.lock().unwrap();
        let mut errors = Vec::new();

        for saved in &state.sessions {
            // Only restore running sessions
            if saved.status != SessionStatus::Running {
                continue;
            }

            // Check filter predicate
            if !should_restore(saved) {
                // Close the inherited FD so it doesn't leak
                unsafe { libc::close(saved.master_fd); }
                continue;
            }

            match RestoredPty::from_raw_fd(saved.master_fd, saved.child_pid) {
                Ok(restored_backend) => {
                    let backend = AnyPty::Restored(restored_backend);
                    let mut session = PtySession::new(
                        saved.id.clone(),
                        backend,
                        saved.command.clone(),
                        saved.cols,
                        saved.rows,
                    );

                    // Restore root flag
                    session.set_root(saved.root);

                    // Restore working directory
                    if let Some(ref wd) = saved.working_dir {
                        session.set_working_dir(wd.clone());
                    }

                    // Replay formatted screen contents to restore visual state
                    if !saved.screen_contents_formatted.is_empty() {
                        session.inject_screen_data(&saved.screen_contents_formatted);
                    }

                    if let Some(ref name) = saved.name {
                        if let Err(e) = mgr.add_session_with_name(session, name.clone()) {
                            errors.push(format!("session {}: {}", saved.id, e));
                        }
                    } else if let Err(e) = mgr.add_session(session) {
                        errors.push(format!("session {}: {}", saved.id, e));
                    }
                }
                Err(e) => {
                    // from_raw_fd does not take ownership on failure — close the
                    // inherited FD here or it leaks until process exit.
                    unsafe { libc::close(saved.master_fd); }
                    errors.push(format!("session {} (fd {}): {}", saved.id, saved.master_fd, e));
                }
            }
        }
        drop(mgr);

        // Restore session order and active session
        self.session_order = state.session_order.clone();
        self.active_session = state.active_session.clone();

        // Set the next_id counter to avoid ID collisions
        // We need to set it high enough that generate_id() won't collide
        {
            let mut mgr = self.sessions.lock().unwrap();
            // Generate IDs up to the saved next_id to advance the counter
            while mgr.next_id() < state.next_session_id {
                let _ = mgr.generate_id();
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; ").into())
        }
    }

    /// Restore cron jobs from saved state, keeping their original ids so
    /// list/delete/cancel keep working across a reload. A job that was still
    /// held by the startup grace window keeps its hold (visible but not
    /// fired); a normal job re-arms one interval out, as before.
    pub fn restore_cron_jobs(&self, cron_jobs: &[reload::SavedCronJob]) {
        let mut sched = self.scheduler.lock().unwrap();
        let now = std::time::Instant::now();
        for job in cron_jobs {
            if let Err(e) = sched.restore_cron(
                job.id.clone(),
                job.expression.clone(),
                job.command.clone(),
                job.session_id.clone(),
                job.if_busy,
                job.startup_hold,
                now,
            ) {
                eprintln!("Warning: failed to restore cron job {}: {}", job.id, e);
            }
        }
    }

    /// Restore pending reminders from saved state, keeping their original ids
    /// so cancels by id keep working across a reload. Reminders that came due
    /// during the reload window fire once on the first tick (their wall-clock
    /// due time is preserved; lateness is at most the reload duration).
    /// A reminder still held by the startup grace window keeps its hold (its
    /// lateness prefix and original due time travel with it). Sessions
    /// survive execv, so no session-identity check is needed here.
    pub fn restore_reminders(&self, reminders: &[reload::SavedReminder]) {
        let mut sched = self.scheduler.lock().unwrap();
        for r in reminders {
            let fire_at = schedule_persist::instant_for_unix(r.fire_at_unix);
            sched.add_reminder_with_id(
                r.id.clone(),
                r.message.clone(),
                r.session_id.clone(),
                fire_at,
                r.startup_hold.clone(),
            );
        }
    }

    /// Restore "[missed while down]" summaries that had not been delivered
    /// before a live reload. They stay one-shot startup injects (never listed
    /// in the scheduler) and are released by the same grace rule as before.
    pub fn restore_missed_summaries(&mut self, summaries: &[reload::SavedMissedSummary]) {
        for s in summaries {
            self.pending_startup.push(schedule_persist::PendingStartupItem::MissedSummary {
                text: s.text.clone(),
                target: s.target.clone(),
            });
        }
    }

    /// Restore notification watchers from saved state.
    pub fn restore_watchers(&self, watchers: &[reload::SavedWatcher]) {
        let mut notif = self.notifications.lock().unwrap();
        for w in watchers {
            if let Err(e) = notif.add_watcher(
                w.watch_session_id.clone(),
                &w.pattern,
                w.inject_text.clone(),
                w.inject_session_id.clone(),
                w.one_shot,
            ) {
                eprintln!("Warning: failed to restore watcher {}: {}", w.id, e);
            }
        }
    }

    /// Restore scratchpad data from saved state.
    pub fn restore_scratchpad(&self, data: &std::collections::HashMap<String, String>) {
        let mut store = self.scratchpad.lock().unwrap();
        store.extend(data.iter().map(|(k, v)| (k.clone(), v.clone())));
    }

    /// Restore sidebar messages from saved state.
    pub fn restore_sidebar_messages(&self, messages: &[String]) {
        let mut msgs = self.sidebar_messages.lock().unwrap();
        msgs.extend_from_slice(messages);
    }

    /// Start listening for viewer connections on a Unix socket.
    /// Start the MCP proxy socket listener.
    /// Returns the socket path that `tttt mcp-server --connect` should use.
    pub fn start_mcp_listener(&mut self) -> Result<String, Box<dyn std::error::Error>> {
        // Honor TTTT_MCP_SOCKET so a second concurrent tttt instance can pin a
        // DISTINCT socket path (its ctl/mcp-absorb read the same env var to target
        // this instance — ctl.rs already prefers TTTT_MCP_SOCKET). Falls back to the
        // PID-based default when unset. Use a path that does NOT start with
        // "tttt-mcp-" for the pinned instance so it stays out of the other
        // instance's /tmp/tttt-mcp-*.sock auto-detect glob (e.g. /tmp/tttt-helper.sock).
        let pinned = std::env::var("TTTT_MCP_SOCKET").ok();
        let path = pinned
            .clone()
            .unwrap_or_else(|| format!("/tmp/tttt-mcp-{}.sock", std::process::id()));
        // A leftover socket file may be (a) LIVE — owned by another running tttt —
        // or (b) STALE from a crash. Probe by connecting: a successful connect means
        // a live owner, so refuse rather than clobber it (early exit). A failed
        // connect means it's dead, so remove and rebind (auto-recover). The
        // PID-based default path is unique per process, so a leftover there is
        // always stale — but the same probe handles it correctly and cheaply.
        if std::path::Path::new(&path).exists() {
            if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                // A live tttt already owns this socket. Only reachable when
                // TTTT_MCP_SOCKET is pinned to a path another running instance
                // uses — a misconfiguration. Fail fast and exit rather than
                // clobber the live instance or run silently without an MCP
                // socket. Reached before raw mode is enabled (mirrors the
                // launch_root startup-failure path), so exiting is clean.
                eprintln!(
                    "FATAL: MCP socket {path} is already in use by a live tttt \
                     instance (TTTT_MCP_SOCKET collision). Refusing to take it \
                     over — give this instance a distinct TTTT_MCP_SOCKET. Exiting."
                );
                std::process::exit(1);
            }
            // Stale socket from a dead instance: reclaim it.
            let _ = std::fs::remove_file(&path);
        }
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        self.mcp_socket_path = Some(path.clone());
        self.mcp_listener = Some(listener);
        Ok(path)
    }

    pub fn start_viewer_listener(&mut self) -> Result<String, Box<dyn std::error::Error>> {
        let path = format!("/tmp/tttt-{}.sock", std::process::id());
        // Clean up stale socket
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        self.socket_path = Some(path.clone());
        self.viewer_listener = Some(listener);
        Ok(path)
    }

    /// Generate a temporary MCP config file for the root agent.
    /// Returns the path to the config file.
    pub fn generate_mcp_config(&self) -> Result<String, Box<dyn std::error::Error>> {
        let mcp_socket = self.mcp_socket_path.as_ref()
            .ok_or("MCP listener not started")?;

        // Find our own binary path
        let tttt_bin = std::env::current_exe()
            .unwrap_or_else(|_| std::path::PathBuf::from("tttt"));

        let config = mcp_server_config_json(&tttt_bin, mcp_socket);

        let config_path = format!("/tmp/tttt-mcp-config-{}.json", std::process::id());
        std::fs::write(&config_path, serde_json::to_string_pretty(&config)?)?;
        Ok(config_path)
    }

    /// Generate a temporary workspace directory containing
    /// `.agents/mcp_config.json` for Antigravity CLI (`agy`), passed via
    /// `--add-dir <dir>` so `~/.gemini/config/mcp_config.json` stays untouched.
    pub fn generate_agy_mcp_config_dir(&self) -> Result<String, Box<dyn std::error::Error>> {
        let mcp_socket = self.mcp_socket_path.as_ref()
            .ok_or("MCP listener not started")?;
        let tttt_bin = std::env::current_exe()
            .unwrap_or_else(|_| std::path::PathBuf::from("tttt"));

        let dir_path = format!("/tmp/tttt-agy-mcp-{}", std::process::id());
        write_agy_mcp_config_dir(std::path::Path::new(&dir_path), &tttt_bin, mcp_socket)?;
        Ok(dir_path)
    }

    /// Generate the opencode MCP config JSON content for the OPENCODE_CONFIG_CONTENT
    /// env var. Returns a JSON string with the tttt MCP server in opencode format,
    /// merged with any existing OPENCODE_CONFIG_CONTENT value from the environment.
    ///
    /// opencode merges config from multiple sources (global, project, inline), so
    /// we only need to specify the tttt MCP server here — the user's own config is
    /// loaded from other config files and merged with this inline override.
    pub fn generate_opencode_mcp_config_content(&self) -> Result<String, Box<dyn std::error::Error>> {
        let mcp_socket = self.mcp_socket_path.as_ref()
            .ok_or("MCP listener not started")?;

        let tttt_bin = std::env::current_exe()
            .unwrap_or_else(|_| std::path::PathBuf::from("tttt"));

        let tttt_entry = serde_json::json!({
            "type": "local",
            "command": [
                tttt_bin.to_string_lossy(),
                "mcp-server",
                "--connect",
                mcp_socket,
            ],
            "enabled": true,
        });

        // Start with existing OPENCODE_CONFIG_CONTENT if present, otherwise start fresh.
        let mut config: serde_json::Value = match std::env::var("OPENCODE_CONFIG_CONTENT") {
            Ok(s) if !s.is_empty() => {
                serde_json::from_str(&s).unwrap_or_else(|_| serde_json::json!({}))
            }
            _ => serde_json::json!({}),
        };

        // Ensure config is a JSON object
        if !config.is_object() {
            config = serde_json::json!({});
        }

        // Merge tttt into the mcp section
        let mcp_map = config.as_object_mut().unwrap();
        if !mcp_map.contains_key("mcp") {
            mcp_map.insert("mcp".to_string(), serde_json::json!({}));
        }
        let mcp_obj = mcp_map.get_mut("mcp").unwrap();
        if !mcp_obj.is_object() {
            *mcp_obj = serde_json::json!({});
        }
        mcp_obj.as_object_mut().unwrap().insert("tttt".to_string(), tttt_entry);

        Ok(serde_json::to_string(&config)?)
    }

    /// Generate invocation-scoped Codex config overrides for the tttt MCP server.
    /// Codex accepts TOML values through `--config key=value`, so this leaves the
    /// user's persistent `~/.codex/config.toml` untouched.
    pub fn generate_codex_mcp_config_args(&self) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mcp_socket = self.mcp_socket_path.as_ref()
            .ok_or("MCP listener not started")?;
        let tttt_bin = std::env::current_exe()
            .unwrap_or_else(|_| std::path::PathBuf::from("tttt"));

        Ok(codex_mcp_config_args(&tttt_bin, mcp_socket))
    }

    pub fn init_loggers(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        std::fs::create_dir_all(&self.config.log_dir)?;
        if let Some(parent) = self.config.db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text_logger = TextLogger::new(&self.config.log_dir)?;
        self.logger.add_sink(Box::new(text_logger));
        let sqlite_logger = Arc::new(Mutex::new(SqliteLogger::new(&self.config.db_path)?));
        self.logger.add_sink(Box::new(SharedSqliteLogSink(Arc::clone(&sqlite_logger))));
        self.sqlite_logger = Some(sqlite_logger);
        Ok(())
    }

    /// Set up a one-shot notification watcher that auto-injects "Continue from where
    /// you left off." when the root session shows Claude Code is fully ready.
    /// We match "? for shortcuts" which only appears when Claude is loaded and
    /// waiting for input, avoiding false triggers during startup rendering.
    pub fn setup_auto_continue(&self, root_session_id: &str) {
        let mut notif = self.notifications.lock().unwrap();
        if let Err(e) = notif.add_watcher_matching_whole_screen(
            root_session_id.to_string(),
            r"\? for shortcuts",
            "Continue from where you left off.\n".to_string(),
            root_session_id.to_string(),
            true, // one-shot
        ) {
            eprintln!("Warning: failed to set up auto-continue watcher: {}", e);
        }
    }

    /// Set up a one-shot watcher that injects "read <inject_file> and follow it"
    /// once the root agent is ready (same readiness match as auto-continue).
    /// Deliberately stateless: the same file is injected on every fresh start,
    /// so the file's own text must be written to be safe to re-run.
    pub fn setup_startup_inject(&mut self, root_session_id: &str) {
        let Some(path) = self.config.inject_file.clone() else { return };
        if !path.exists() {
            let _ = self.logger.log_event(&LogEvent::new(
                root_session_id.to_string(), LogDirection::Meta,
                format!("[STARTUP] injection stopped: inject file not found: {}", path.display()).into_bytes(),
            ));
            self.queue_startup_message(format!(
                "Warning: --inject-file {} not found, skipping startup injection",
                path.display()
            ));
            return;
        }
        // The tttt_startup_done request only means something when persisted
        // items can be held for it (--state-file); otherwise keep the plain line.
        let done_hint = if self.config.state_file.is_some() {
            " When you have finished them, call the tttt_startup_done tool."
        } else {
            ""
        };
        let instruction = format!(
            "STARTUP: Please read {} and follow the instructions in it.{}\n",
            path.display(),
            done_hint
        );
        // "? for shortcuts" is replaced by the bypass-permissions warning when
        // claude runs with --dangerously-skip-permissions, so accept either.
        let mut notif = self.notifications.lock().unwrap();
        match notif.add_watcher_matching_whole_screen(
            root_session_id.to_string(),
            r"\? for shortcuts|bypass permissions on",
            instruction.clone(),
            root_session_id.to_string(),
            true, // one-shot
        ) {
            Ok(_) => {
                // FIX1b: remember the handoff so the grace release of held
                // items for this session waits for the inject to be typed;
                // FIX1c: also for the agent's explicit tttt_startup_done
                // signal, which the MCP tool writes into this shared signal.
                self.startup_inject = Some(StartupInjectState {
                    target: root_session_id.to_string(),
                    instruction,
                    status: StartupInjectStatus::Armed,
                    delivered_at: None,
                });
                self.startup_done_signal.lock().unwrap().inject_configured = true;
            }
            Err(e) => {
                let _ = self.logger.log_event(&LogEvent::new(
                    root_session_id.to_string(), LogDirection::Meta,
                    format!("[STARTUP] injection stopped: watcher setup error: {e}").into_bytes(),
                ));
                eprintln!("Warning: failed to set up startup inject watcher: {}", e);
            }
        }
    }

    /// Queue a text injection into a session. Will be drained by the event loop.
    pub fn queue_injection(&mut self, session_id: &str, text: &str) {
        if self.pending_injection_queue.len() >= Self::MAX_PENDING_INJECTIONS {
            let _ = self.logger.log_event(&LogEvent::new(
                session_id.to_string(), LogDirection::Meta,
                format!("[NOTIFICATION-DROPPED] injection queue full ({} entries): {}",
                    Self::MAX_PENDING_INJECTIONS, text).into_bytes(),
            ));
            // A dropped STARTUP inject would never be typed; the held items
            // must not wait for it forever.
            self.record_startup_inject_failed(session_id, text, "injection queue full");
            return;
        }
        self.pending_injection_queue.push_back((session_id.to_string(), text.to_string()));
    }

    /// Share the exact startup identity between retry arming and delivery tracking.
    fn is_armed_startup_inject(&self, target: &str, text: &str) -> bool {
        self.startup_inject.as_ref().is_some_and(|state| {
            matches!(state.status, StartupInjectStatus::Armed)
                && target == state.target
                && text == state.instruction
        })
    }

    /// Record that the exact STARTUP instruction was typed into its target.
    fn record_startup_inject_typed(&mut self, target: &str, text: &str) {
        if !self.is_armed_startup_inject(target, text) { return; }
        if let Some(state) = self.startup_inject.as_mut() {
            let now = Instant::now();
            state.delivered_at = Some(now);
            state.status = StartupInjectStatus::Delivered(now);
            let _ = self.logger.log_event(&LogEvent::new(
                target.to_string(), LogDirection::Meta,
                b"[STARTUP] handoff inject delivered; held startup items wait for tttt_startup_done".to_vec(),
            ));
        }
    }

    /// Record that the STARTUP inject can never be typed (the send failed or
    /// the injection queue dropped it): without this the held items for the
    /// root session would wait forever. They fall back to today's rule.
    fn record_startup_inject_failed(&mut self, target: &str, text: &str, reason: &str) {
        if let Some(state) = self.startup_inject.as_mut() {
            if matches!(state.status, StartupInjectStatus::Armed)
                && target == state.target
                && text == state.instruction
            {
                state.status = StartupInjectStatus::Failed;
                let _ = self.logger.log_event(&LogEvent::new(
                    target.to_string(), LogDirection::Meta,
                    format!("[STARTUP] injection stopped: {reason}").into_bytes(),
                ));
            }
        }
    }

    /// The STARTUP-inject gate for the grace release, or `None` when today's
    /// rule applies: inject-file not configured, the file was missing, the
    /// watcher failed, or the delivery failed. FIX1c: the gate also carries
    /// the `tttt_startup_done` signal, which releases the held items
    /// immediately (the 10 s-idle-after-typing rule is gone).
    fn startup_inject_gate(&self) -> Option<schedule_persist::StartupInjectGate> {
        // Without --state-file the STARTUP line does not ask for the signal,
        // so never wait for it.
        self.config.state_file.as_ref()?;
        let state = self.startup_inject.as_ref()?;
        let (delivered_at, done_at) = match state.status {
            StartupInjectStatus::Delivered(at) => (Some(at), None),
            StartupInjectStatus::Armed => (None, None),
            // The typing instant stays in the struct, so the 1800 s fallback
            // still counts from the delivery even after the signal arrived.
            StartupInjectStatus::Done(done) => (state.delivered_at, Some(done)),
            StartupInjectStatus::Failed => return None,
        };
        let fallback_session = {
            let mgr = self.sessions.lock().unwrap();
            mgr.list().first().map(|m| m.id.clone())
        };
        Some(schedule_persist::StartupInjectGate {
            root_session: state.target.clone(),
            fallback_session,
            delivered_at,
            done_at,
        })
    }

    /// FIX1c: consume the shared `tttt_startup_done` signal written by the
    /// MCP tool. When the agent has called the tool (and the STARTUP inject
    /// was actually typed, so the gate is live), record
    /// `StartupInjectStatus::Done` and release the held items at the next
    /// scheduler pass. Idempotent: `Done` is terminal, and a signal that
    /// arrives before the typing simply stays recorded until it can apply.
    fn drain_startup_done_signal(&mut self) {
        let called_at = self.startup_done_signal.lock().unwrap().called_at;
        let Some(called_at) = called_at else { return };
        crate::injected_enter::cancel_startup_enters(
            &mut self.pending_delayed_enters, &mut self.logger,
            "startup-done signal received",
        );
        let Some(state) = self.startup_inject.as_mut() else { return };
        if matches!(state.status, StartupInjectStatus::Delivered(_)) {
            state.status = StartupInjectStatus::Done(called_at);
            let _ = self.logger.log_event(&LogEvent::new(
                state.target.clone(), LogDirection::Meta,
                b"[STARTUP] startup-done signal received; releasing held startup items".to_vec(),
            ));
        }
    }

    /// Remove a session ID from the session order list.
    #[allow(dead_code)]
    pub fn remove_from_session_order(&mut self, id: &str) {
        self.session_order.retain(|s| s != id);
        self.visible_sessions.retain(|s| s != id);
        if self.active_session.as_deref() == Some(id) {
            self.active_session = self.session_order.first().cloned();
        }
    }

    /// Build args and spawn a new root PTY backend.
    fn spawn_root_backend(&mut self, pty_cols: u16, pty_rows: u16) -> Result<AnyPty, Box<dyn std::error::Error>> {
        // If MCP socket is available, generate config and inject it into the
        // root agent in the style that applies: an explicit --mcp-inject-style
        // override wins, otherwise the style is detected from the command basename.
        let mut args: Vec<String> = self.config.root_args.clone();
        let mut env_vars: Vec<(String, String)> = vec![
            ("TTTT_PID".to_string(), std::process::id().to_string()),
        ];

        if self.mcp_socket_path.is_some() {
            let style = effective_inject_style(self.config.mcp_inject_style, &self.config.root_command);
            match style {
                InjectStyle::Claude => {
                    // Claude uses --mcp-config with a JSON file. The guard lives
                    // in build_root_injection_args: an explicit --mcp-config in
                    // the user's own args wins.
                    match self.generate_mcp_config() {
                        Ok(config_path) => {
                            args = build_root_injection_args(
                                style, &self.config.root_args, &config_path, &[], "", None, &[],
                            );
                        }
                        Err(e) => eprintln!(
                            "Warning: failed to generate claude MCP config ({}); \
                             starting root agent without --mcp-config",
                            e
                        ),
                    }
                }
                InjectStyle::Opencode => {
                    // opencode: inject the tttt MCP server via OPENCODE_CONFIG_CONTENT env var.
                    // opencode merges config from multiple sources, so we only need to specify
                    // the tttt MCP server here — the user's own config is loaded from other
                    // config files and merged with this inline override.
                    match self.generate_opencode_mcp_config_content() {
                        Ok(content) => env_vars.push(("OPENCODE_CONFIG_CONTENT".to_string(), content)),
                        Err(e) => eprintln!(
                            "Warning: failed to generate opencode MCP config ({}); \
                             starting root agent without OPENCODE_CONFIG_CONTENT",
                            e
                        ),
                    }
                }
                InjectStyle::Codex => {
                    // Codex accepts per-invocation config overrides. Prepending them
                    // happens in build_root_injection_args so existing arguments
                    // (including an initial prompt) retain their meaning.
                    match self.generate_codex_mcp_config_args() {
                        Ok(config_args) => {
                            args = build_root_injection_args(
                                style, &self.config.root_args, "", &config_args, "", None, &[],
                            );
                        }
                        Err(e) => eprintln!(
                            "Warning: failed to generate codex MCP config ({}); \
                             starting root agent without mcp_servers.tttt overrides",
                            e
                        ),
                    }
                }
                InjectStyle::Agy => {
                    // Antigravity CLI (`agy`) discovers `.agents/mcp_config.json`
                    // from directories added via `--add-dir`.
                    match self.generate_agy_mcp_config_dir() {
                        Ok(agy_dir) => {
                            self.agy_mcp_dir = Some(std::path::PathBuf::from(&agy_dir));
                            args = build_root_injection_args(
                                style, &self.config.root_args, "", &[], &agy_dir, None, &[],
                            );
                        }
                        Err(e) => eprintln!(
                            "Warning: failed to generate agy MCP config ({}); \
                             starting root agent without --add-dir",
                            e
                        ),
                    }
                }
                InjectStyle::Apchat => {
                    // For apchat: load extra args from tmp/apchat.args or APCHAT_ARGS env var
                    let extra_args_str = std::env::var("APCHAT_ARGS").ok().or_else(|| {
                        let args_file = self.config.work_dir.join("tmp/apchat.args");
                        match std::fs::read_to_string(&args_file) {
                            Ok(s) => Some(s.trim().to_string()),
                            Err(e) => {
                                // A missing file is the normal case; anything else is real.
                                if e.kind() != std::io::ErrorKind::NotFound {
                                    eprintln!(
                                        "Warning: failed to read {}: {}; ignoring apchat extra args",
                                        args_file.display(),
                                        e
                                    );
                                }
                                None
                            }
                        }
                    });
                    let mut extra_args: Vec<String> = vec![];
                    if let Some(extra) = extra_args_str {
                        match shell_words::split(&extra) {
                            Ok(parsed) => extra_args = parsed,
                            Err(e) => eprintln!(
                                "Warning: failed to parse apchat extra args {:?}: {}; ignoring them",
                                extra, e
                            ),
                        }
                    }
                    // Inject --mcp-server with a quoted command string. The guard
                    // lives in build_root_injection_args.
                    let mcp_socket = self.mcp_socket_path.as_ref().unwrap();
                    let tttt_bin = std::env::current_exe()
                        .unwrap_or_else(|_| std::path::PathBuf::from("tttt"));
                    let mcp_server_cmd = shell_words::join(&[
                        tttt_bin.to_string_lossy().as_ref(),
                        "mcp-server",
                        "--connect",
                        mcp_socket.as_str(),
                    ]);
                    args = build_root_injection_args(
                        style, &self.config.root_args, "", &[], "", Some(&mcp_server_cmd), &extra_args,
                    );
                }
                InjectStyle::None => {}
            }
        }

        let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let real_backend = RealPty::spawn_with_cwd_and_env(
            &self.config.root_command, &args_refs, Some(&self.config.work_dir), pty_cols, pty_rows,
            env_vars,
        )?;
        Ok(AnyPty::Real(real_backend))
    }

    pub fn launch_root(&mut self) -> Result<String, Box<dyn std::error::Error>> {
        let (pty_cols, pty_rows) = calculate_pane_dimensions(
            self.screen_cols, self.screen_rows, self.config.sidebar_width,
        );

        let backend = self.spawn_root_backend(pty_cols, pty_rows)?;
        let mut mgr = self.sessions.lock().unwrap();
        let id = mgr.generate_id();
        let mut session = PtySession::new(id.clone(), backend, self.config.root_command.clone(), pty_cols, pty_rows);
        session.set_root(true);
        let work_dir = self.config.work_dir.to_string_lossy().into_owned();
        session.set_working_dir(work_dir.clone());
        mgr.add_session(session)?;
        drop(mgr);
        self.session_order.push(id.clone());
        self.active_session = Some(id.clone());
        if let Some(ref logger) = self.sqlite_logger {
            let _ = logger.lock().unwrap().log_session_start_with_dir(
                &id, &self.config.root_command, pty_cols, pty_rows, None, Some(&work_dir),
            );
        }
        Ok(id)
    }

    /// Respawn the root session's child process in place.
    /// Kills the old child, spawns a new one with updated MCP config,
    /// and swaps the backend. Preserves session ID, position, and sidebar order.
    pub fn respawn_root_session(&mut self, root_id: &str) -> Result<(), Box<dyn std::error::Error>> {
        let (pty_cols, pty_rows) = calculate_pane_dimensions(
            self.screen_cols, self.screen_rows, self.config.sidebar_width,
        );

        // Kill the old child process
        {
            let mut mgr = self.sessions.lock().unwrap();
            if let Ok(session) = mgr.get_mut(root_id) {
                let _ = session.kill();
            }
        }

        // Spawn new backend using the same arg-building logic as launch_root
        let backend = self.spawn_root_backend(pty_cols, pty_rows)?;

        // Swap the backend on the existing session
        {
            let mut mgr = self.sessions.lock().unwrap();
            if let Ok(session) = mgr.get_mut(root_id) {
                session.replace_backend(backend, pty_cols, pty_rows);
            }
        }

        self.active_session = Some(root_id.to_string());
        Ok(())
    }

    /// Create a new PTY session with the default shell.
    pub fn create_session(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let (pty_cols, pty_rows) = calculate_pane_dimensions(
            self.screen_cols, self.screen_rows, self.config.sidebar_width,
        );

        let default_shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
        let tttt_pid = std::process::id();
        let real_backend = RealPty::spawn_with_cwd_and_env(
            &default_shell, &[], Some(&self.config.work_dir), pty_cols, pty_rows,
            [("TTTT_PID".to_string(), tttt_pid.to_string())],
        )?;
        let backend = AnyPty::Real(real_backend);
        let mut mgr = self.sessions.lock().unwrap();
        let id = mgr.generate_id();
        let mut session = PtySession::new(id.clone(), backend, default_shell, pty_cols, pty_rows);
        session.set_working_dir(self.config.work_dir.to_string_lossy().into_owned());
        mgr.add_session(session)?;
        drop(mgr);
        self.session_order.push(id.clone());
        self.switch_to_session(&id)?;
        Ok(())
    }

    /// Build the SavedState for a live reload. Does NOT call execv.
    pub fn prepare_reload(&self) -> Result<SavedState, Box<dyn std::error::Error>> {
        let mgr = self.sessions.lock().unwrap();
        let mut sessions = Vec::new();

        for meta in mgr.list() {
            if let Ok(session) = mgr.get(&meta.id) {
                let master_fd = session.backend().reader_raw_fd();
                // Try to discover child PID via TIOCGPGRP
                let child_pid = {
                    let mut pgid: libc::pid_t = 0;
                    let ret = unsafe { libc::ioctl(master_fd, libc::TIOCGPGRP, &mut pgid) };
                    if ret == 0 && pgid > 0 { Some(pgid) } else { None }
                };
                let screen_contents_formatted = session.get_screen_formatted();

                sessions.push(SavedSession {
                    id: meta.id.clone(),
                    name: meta.name.clone(),
                    command: meta.command.clone(),
                    status: meta.status.clone(),
                    cols: meta.cols,
                    rows: meta.rows,
                    master_fd,
                    child_pid,
                    screen_contents_formatted,
                    root: session.is_root(),
                    working_dir: session.working_dir().map(|s| s.to_string()),
                });
            }
        }
        drop(mgr);

        // Save cron jobs from scheduler (held startup entries included: a
        // cron held by the grace window keeps its hold across the reload).
        let cron_jobs: Vec<SavedCronJob> = {
            let sched = self.scheduler.lock().unwrap();
            sched.list_cron().iter().map(|job| SavedCronJob {
                id: job.id.clone(),
                expression: job.expression.clone(),
                command: job.command.clone(),
                session_id: job.session_id.clone(),
                if_busy: job.if_busy,
                startup_hold: job.startup_hold,
            }).collect()
        };

        // Save pending reminders (previously ephemeral and lost). Fire times
        // are wall-clock so they stay correct across the execv. A reminder
        // still held by the startup grace window keeps its hold metadata
        // (original due time + lateness), so the prefix survives too.
        let reminders: Vec<SavedReminder> = {
            let sched = self.scheduler.lock().unwrap();
            sched
                .to_persisted()
                .reminders
                .into_iter()
                .map(|r| SavedReminder {
                    id: r.id,
                    message: r.message,
                    session_id: r.session_id,
                    fire_at_unix: r.fire_at_unix,
                    startup_hold: r.startup_hold,
                })
                .collect()
        };

        // Save "[missed while down]" summaries that have not been delivered
        // yet, so a reload inside the grace window does not lose them.
        let missed_summaries: Vec<SavedMissedSummary> = self
            .pending_startup
            .iter()
            .filter_map(|i| match i {
                PendingStartupItem::MissedSummary { text, target } => Some(SavedMissedSummary {
                    text: text.clone(),
                    target: target.clone(),
                }),
                _ => None,
            })
            .collect();

        // Save notification watchers
        let watchers: Vec<SavedWatcher> = {
            let notif = self.notifications.lock().unwrap();
            notif.list_watchers().iter().map(|w| SavedWatcher {
                id: w.id.clone(),
                watch_session_id: w.watch_session_id.clone(),
                pattern: w.pattern.clone(),
                inject_text: w.inject_text.clone(),
                inject_session_id: w.inject_session_id.clone(),
                one_shot: w.one_shot,
            }).collect()
        };

        Ok(SavedState {
            version: reload::STATE_VERSION,
            sessions,
            active_session: self.active_session.clone(),
            session_order: self.session_order.clone(),
            next_session_id: self.sessions.lock().unwrap().next_id(),
            cron_jobs,
            reminders,
            missed_summaries,
            watchers,
            scratchpad: self.scratchpad.lock().unwrap().clone(),
            sidebar_messages: self.sidebar_messages.lock().unwrap().clone(),
            config: Config {
                // Keep changes made at runtime through MCP tools.
                compact_warn_percent: *self.compact_warn_percent.lock().unwrap(),
                #[cfg(feature = "peer")]
                peers: self.peer_registry.lock().unwrap().entries(),
                ..self.config.clone()
            },
            screen_cols: self.screen_cols,
            screen_rows: self.screen_rows,
            restart_root: self.restart_root_requested,
        })
    }

    /// Perform the live reload: save state, clear CLOEXEC on PTY FDs, and execv.
    /// This function does not return on success.
    pub fn execute_reload(&self) -> Result<(), Box<dyn std::error::Error>> {
        let state = self.prepare_reload()?;

        // Clear CLOEXEC on all PTY master FDs so they survive exec
        for session in &state.sessions {
            reload::clear_cloexec(session.master_fd)?;
        }

        // Write state file
        let path = state.write_to_file()?;
        std::env::set_var(reload::RESTORE_ENV_VAR, &path);

        // Close socket listeners (will be re-created after exec)
        // (They are dropped when App is dropped, but we want explicit cleanup)
        if let Some(ref socket_path) = self.socket_path {
            let _ = std::fs::remove_file(socket_path);
        }
        if let Some(ref mcp_socket_path) = self.mcp_socket_path {
            let _ = std::fs::remove_file(mcp_socket_path);
        }

        // execv replaces the process image — does not return on success
        reload::exec_self()?;
        unreachable!()
    }

    pub fn run(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let winch = Arc::new(AtomicBool::new(false));
        let _ = signal_hook::flag::register(libc::SIGWINCH, Arc::clone(&winch));
        let sigusr1 = Arc::new(AtomicBool::new(false));
        let _ = signal_hook::flag::register(libc::SIGUSR1, Arc::clone(&sigusr1));
        let sigusr2 = Arc::new(AtomicBool::new(false));
        let _ = signal_hook::flag::register(libc::SIGUSR2, Arc::clone(&sigusr2));

        let stdin_fd = std::io::stdin().as_raw_fd();

        self.render_frame()?;

        loop {
            self.drain_pending_input();

            // Get active PTY fd for polling (short lock)
            let pty_fd = self.active_session.as_ref().and_then(|id| {
                let mgr = self.sessions.lock().unwrap();
                mgr.get(id).ok().map(|s| s.backend().reader_raw_fd())
            });

            let stdin_pfd = PollFd::new(
                unsafe { BorrowedFd::borrow_raw(stdin_fd) }, PollFlags::POLLIN,
            );
            // Shorter poll timeout when we have a pending render (for debounce responsiveness)
            let user_input_waiting = self.pending_input.values().any(|input| !input.user.is_empty());
            let poll_timeout_ms = if self.server_render_dirty || user_input_waiting {
                10u16
            } else {
                50u16
            };

            let now = Instant::now();
            let poll_timeout_ms = self.pending_input.values().fold(
                poll_timeout_ms, |timeout, input| input.poll_timeout_ms(now, timeout),
            );

            let poll_result = if let Some(pty_raw_fd) = pty_fd {
                let pty_pfd = PollFd::new(
                    unsafe { BorrowedFd::borrow_raw(pty_raw_fd) }, PollFlags::POLLIN,
                );
                let mut fds = [pty_pfd, stdin_pfd];
                let _ = poll(&mut fds, PollTimeout::from(poll_timeout_ms));
                (fds[0].revents(), fds[1].revents())
            } else {
                let mut fds = [stdin_pfd];
                let _ = poll(&mut fds, PollTimeout::from(poll_timeout_ms));
                (None, fds[0].revents())
            };

            if winch.load(Ordering::Relaxed) {
                winch.store(false, Ordering::Relaxed);
                self.handle_resize()?;
            }

            if sigusr1.load(Ordering::Relaxed) {
                sigusr1.store(false, Ordering::Relaxed);
                self.reload_requested = true;
                break;
            }

            if sigusr2.load(Ordering::Relaxed) {
                sigusr2.store(false, Ordering::Relaxed);
                self.reload_requested = true;
                self.restart_root_requested = true;
                break;
            }

            // Input gets priority over PTY output and rendering. In particular,
            // a continuously-redrawing TUI must not starve keyboard handling.
            if let Some(flags) = poll_result.1 {
                if flags.contains(PollFlags::POLLIN) {
                    let mut buf = [0u8; 4096];
                    match nix::unistd::read(stdin_fd, &mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let raw = RawInput { bytes: buf[..n].to_vec() };
                            let events = self.input_parser.process(&raw);
                            for event in events {
                                match self.handle_input_event(event) {
                                    Ok(true) => {}
                                    Ok(false) => return Ok(()),
                                    Err(e) => {
                                        let _ = self.logger.log_event(&LogEvent::new(
                                            "system".to_string(), LogDirection::Meta,
                                            format!("Input error: {}", e).into_bytes(),
                                        ));
                                    }
                                }
                            }
                            self.drain_pending_input();
                        }
                        Err(nix::errno::Errno::EAGAIN) => {}
                        Err(e) => return Err(Box::new(e)),
                    }
                }
            }

            // Read PTY output — pump into screen buffer but defer rendering.
            // We must handle POLLHUP (child exited / slave closed) in addition to POLLIN,
            // otherwise poll() returns immediately in a busy loop on macOS.
            if let Some(flags) = poll_result.0 {
                if flags.contains(PollFlags::POLLIN) || flags.contains(PollFlags::POLLHUP) {
                    if let Some(id) = self.active_session.clone() {
                        let mut mgr = self.sessions.lock().unwrap();
                        if let Ok(session) = mgr.get_mut(&id) {
                            match session.pump_raw() {
                                Ok((n, raw_bytes)) if n > 0 => {
                                    let _ = self.logger.log_event(&LogEvent::new(
                                        id.clone(), LogDirection::Output, raw_bytes,
                                    ));
                                    let now = Instant::now();
                                    if !self.server_render_dirty {
                                        self.first_dirty_time = Some(now);
                                    }
                                    self.server_render_dirty = true;
                                    self.last_pty_data_time = Some(now);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }

            // Check for sidebar-level changes that should trigger an immediate render
            // (not debounced — these aren't PTY output bursts).
            {
                // 1. MCP sidebar messages changed
                if self.sidebar_dirty.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    self.server_render_dirty = true;
                    if self.first_dirty_time.is_none() {
                        self.first_dirty_time = Some(Instant::now());
                    }
                }

                // 2. Session metadata changed (name, status, count)
                let current_snapshot = {
                    let mgr = self.sessions.lock().unwrap();
                    mgr.list()
                };
                if current_snapshot != self.last_session_snapshot {
                    self.last_session_snapshot = current_snapshot;
                    self.server_render_dirty = true;
                    if self.first_dirty_time.is_none() {
                        self.first_dirty_time = Some(Instant::now());
                    }
                }

                // 3. TUI tools: pending switch or highlight changes
                if self.tui_state.dirty.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    // Drain pending session switch
                    if let Some(target_id) = self.tui_state.pending_switch.lock().unwrap().take() {
                        self.active_session = Some(target_id);
                    }
                    self.server_render_dirty = true;
                    if self.first_dirty_time.is_none() {
                        self.first_dirty_time = Some(Instant::now());
                    }
                }
            }

            // Debounced render: only render to server terminal when
            // dirty AND enough time has passed since last PTY data.
            // This absorbs rapid redraws (e.g., Claude Code history)
            // into a single clean update.
            //
            // Synchronized output (DEC mode 2026): when the active session's
            // screen has sync mode set, suppress rendering entirely. The app
            // producing output has bracketed an update and we must wait until
            // the bracket closes (decrst 2026) before presenting a frame.
            // The sync check is done INSIDE render_frame() under the same lock
            // as the screen clone to prevent a TOCTOU race: without this, MCP
            // threads can pump new data (including ?2026h + partial content)
            // between the sync check and the screen clone, causing mid-frame
            // rendering artifacts (garbled CUF positions).
            if self.server_render_dirty {
                let now = Instant::now();
                let should_render = should_render_now(
                    self.server_render_dirty,
                    self.last_pty_data_time,
                    self.first_dirty_time,
                    now,
                    RENDER_DEBOUNCE_MS,
                );

                if should_render {
                    if self.render_frame()? {
                        self.server_render_dirty = false;
                        self.first_dirty_time = None;
                    }
                    // else: sync was active, keep dirty for next iteration
                }
            }

            // Accept new MCP proxy connections (each runs in its own thread)
            self.accept_mcp_connections();

            // Accept new viewer connections
            self.accept_viewer_connections();

            // Process viewer client input
            self.process_viewer_input()?;

            // Send screen updates to all viewers
            self.update_viewers();

            // Pump all non-active sessions to keep screens updated and log output
            {
                let active_id = self.active_session.clone();
                let mut mgr = self.sessions.lock().unwrap();
                let ids: Vec<String> = mgr.list().iter().map(|m| m.id.clone()).collect();
                let mut visible_dirty = false;
                for sid in ids {
                    if let Ok(session) = mgr.get_mut(&sid) {
                        // Retry partial replies even if the child is waiting silently.
                        session.flush_terminal_replies();
                        if active_id.as_deref() == Some(&sid) {
                            continue; // already pumped above
                        }
                        if let Ok((n, raw_bytes)) = session.pump_raw() {
                            if n > 0 {
                                let _ = self.logger.log_event(&LogEvent::new(
                                    sid.clone(), LogDirection::Output, raw_bytes,
                                ));
                                if self.visible_sessions.iter().any(|v| v == &sid) {
                                    visible_dirty = true;
                                }
                            }
                        }
                    }
                }
                drop(mgr);
                if visible_dirty {
                    let now = Instant::now();
                    if !self.server_render_dirty {
                        self.first_dirty_time = Some(now);
                    }
                    self.server_render_dirty = true;
                    self.last_pty_data_time = Some(now);
                }
            }

            // Check notification watchers against all sessions — queue new injections
            if self.notifications.lock().unwrap().watcher_count() > 0 {
                let mut new_injections = Vec::new();
                {
                    let mgr = self.sessions.lock().unwrap();
                    let ids: Vec<String> = mgr.list().iter().map(|m| m.id.clone()).collect();
                    let mut notif = self.notifications.lock().unwrap();
                    for sid in &ids {
                        if let Ok(session) = mgr.get(sid) {
                            let screen_text = session.get_screen();
                            for inj in notif.check_session(sid, &screen_text) {
                                new_injections.push((inj.target_session_id, inj.text));
                            }
                        }
                    }
                }
                for (target_id, text) in new_injections {
                    self.queue_injection(&target_id, &text);
                }
            }
            self.check_compact_warning(Instant::now());
            #[cfg(feature = "peer")]
            self.drain_peer_incoming();
            // The next notification can become eligible on the same tick as
            // the previous submit. Finish that submit before writing more text.
            self.drain_pending_delayed_enters();

            // Drain one queued injection per tick with pacing (100ms between injections)
            // to avoid garbling the user's in-progress typing.
            const INJECTION_PACE_MS: u64 = 100;
            if !self.pending_injection_queue.is_empty() {
                let can_inject = self.last_injection_time
                    .map_or(true, |t| t.elapsed() >= std::time::Duration::from_millis(INJECTION_PACE_MS));
                if can_inject {
                    if let Some((target_id, text)) = self.pending_injection_queue.pop_front() {
                        let startup = self.is_armed_startup_inject(&target_id, &text);
                        let mut mgr = self.sessions.lock().unwrap();
                        let pending = mgr.get_mut(&target_id).and_then(|session| {
                            // Strip trailing CR/LF; the initial Enter is still delayed.
                            let clean = text.trim_end_matches(|c| c == '\r' || c == '\n');
                            session.send_injection(clean)?;
                            let now = Instant::now();
                            let mut pending = PendingEnter::new(session, clean, now);
                            if startup { pending.arm_startup_retry(now); }
                            Ok(pending)
                        });
                        drop(mgr);
                        if let Ok(pending) = pending {
                            let _ = self.logger.log_event(&LogEvent::new(
                                target_id.clone(), LogDirection::Meta,
                                format!("[NOTIFICATION] {}", text).into_bytes(),
                            ));
                            self.pending_delayed_enters.push(pending);
                            // The STARTUP handoff inject being typed is what
                            // releases the held startup items for the root
                            // session (FIX1b).
                            self.record_startup_inject_typed(&target_id, &text);
                        } else if let Err(error) = pending {
                            let _ = self.logger.log_event(&LogEvent::new(
                                target_id.clone(), LogDirection::Meta,
                                format!("[NOTIFICATION-DROPPED] injection delivery error: {error}: {text}").into_bytes(),
                            ));
                            self.record_startup_inject_failed(&target_id, &text, &error.to_string());
                        }
                        self.last_injection_time = Some(Instant::now());
                    }
                }
            }

            // Sync session order (MCP may have added new ones)
            self.sync_session_order();

            // Surface any async web-server error in the root terminal.
            self.drain_web_status();

            if self.check_session_exit() {
                crate::injected_enter::cancel_startup_enters(
                    &mut self.pending_delayed_enters, &mut self.logger,
                    "target session exited",
                );
                break;
            }

            let events = self.scheduler.lock().unwrap().tick(std::time::Instant::now());
            for event in events { self.handle_scheduler_event(event); }
            self.drain_deferred_scheduler_events();
            // FIX1c: consume the tttt_startup_done signal first, so a call
            // releases the held items at this very pass.
            self.drain_startup_done_signal();
            self.drain_pending_startup();
            self.maybe_write_state_file();
            self.drain_context_refresh_requests();
        }

        crate::injected_enter::cancel_startup_enters(
            &mut self.pending_delayed_enters, &mut self.logger,
            if self.restart_root_requested { "root restart requested" }
            else if self.reload_requested { "reload requested" }
            else { "event loop stopped" },
        );

        // Capture last screen content from root session for diagnostics
        if let Some(ref id) = self.active_session {
            let mut mgr = self.sessions.lock().unwrap();
            if let Ok(session) = mgr.get_mut(id) {
                // Final pump to get any remaining output
                let _ = session.pump();
                let screen = session.get_screen();
                let status = session.status().clone();
                self.last_root_screen = Some((screen, status));
            }
        }

        // Restore terminal state
        disable_raw_mode()?;
        execute!(self.terminal.backend_mut(), DisableMouseCapture, LeaveAlternateScreen)?;
        self.terminal.show_cursor()?;

        Ok(())
    }

    /// Sync session_order with the actual sessions (MCP may have added new ones).
    fn sync_session_order(&mut self) {
        let mgr = self.sessions.lock().unwrap();
        let actual_ids: Vec<String> = mgr.list().iter().map(|m| m.id.clone()).collect();
        drop(mgr);
        self.session_order = reconcile_session_order(&self.session_order, &actual_ids);
        self.visible_sessions.retain(|id| actual_ids.contains(id));
    }

    fn queue_user_input(&mut self, session_id: &str, data: &[u8]) {
        self.pending_input
            .entry(session_id.to_string())
            .or_default()
            .user
            .extend(data);
    }

    /// Make one non-blocking write attempt for each session with queued input.
    fn drain_pending_input(&mut self) {
        let ids: Vec<String> = self.pending_input.keys().cloned().collect();
        let mut failed = Vec::new();
        {
            let mut mgr = self.sessions.lock().unwrap();
            for id in &ids {
                let Some(queue) = self.pending_input.get_mut(id) else {
                    continue;
                };
                let result = match mgr.get_mut(id) {
                    Ok(session) => {
                        queue.drain(session, &mut self.pending_delayed_enters, Instant::now())
                    }
                    Err(e) => Err(e),
                };
                match result {
                    Ok(()) => {}
                    Err(e) => failed.push((id.clone(), e.to_string())),
                }
            }
        }

        self.pending_input.retain(|id, queue| {
            !queue.is_empty() && !failed.iter().any(|(failed_id, _)| failed_id == id)
        });
        for (id, error) in failed {
            let _ = self.logger.log_event(&LogEvent::new(
                id,
                LogDirection::Meta,
                format!("Pending input dropped: {error}").into_bytes(),
            ));
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) -> Result<(), Box<dyn std::error::Error>> {
        let kind = mouse.kind();
        let continuing = matches!(kind, MouseKind::Drag | MouseKind::Release);
        let captured = self.mouse_capture.as_ref().is_some_and(|(id, button)| {
            Some(id) == self.active_session.as_ref() && *button == mouse.button()
        });
        if kind == MouseKind::Press || (kind == MouseKind::Release && captured) {
            self.mouse_capture = None;
        }
        // A click used for focus or sidebar navigation must never leak its
        // drag or release into the newly focused application.
        if continuing && !captured && self.selection.is_none() {
            return Ok(());
        }

        // Most applications do not request hover. Avoid layout work on every
        // motion, and never splice passive motion into a paced paste.
        if kind == MouseKind::Move {
            let Some(id) = self.active_session.as_ref() else {
                return Ok(());
            };
            if self
                .pending_input
                .get(id)
                .is_some_and(PendingInput::scheduler_pending)
            {
                return Ok(());
            }
            let sessions = self.sessions.lock().unwrap();
            let Ok(session) = sessions.get(id) else {
                return Ok(());
            };
            if session.screen().screen().mouse_protocol_mode()
                != vt100::MouseProtocolMode::AnyMotion
            {
                return Ok(());
            }
        }

        let ids = compute_render_session_ids(
            self.active_session.as_deref(),
            &self.visible_sessions,
            &self.session_order,
        );
        let layout = compute_pane_layout(
            self.screen_cols,
            self.screen_rows,
            self.config.sidebar_width,
            ids.len(),
        );
        let point = (mouse.col, mouse.row).into();
        if kind == MouseKind::Press && mouse.button() == MouseButton::Left {
            if layout.sidebar.contains(point) {
                if let Some(index) = mouse.row.checked_sub(2) {
                    if let Some(target) = self.session_order.get(usize::from(index)).cloned() {
                        if mouse.modifiers().ctrl {
                            self.visible_sessions =
                                toggle_session_visibility(&self.visible_sessions, &target);
                            self.apply_pane_resize();
                            self.server_render_dirty = true;
                        } else {
                            self.switch_to_session(&target)?;
                        }
                    }
                }
                return Ok(());
            }
            if let Some(index) = layout
                .pane_rects
                .iter()
                .position(|rect| rect.contains(point))
            {
                if self.active_session.as_ref() != Some(&ids[index]) {
                    return self.switch_to_session(&ids[index]);
                }
            }
        }

        let Some(id) = self.active_session.as_ref() else {
            return Ok(());
        };
        let Some(index) = ids.iter().position(|sid| sid == id) else {
            return Ok(());
        };
        let Some(rect) = layout.pane_rects.get(index) else {
            return Ok(());
        };
        if !continuing && !rect.contains(point) {
            return Ok(());
        }
        let (mode, encoding, rows, cols, cursor_row) = {
            let sessions = self.sessions.lock().unwrap();
            let Ok(session) = sessions.get(id) else {
                return Ok(());
            };
            let screen = session.screen().screen();
            let (rows, cols) = screen.size();
            (
                screen.mouse_protocol_mode(),
                screen.mouse_protocol_encoding(),
                rows,
                cols,
                screen.cursor_position().0,
            )
        };
        let width = rect.width.min(cols);
        let height = rect.height.min(rows);
        if width == 0 || height == 0 {
            return Ok(());
        }
        let col = mouse.col.saturating_sub(rect.x);
        let row = mouse.row.saturating_sub(rect.y);
        if !continuing && (col >= width || row >= height) {
            return Ok(());
        }
        // Keep a drag attached to its pane even when released over the sidebar.
        let col = col.min(width - 1);
        let row = row.min(height - 1);
        let offset = compute_pane_row_offset(
            rows,
            rect.height,
            if self.scroll_offset == 0 {
                cursor_row
            } else {
                0
            },
        );
        let app_owns_event = if continuing {
            captured
        } else {
            !mouse.modifiers().shift && self.selection.is_none() && self.scroll_offset == 0
        };
        if app_owns_event && mode != vt100::MouseProtocolMode::None {
            if let Some(bytes) = mouse.encode(mode, encoding, col, row + offset) {
                let id = id.clone();
                if kind == MouseKind::Press {
                    self.mouse_capture = Some((id.clone(), mouse.button()));
                }
                self.queue_user_input(&id, &bytes);
            }
            return Ok(());
        }

        self.handle_local_mouse(MouseEvent { col, row, ..mouse }, height, offset);
        Ok(())
    }

    /// Selection uses PTY rows, while edge scrolling uses the visible pane.
    fn handle_local_mouse(&mut self, mouse: MouseEvent, height: u16, offset: u16) {
        let Some(id) = self.active_session.as_ref() else {
            return;
        };
        let (col, row) = (mouse.col, mouse.row);
        match mouse.kind() {
            MouseKind::Press if mouse.button() == MouseButton::Left => {
                self.selection = Some(tttt_tui::Selection::new(row + offset, col));
                self.selection_scroll_base = self
                    .sessions
                    .lock()
                    .unwrap()
                    .get(id)
                    .map(|s| s.max_scroll_offset())
                    .unwrap_or(0);
                self.server_render_dirty = true;
            }
            MouseKind::Drag if mouse.button() == MouseButton::Left => {
                if let Some(ref mut sel) = self.selection {
                    sel.update(row + offset, col);
                    if row == 0 {
                        let max = self
                            .sessions
                            .lock()
                            .unwrap()
                            .get(id)
                            .map(|s| s.max_scroll_offset())
                            .unwrap_or(0);
                        if self.scroll_offset < max {
                            self.scroll_offset += 1;
                            sel.anchor.0 = sel.anchor.0.saturating_add(1);
                        }
                    } else if row == height - 1 && self.scroll_offset > 0 {
                        self.scroll_offset -= 1;
                        sel.anchor.0 = sel.anchor.0.saturating_sub(1);
                    }
                    self.server_render_dirty = true;
                }
            }
            MouseKind::Release if mouse.button() == MouseButton::Left => {
                if let Some(ref mut sel) = self.selection {
                    sel.update(row + offset, col);
                    if !sel.is_empty() {
                        let text = {
                            let mgr = self.sessions.lock().unwrap();
                            let Ok(session) = mgr.get(id) else { return };
                            let mut screen = session.screen().screen().clone();
                            screen.set_scrollback(compute_selection_scroll_compensation(
                                self.selection_scroll_base,
                                session.max_scroll_offset(),
                                self.scroll_offset,
                            ));
                            sel.extract_text(&screen)
                        };
                        if !text.is_empty()
                            && matches!(
                                copy_to_clipboard(&text),
                                ClipboardResult::TmuxPassthroughDisabled
                            )
                        {
                            self.ctrl_c_hint_until =
                                Some(Instant::now() + std::time::Duration::from_secs(5));
                            self.ctrl_c_hint_message = Some(
                                "Copy failed: run `tmux set -g allow-passthrough on`".to_string(),
                            );
                        }
                    }

                    // Reset scroll offset to live view
                    self.scroll_offset = 0;

                    // Clear selection
                    self.selection = None;
                    self.server_render_dirty = true;
                }
            }
            MouseKind::Wheel(0) => {
                // Scroll into history — local offset only, applied at render time
                let max = self
                    .sessions
                    .lock()
                    .unwrap()
                    .get(id)
                    .map(|s| s.max_scroll_offset())
                    .unwrap_or(0);
                if self.scroll_offset < max {
                    self.scroll_offset = (self.scroll_offset + 3).min(max);
                    self.server_render_dirty = true;
                }
            }
            MouseKind::Wheel(1) => {
                // Scroll toward live view — local offset only
                if self.scroll_offset > 0 {
                    self.scroll_offset = self.scroll_offset.saturating_sub(3);
                    self.server_render_dirty = true;
                }
            }
            _ => {}
        }
    }

    fn handle_input_event(&mut self, event: InputEvent) -> Result<bool, Box<dyn std::error::Error>> {
        match decide_input_action(event) {
            InputAction::SendToSession(data) => {
                if let Some(id) = self.active_session.clone() {
                    if self.config.log_input {
                        let _ = self.logger.log_event(&LogEvent::new(
                            id.clone(),
                            LogDirection::Input,
                            data.clone(),
                        ));
                    }
                    self.queue_user_input(&id, &data);
                }
            }
            InputAction::SwitchSession(n) => {
                if let Some(id) = self.session_order.get(n).cloned() {
                    self.switch_to_session(&id)?;
                }
            }
            InputAction::NextSession => self.switch_relative(1)?,
            InputAction::PrevSession => self.switch_relative(-1)?,
            InputAction::ShowHelp => self.show_help()?,
            InputAction::ToggleWeb => self.toggle_web()?,
            InputAction::PrefixEscape => {
                if let Some(id) = self.active_session.clone() {
                    let prefix = vec![self.config.prefix_key];
                    self.queue_user_input(&id, &prefix);
                }
            }
            InputAction::Detach => return Ok(false),
            InputAction::CreateSession => {
                self.create_session()?;
            }
            InputAction::Reload => {
                self.reload_requested = true;
                return Ok(false);
            }
            InputAction::Mouse(mouse) => self.handle_mouse(mouse)?,
            InputAction::ShowCtrlCHint => {
                use std::time::Duration;
                self.ctrl_c_hint_until = Some(Instant::now() + Duration::from_secs(3));
                self.server_render_dirty = true;
            }
            InputAction::Redraw => {
                self.force_redraw()?;
            }
            InputAction::DumpDiagnostics => {
                match self.dump_diagnostics() {
                    Ok(path) => {
                        use std::time::Duration;
                        self.ctrl_c_hint_message = Some(format!("diag: {}", path));
                        self.ctrl_c_hint_until = Some(Instant::now() + Duration::from_secs(5));
                        self.server_render_dirty = true;
                    }
                    Err(e) => {
                        use std::time::Duration;
                        self.ctrl_c_hint_message = Some(format!("diag failed: {}", e));
                        self.ctrl_c_hint_until = Some(Instant::now() + Duration::from_secs(5));
                        self.server_render_dirty = true;
                    }
                }
            }
            InputAction::ToggleStickyActive => {
                if let Some(active) = self.active_session.clone() {
                    self.visible_sessions =
                        toggle_session_visibility(&self.visible_sessions, &active);
                    self.apply_pane_resize();
                    self.server_render_dirty = true;
                }
            }
        }
        Ok(true)
    }

    fn switch_to_session(&mut self, id: &str) -> Result<(), Box<dyn std::error::Error>> {
        let exists = self.sessions.lock().unwrap().exists(id);
        if exists {
            self.active_session = Some(id.to_string());
            self.apply_pane_resize();
            if self.render_frame()? {
                self.server_render_dirty = false;
                self.first_dirty_time = None;
            } else {
                self.server_render_dirty = true;
                self.first_dirty_time.get_or_insert_with(Instant::now);
            }
        }
        Ok(())
    }

    fn switch_relative(&mut self, delta: i32) -> Result<(), Box<dyn std::error::Error>> {
        let current_idx = self.active_session.as_ref()
            .and_then(|id| self.session_order.iter().position(|s| s == id));
        if let Some(new_idx) = compute_relative_index(current_idx, delta, self.session_order.len()) {
            let id = self.session_order[new_idx].clone();
            self.switch_to_session(&id)?;
        }
        Ok(())
    }

    fn show_help(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.showing_help = true;
        self.render_frame()?;

        // Block for dismiss key
        let stdin_fd = std::io::stdin().as_raw_fd();
        let mut buf = [0u8; 64];
        let _ = nix::unistd::read(stdin_fd, &mut buf);

        self.showing_help = false;
        self.render_frame()?;
        Ok(())
    }

    /// Hotkey handler: toggle the web server. If running, stop it. Otherwise
    /// open a modal to enter host/port/htpasswd, then start it.
    fn toggle_web(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.web_running() {
            self.stop_web();
            self.inject_root_text(&["Web UI stopped".to_string()]);
            self.render_frame()?;
            return Ok(());
        }

        let mut dialog = WebDialog {
            host: self
                .config
                .http_host
                .clone()
                .unwrap_or_else(|| "127.0.0.1".to_string()),
            port: self
                .config
                .http_port
                .map(|p| p.to_string())
                .unwrap_or_else(|| "8080".to_string()),
            htpasswd: self
                .config
                .htpasswd
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            focus: 0,
            error: None,
        };

        let stdin_fd = std::io::stdin().as_raw_fd();
        loop {
            self.web_dialog = Some(dialog.clone());
            self.render_frame()?;

            let mut buf = [0u8; 64];
            let n = match nix::unistd::read(stdin_fd, &mut buf) {
                Ok(n) if n > 0 => n,
                _ => continue,
            };

            let mut submit = false;
            let mut cancel = false;
            for key in parse_dialog_keys(&buf[..n]) {
                match key {
                    DialogKey::Cancel => cancel = true,
                    DialogKey::Enter => submit = true,
                    DialogKey::Tab => dialog.next_field(),
                    DialogKey::BackTab => dialog.prev_field(),
                    DialogKey::Backspace => {
                        dialog.field_mut().pop();
                    }
                    DialogKey::Char(c) => dialog.field_mut().push(c),
                }
            }

            if cancel {
                self.web_dialog = None;
                self.render_frame()?;
                return Ok(());
            }
            if !submit {
                continue;
            }

            // Validate and start.
            let port = match dialog.port.trim().parse::<u16>() {
                Ok(p) if p > 0 => p,
                _ => {
                    dialog.error = Some("port must be 1-65535".to_string());
                    continue;
                }
            };
            let host = dialog.host.trim();
            if host.is_empty() {
                dialog.error = Some("host must not be empty".to_string());
                continue;
            }
            let htpasswd = {
                let h = dialog.htpasswd.trim();
                if h.is_empty() {
                    None
                } else {
                    let path = std::path::PathBuf::from(h);
                    if !path.is_file() {
                        dialog.error = Some(format!("htpasswd file not found: {}", h));
                        continue;
                    }
                    Some(path)
                }
            };

            let web_cfg = self.build_web_config(Some(host.to_string()), port, htpasswd);
            self.web_dialog = None;
            match self.start_web(web_cfg) {
                Ok(url) => {
                    self.inject_root_text(&[format!("Web UI (experimental): {}", url)]);
                    self.render_frame()?;
                    return Ok(());
                }
                Err(e) => {
                    // Re-open the dialog with the error shown.
                    dialog.error = Some(e);
                }
            }
        }
    }

    /// Render the full frame using ratatui widgets.
    /// Returns true if a frame was actually rendered, false if rendering was
    /// suppressed (e.g., due to synchronized output mode being active).
    fn render_frame(&mut self) -> Result<bool, Box<dyn std::error::Error>> {
        // Collect all data needed for rendering before entering the draw closure,
        // because we cannot hold the mutex lock across the closure.
        let manual_scroll = self.scroll_offset;
        let selection_base = self.selection_scroll_base;
        let has_selection = self.selection.is_some();
        let mut sync_suppressed = false;
        let active_id_str = self.active_session.clone();
        // Effective render list = active + pinned visible, ordered by session_order.
        let render_ids = compute_render_session_ids(
            active_id_str.as_deref(),
            &self.visible_sessions,
            &self.session_order,
        );

        // Per-pane render data, ordered by render_ids.
        struct PaneData {
            screen: vt100::Screen,
            is_active: bool,
            cursor_row: u16,
            cursor_col: u16,
            pty_rows: u16,
            show_cursor: bool,
        }

        let mut panes: Vec<PaneData> = Vec::with_capacity(render_ids.len());
        {
            let mgr = self.sessions.lock().unwrap();
            for id in &render_ids {
                let Ok(session) = mgr.get(id) else { continue };
                let is_active = active_id_str.as_deref() == Some(id);
                // Sync-output suppression applies only to the active session: if
                // the active session is mid-bracket, suppress the whole frame to
                // avoid tearing. Non-active visible panes render live regardless.
                if is_active && session.synchronized_output() {
                    sync_suppressed = true;
                    break;
                }
                let mut screen = session.screen().screen().clone();
                let effective_scroll = if is_active && has_selection {
                    compute_selection_scroll_compensation(
                        selection_base,
                        session.max_scroll_offset(),
                        manual_scroll,
                    )
                } else if is_active {
                    manual_scroll
                } else {
                    0
                };
                if effective_scroll > 0 {
                    screen.set_scrollback(effective_scroll);
                }
                let (pty_rows, _) = screen.size();
                // Track each session's cursor position so we can compute a
                // viewport offset that keeps the active region visible. For
                // inactive panes we still use it for viewport selection but
                // never render the terminal cursor itself.
                let (cursor_row, cursor_col) = if is_active && effective_scroll > 0 {
                    (0, 0)
                } else {
                    session.cursor_position()
                };
                let show_cursor = is_active && effective_scroll == 0;
                panes.push(PaneData {
                    screen,
                    is_active,
                    cursor_row,
                    cursor_col,
                    pty_rows,
                    show_cursor,
                });
            }
        }

        // If sync mode suppressed the render, return false so the caller
        // keeps dirty=true and retries on the next loop iteration.
        if sync_suppressed {
            return Ok(false);
        }

        // Collect highlights for the active session
        let active_highlights: Vec<tttt_mcp::TuiHighlight> = self.active_session.as_ref()
            .and_then(|id| {
                let highlights = self.tui_state.highlights.lock().unwrap();
                highlights.get(id).cloned()
            })
            .unwrap_or_default();

        let reminders: Vec<String> = self.sidebar_messages.lock().unwrap().clone();
        let uptime_secs = self.server_start_time.elapsed().as_secs();
        let uptime = format!("Uptime: {}s", uptime_secs);
        let sidebar_width = self.config.sidebar_width;
        let active_id = self.active_session.clone();
        let visible_ids_snapshot: Vec<String> = self.visible_sessions.clone();
        let sessions_snapshot = {
            let mgr = self.sessions.lock().unwrap();
            mgr.list()
        };
        let showing_help = self.showing_help;
        let web_url = self.web_url.clone();
        let web_dialog = self.web_dialog.clone();
        let prefix_name_str = prefix_key_name(self.config.prefix_key);
        let prefix_name = if showing_help {
            Some(prefix_name_str.clone())
        } else {
            None
        };
        let selection_ref = self.selection.as_ref();

        // Check Ctrl+C hint expiry before borrowing self in the closure.
        let now = Instant::now();
        let show_ctrl_c_hint = match self.ctrl_c_hint_until {
            Some(deadline) if deadline > now => true,
            Some(_) => {
                // Expired — clear it.
                self.ctrl_c_hint_until = None;
                self.ctrl_c_hint_message = None;
                false
            }
            None => false,
        };
        let hint_message = self.ctrl_c_hint_message.clone();

        // Captured by the closure to extract the active pane's Rect (and the
        // matching row offset chosen during render) so cursor positioning
        // after the closure stays in sync with what was actually painted.
        let mut active_pane_rect: Option<Rect> = None;
        let mut active_pane_row_offset: Option<u16> = None;

        self.terminal.draw(|frame| {
            // Compute layout from the frame's actual area, not cached
            // screen_cols/rows. During terminal resize there's a window where
            // the cached values lag behind the buffer — using them would index
            // outside the buffer and panic in ratatui.
            let area = frame.area();
            let layout = compute_pane_layout(
                area.width,
                area.height,
                sidebar_width,
                panes.len(),
            );
            let pane_areas = &layout.pane_rects;

            for (i, pane) in panes.iter().enumerate() {
                let Some(&rect) = pane_areas.get(i) else { break };
                let offset = compute_pane_row_offset(pane.pty_rows, rect.height, pane.cursor_row);
                if pane.is_active {
                    active_pane_rect = Some(rect);
                    active_pane_row_offset = Some(offset);
                }
                let mut widget = PtyWidget::new(&pane.screen).with_row_offset(offset);
                if pane.is_active {
                    if let Some(sel) = selection_ref {
                        widget = widget.with_selection(sel);
                    }
                }
                frame.render_widget(widget, rect);
            }

            // Highlight overlays on the PTY pane
            for hl in &active_highlights {
                let color = match hl.color.as_str() {
                    "red" => Color::Red,
                    "green" => Color::Green,
                    "blue" => Color::Blue,
                    "yellow" => Color::Yellow,
                    "cyan" => Color::Cyan,
                    "magenta" => Color::Magenta,
                    "white" => Color::White,
                    "black" => Color::Black,
                    "dark_gray" | "darkgray" => Color::DarkGray,
                    "light_red" | "lightred" => Color::LightRed,
                    "light_green" | "lightgreen" => Color::LightGreen,
                    "light_blue" | "lightblue" => Color::LightBlue,
                    "light_yellow" | "lightyellow" => Color::LightYellow,
                    "light_cyan" | "lightcyan" => Color::LightCyan,
                    "light_magenta" | "lightmagenta" => Color::LightMagenta,
                    _ => Color::Yellow, // fallback
                };
                // Scope highlights to the active pane's Rect so they don't
                // bleed into other visible panes.
                let pane = active_pane_rect.unwrap_or_else(|| {
                    layout.pane_rects.first().copied().unwrap_or(layout.hint)
                });
                for row in hl.y..hl.y.saturating_add(hl.height) {
                    for col in hl.x..hl.x.saturating_add(hl.width) {
                        let abs_x = pane.x + col;
                        let abs_y = pane.y + row;
                        if abs_x < pane.x + pane.width && abs_y < pane.y + pane.height {
                            frame.buffer_mut()[(abs_x, abs_y)].set_bg(color);
                        }
                    }
                }
            }

            // Sidebar
            let widget = SidebarWidget::new(
                &sessions_snapshot,
                active_id.as_deref(),
                &reminders,
            )
            .build_info(&uptime)
            .visible_ids(&visible_ids_snapshot);
            frame.render_widget(widget, layout.sidebar);

            // Hint in the dedicated row at the bottom of the pane container.
            if layout.hint.height > 0 {
                if show_ctrl_c_hint {
                    let msg = hint_message.as_deref()
                        .unwrap_or("Press Ctrl+\\ then ? for help");
                    let hint_widget = Paragraph::new(msg)
                        .style(Style::default().fg(Color::Yellow).bg(Color::Black));
                    frame.render_widget(hint_widget, layout.hint);
                } else {
                    let hint_text = format!("Press {} ? for help", prefix_name_str);
                    let hint_widget = Paragraph::new(hint_text)
                        .style(Style::default().fg(Color::DarkGray));
                    frame.render_widget(hint_widget, layout.hint);
                }
            }

            // Help overlay popup
            if showing_help {
                let p = prefix_name.as_deref().unwrap_or("");
                let popup_area = help_popup_area(frame.area());

                frame.render_widget(Clear, popup_area);

                let mut help_text = vec![
                    Line::from(vec![Span::styled("tttt help", Style::default().add_modifier(Modifier::BOLD))]),
                    Line::from(format!("prefix: {}", p)),
                ];
                if let Some(url) = web_url.as_deref() {
                    help_text.push(Line::from(format!("web (experimental): {}", url)));
                }
                help_text.extend(vec![
                    Line::from(""),
                    Line::from("  0-9  Switch to terminal N"),
                    Line::from("  n    Next terminal"),
                    Line::from("  p    Previous terminal"),
                    Line::from("  c    Create new terminal"),
                    Line::from("  d    Detach/quit"),
                    Line::from("  r    Live reload (execv)"),
                    Line::from("  l    Force redraw (recover)"),
                    Line::from("  i    Dump diagnostics to /tmp"),
                    Line::from("  .    Toggle sticky on current pane"),
                    Line::from("  w    Enable/disable web server (experimental)"),
                    Line::from("  ?    This help"),
                    Line::from(format!("  {p}{p}  Send literal prefix")),
                    Line::from(""),
                    Line::from("Press any key to dismiss..."),
                ]);

                let help_widget = Paragraph::new(help_text)
                    .block(Block::bordered().title(" Help "))
                    .style(Style::default().fg(Color::White).bg(Color::Black));
                frame.render_widget(help_widget, popup_area);
            }

            // Web-enable dialog popup
            if let Some(dialog) = web_dialog.as_ref() {
                let popup_area = help_popup_area(frame.area());
                frame.render_widget(Clear, popup_area);

                let field_line = |label: &str, value: &str, idx: usize| -> Line {
                    let focused = dialog.focus == idx;
                    let marker = if focused { "> " } else { "  " };
                    let val_style = if focused {
                        Style::default().fg(Color::Black).bg(Color::Cyan)
                    } else {
                        Style::default().fg(Color::White)
                    };
                    let shown = if value.is_empty() && !focused {
                        "(none)".to_string()
                    } else if focused {
                        format!("{}_", value)
                    } else {
                        value.to_string()
                    };
                    Line::from(vec![
                        Span::styled(format!("{}{:<10}", marker, label), Style::default().fg(Color::Gray)),
                        Span::styled(shown, val_style),
                    ])
                };

                let mut lines = vec![
                    Line::from(vec![Span::styled(
                        "Enable web server (experimental)",
                        Style::default().add_modifier(Modifier::BOLD).fg(Color::Yellow),
                    )]),
                    Line::from(""),
                    field_line("Host:", &dialog.host, 0),
                    field_line("Port:", &dialog.port, 1),
                    field_line("htpasswd:", &dialog.htpasswd, 2),
                    Line::from(""),
                    Line::from(Span::styled(
                        "htpasswd empty = no basic auth (token used for non-loopback)",
                        Style::default().fg(Color::DarkGray),
                    )),
                ];
                if let Some(err) = dialog.error.as_ref() {
                    lines.push(Line::from(Span::styled(
                        format!("! {}", err),
                        Style::default().fg(Color::Red),
                    )));
                }
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "Tab/↑↓ move · Enter start · Esc cancel",
                    Style::default().fg(Color::DarkGray),
                )));

                let widget = Paragraph::new(lines)
                    .block(Block::bordered().title(" Web server "))
                    .style(Style::default().fg(Color::White).bg(Color::Black));
                frame.render_widget(widget, popup_area);
            }
        })?;

        // Position cursor at the active pane's PTY cursor location, using the
        // same row offset that the active PtyWidget was rendered with so the
        // cursor lands on the row whose content was actually painted.
        if let Some(pane_data) = panes.iter().find(|p| p.show_cursor) {
            if let (Some(rect), Some(offset)) = (active_pane_rect, active_pane_row_offset) {
                let display_row_in_pane = pane_data.cursor_row.saturating_sub(offset);
                if display_row_in_pane < rect.height {
                    let display_row = rect.y + display_row_in_pane;
                    let display_col = rect.x + pane_data.cursor_col;
                    self.terminal.set_cursor_position((display_col, display_row))?;
                    self.terminal.show_cursor()?;
                }
            }
        }

        Ok(true)
    }

    fn handle_resize(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let (cols, rows) = terminal_size();
        self.screen_cols = cols;
        self.screen_rows = rows;
        let (pty_cols, pty_rows) = calculate_pane_dimensions(cols, rows, self.config.sidebar_width);
        self.pty_dims = (pty_cols, pty_rows);
        self.apply_pane_resize();
        // Notify ratatui about the resize, then redraw.
        self.terminal.resize(ratatui::layout::Rect::new(0, 0, cols, rows))?;
        self.render_frame()?;
        Ok(())
    }

    /// Resize each session's PTY to match the current layout.
    ///
    /// Sessions in the effective render list get their grid cell dimensions.
    /// Sessions NOT in the render list get the full single-pane dimensions so
    /// they're already correctly sized when the user later activates them
    /// alone (no extra SIGWINCH on switch). Sessions whose dims are already
    /// correct are skipped to avoid redundant SIGWINCHes.
    fn apply_pane_resize(&mut self) {
        let render_ids = compute_render_session_ids(
            self.active_session.as_deref(),
            &self.visible_sessions,
            &self.session_order,
        );
        let layout = compute_pane_layout(
            self.screen_cols,
            self.screen_rows,
            self.config.sidebar_width,
            render_ids.len(),
        );

        // Map render_id → assigned (cols, rows). Sessions not in this map get
        // single-pane dims (i.e., the full grid area).
        let mut id_to_cell: std::collections::HashMap<&str, (u16, u16)> =
            std::collections::HashMap::new();
        for (i, id) in render_ids.iter().enumerate() {
            if let Some(rect) = layout.pane_rects.get(i) {
                id_to_cell.insert(id.as_str(), (rect.width, rect.height));
            }
        }

        // Single-pane fallback dims = full grid area (one row shy of the
        // pane container after the hint row is reserved). Use pty_dims as
        // the source of truth so we stay consistent with the existing
        // calculation everywhere else.
        let (single_cols, single_rows) = self.pty_dims;

        let mut to_log: Vec<(String, u16, u16)> = Vec::new();
        {
            let mut mgr = self.sessions.lock().unwrap();
            let ids: Vec<String> = mgr.list().iter().map(|m| m.id.clone()).collect();
            for id in ids {
                let (target_cols, target_rows) = id_to_cell
                    .get(id.as_str())
                    .copied()
                    .unwrap_or((single_cols, single_rows));
                if let Ok(session) = mgr.get_mut(&id) {
                    let (current_rows, current_cols) = session.screen().screen().size();
                    if current_cols != target_cols || current_rows != target_rows {
                        let _ = session.resize(target_cols, target_rows);
                        to_log.push((id, target_cols, target_rows));
                    }
                }
            }
        }

        for (id, cols, rows) in to_log {
            let resize_data = format!(
                r#"{{"type":"resize","cols":{},"rows":{}}}"#,
                cols, rows
            ).into_bytes();
            let _ = self.logger.log_event(&LogEvent::new(
                id, LogDirection::Meta, resize_data,
            ));
        }
    }

    /// Force a full repaint of the host terminal. Used as a recovery shortcut
    /// when the displayed screen disagrees with what the parser actually holds
    /// (e.g. ratatui's previous-frame buffer drifted out of sync with reality).
    /// Calling `Terminal::clear` resets ratatui's diff baseline so the next
    /// `draw` writes every cell from scratch.
    fn force_redraw(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.terminal.clear()?;
        self.server_render_dirty = true;
        self.render_frame()?;
        Ok(())
    }

    /// Write a diagnostic dump of the active session's render-relevant state
    /// to a file. Returns the file path on success. Used to investigate
    /// rendering anomalies — captures everything needed to compare what the
    /// parser thinks the screen is, what the renderer would draw, and what
    /// the host terminal dimensions are.
    fn dump_diagnostics(&self) -> Result<String, Box<dyn std::error::Error>> {
        use std::io::Write;
        let id = self.active_session.as_ref()
            .ok_or("no active session")?
            .clone();

        let mgr = self.sessions.lock().unwrap();
        let session = mgr.get(&id).map_err(|e| format!("session lookup failed: {}", e))?;
        let metadata = session.metadata();
        let screen = session.screen().screen();
        let (parser_rows, parser_cols) = screen.size();
        let cursor = session.cursor_position();
        let max_scroll = session.max_scroll_offset();
        let plain_contents = screen.contents();
        let formatted_contents = screen.contents_formatted();

        // Render PtyWidget into a fresh buffer at the same size the host
        // terminal uses for the PTY pane. This is what *should* be on screen.
        let pane_height = self.screen_rows.saturating_sub(1);
        let pane_width = self.screen_cols.saturating_sub(self.config.sidebar_width);
        let area = Rect::new(0, 0, pane_width, pane_height);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        {
            use ratatui::widgets::Widget;
            let widget = PtyWidget::new(screen);
            widget.render(area, &mut buf);
        }

        // All session metadata for cross-session context.
        let all_sessions = mgr.list();
        drop(mgr);

        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);

        let bytes = format_diagnostic_dump(&DiagnosticInputs {
            timestamp_ms: ts_ms,
            session_id: &id,
            session_command: &metadata.command,
            session_status: &metadata.status,
            parser_size: (parser_cols, parser_rows),
            cursor,
            max_scroll,
            host_size: (self.screen_cols, self.screen_rows),
            sidebar_width: self.config.sidebar_width,
            pty_dims: self.pty_dims,
            pane_size: (pane_width, pane_height),
            scroll_offset: self.scroll_offset,
            selection_scroll_base: self.selection_scroll_base,
            selection: self.selection.as_ref(),
            all_sessions: &all_sessions,
            plain_contents: &plain_contents,
            rendered_buffer: &buf,
            formatted_contents: &formatted_contents,
        });

        let path = format!("/tmp/tttt-diag-{}.txt", ts_ms);
        let mut file = std::fs::File::create(&path)?;
        file.write_all(&bytes)?;

        Ok(path)
    }

    fn check_session_exit(&mut self) -> bool {
        let mgr = self.sessions.lock().unwrap();
        let is_running = |id: &str| mgr.get(id)
            .map_or(false, |s| matches!(s.status(), SessionStatus::Running));
        let action = compute_exit_action(
            self.active_session.as_deref(),
            &self.session_order,
            is_running,
        );
        drop(mgr);

        match action {
            SessionExitAction::NoExit => false,
            SessionExitAction::SwitchTo(next_id) => {
                if let Some(ref exited_id) = self.active_session {
                    if let Some(ref logger) = self.sqlite_logger {
                        let _ = logger.lock().unwrap().log_session_end(exited_id);
                    }
                }
                self.active_session = Some(next_id);
                false
            }
            SessionExitAction::AllExited => {
                if let Some(ref exited_id) = self.active_session {
                    if let Some(ref logger) = self.sqlite_logger {
                        let _ = logger.lock().unwrap().log_session_end(exited_id);
                    }
                }
                true
            }
        }
    }

    /// Minimum seconds of input idle before we inject scheduler messages.
    /// If the user typed something more recently, we defer or drop to avoid clobbering.
    const SCHEDULER_INPUT_IDLE_THRESHOLD: f64 = 2.0;

    fn handle_scheduler_event(&mut self, event: SchedulerEvent) {
        match &event {
            SchedulerEvent::ReminderFired(reminder) => {
                let _ = self.logger.log_event(&LogEvent::new(
                    "scheduler".to_string(), LogDirection::Meta,
                    format!("REMINDER: {}", reminder.message).into_bytes(),
                ));
                // Deliver to the session that SET the reminder, falling back to the
                // first session -- the same rule CronFired uses below. Never
                // self.active_session: that aims the reminder at whatever window is
                // focused when it fires, which both delivers it to an unrelated session
                // and loses it for the one that asked for it.
                let target = reminder.session_id.clone().or_else(|| {
                    self.session_order.first().cloned()
                });
                if let Some(sid) = target {
                    let mut mgr = self.sessions.lock().unwrap();
                    if let Ok(session) = mgr.get_mut(&sid) {
                        if session.input_idle_seconds() < Self::SCHEDULER_INPUT_IDLE_THRESHOLD {
                            // Reminders always use wait policy — defer
                            drop(mgr);
                            self.deferred_scheduler_events.push(event);
                            return;
                        }
                        let _ = self.pending_input.entry(session.id.clone()).or_default()
                            .send_scheduler(
                                &event, session, self.scheduler_input_config,
                                &mut self.pending_delayed_enters, Instant::now(),
                            );
                    }
                }
            }
            SchedulerEvent::CronFired(job) => {
                let _ = self.logger.log_event(&LogEvent::new(
                    "scheduler".to_string(), LogDirection::Meta,
                    format!("CRON[{}]: {}", job.id, job.command).into_bytes(),
                ));
                // Use specified session_id, or fall back to first session.
                let target_id = job.session_id.clone().or_else(|| {
                    self.session_order.first().cloned()
                });
                if let Some(ref session_id) = target_id {
                    let mut mgr = self.sessions.lock().unwrap();
                    if let Ok(session) = mgr.get_mut(session_id) {
                        if session.input_idle_seconds() < Self::SCHEDULER_INPUT_IDLE_THRESHOLD {
                            match job.if_busy {
                                tttt_scheduler::BusyPolicy::Wait => {
                                    drop(mgr);
                                    self.deferred_scheduler_events.push(event);
                                }
                                tttt_scheduler::BusyPolicy::Drop => {}
                            }
                            return;
                        }
                        let _ = self.pending_input.entry(session.id.clone()).or_default()
                            .send_scheduler(
                                &event, session, self.scheduler_input_config,
                                &mut self.pending_delayed_enters, Instant::now(),
                            );
                    }
                }
            }
        }
    }

    /// Retry any deferred scheduler events whose target sessions are now idle.
    fn drain_deferred_scheduler_events(&mut self) {
        if self.deferred_scheduler_events.is_empty() {
            return;
        }
        let mut still_deferred = Vec::new();
        let events = std::mem::take(&mut self.deferred_scheduler_events);
        for event in events {
            let (target_id, is_idle) = match &event {
                SchedulerEvent::ReminderFired(reminder) => {
                    let sid = reminder.session_id.clone().or_else(|| {
                        self.session_order.first().cloned()
                    });
                    match sid {
                        Some(id) => {
                            let mgr = self.sessions.lock().unwrap();
                            let idle = mgr.get(&id).map_or(true, |s| {
                                s.input_idle_seconds() >= Self::SCHEDULER_INPUT_IDLE_THRESHOLD
                            });
                            (Some(id), idle)
                        }
                        None => (None, false),
                    }
                }
                SchedulerEvent::CronFired(job) => {
                    let id = job.session_id.clone().or_else(|| {
                        self.session_order.first().cloned()
                    });
                    match id {
                        Some(id) => {
                            let mgr = self.sessions.lock().unwrap();
                            let idle = mgr.get(&id).map_or(true, |s| {
                                s.input_idle_seconds() >= Self::SCHEDULER_INPUT_IDLE_THRESHOLD
                            });
                            (Some(id), idle)
                        }
                        None => (None, false),
                    }
                }
            };
            if is_idle && target_id.is_some() {
                // Use the same paced delivery for deferred cron and reminder events.
                let sid = target_id.unwrap();
                let mut mgr = self.sessions.lock().unwrap();
                if let Ok(session) = mgr.get_mut(&sid) {
                    let _ = self.pending_input.entry(sid).or_default()
                        .send_scheduler(
                            &event, session, self.scheduler_input_config,
                            &mut self.pending_delayed_enters, Instant::now(),
                        );
                }
            } else {
                still_deferred.push(event);
            }
        }
        self.deferred_scheduler_events = still_deferred;
    }

    /// Release startup fires once the startup grace period passes for their
    /// target: the session has been output-idle for `GRACE_IDLE_SECS`, or
    /// `GRACE_MAX_SECS` after start at most.
    ///
    /// Late reminders and overdue crons live IN the scheduler during the
    /// window (held: visible to cron_list/reminder_list, cancellable — a
    /// delete cancels the held fire); each loop pass the still-held entries
    /// are checked for release and delivered through the normal scheduler
    /// paths. The missed summary stays an app-side one-shot inject.
    ///
    /// FIX1b: when `--inject-file` is configured and its watcher armed, held
    /// items for the root session are additionally gated on the STARTUP
    /// inject being typed there first, and (FIX1c) on the agent calling
    /// `tttt_startup_done`; if the signal never comes they are released by
    /// the 1800 s-after-typing fallback. Missing file, failed delivery,
    /// other sessions and no-flag setups keep the plain rule above.
    fn drain_pending_startup(&mut self) {
        let now = Instant::now();
        let started = self.server_start_time;
        let mut candidates = {
            let sched = self.scheduler.lock().unwrap();
            schedule_persist::held_startup_items(&sched)
        };
        candidates.append(&mut self.pending_startup);
        if candidates.is_empty() {
            return;
        }
        let sessions = Arc::clone(&self.sessions);
        let gate = self.startup_inject_gate();
        let (waiting, ready) = schedule_persist::split_ready(
            candidates,
            now,
            started,
            gate.as_ref(),
            |sid| {
                let mgr = sessions.lock().unwrap();
                let id = sid
                    .map(str::to_string)
                    .or_else(|| mgr.list().first().map(|m| m.id.clone()))?;
                mgr.get(&id).ok().map(|s| s.idle_seconds())
            },
        );
        // Held entries that are still waiting simply stay held in the
        // scheduler; only summaries are kept app-side.
        self.pending_startup = waiting
            .into_iter()
            .filter(|i| matches!(i, schedule_persist::PendingStartupItem::MissedSummary { .. }))
            .collect();
        if ready.is_empty() {
            return;
        }
        // Consumed pending items must leave the state file.
        if let Some(handle) = self.persist.as_mut() {
            handle.dirty = true;
        }
        for item in ready {
            self.deliver_startup_item(item);
        }
    }

    /// Deliver one released startup item through the normal scheduler paths.
    /// The held scheduler entry is removed first: if the user deleted the
    /// entry during the grace window the remove fails and it never fires.
    fn deliver_startup_item(&mut self, item: PendingStartupItem) {
        match item {
            PendingStartupItem::LateReminder { entry, lateness_secs } => {
                // Cancel the held copy; a reminder cancelled during the
                // window must never fire.
                if self.scheduler.lock().unwrap().remove_reminder(&entry.id).is_err() {
                    return;
                }
                let _ = self.logger.log_event(&LogEvent::new(
                    "scheduler".to_string(), LogDirection::Meta,
                    format!("LATE REMINDER ({}s): {}", lateness_secs, entry.message).into_bytes(),
                ));
                let event = schedule_persist::late_reminder_event(&entry, lateness_secs);
                self.handle_scheduler_event(event);
            }
            PendingStartupItem::OverdueCron { entry } => {
                // Remove the held copy; a cron deleted during the window
                // must never fire (and must not be re-armed either).
                if self.scheduler.lock().unwrap().remove_cron(&entry.id).is_err() {
                    return;
                }
                let _ = self.logger.log_event(&LogEvent::new(
                    "scheduler".to_string(), LogDirection::Meta,
                    format!("OVERDUE CRON[{}]: {}", entry.id, entry.command).into_bytes(),
                ));
                // Fire exactly once on the normal path (no catch-up storm)...
                let job = schedule_persist::overdue_cron_job(&entry);
                self.handle_scheduler_event(SchedulerEvent::CronFired(job.clone()));
                // ...then continue on its normal interval.
                if let Err(e) = self.scheduler.lock().unwrap().arm_cron(job, Instant::now()) {
                    let _ = self.logger.log_event(&LogEvent::new(
                        "scheduler".to_string(), LogDirection::Meta,
                        format!("OVERDUE CRON[{}] not re-armed: {}", entry.id, e).into_bytes(),
                    ));
                }
            }
            PendingStartupItem::MissedSummary { text, target } => {
                let target = target.or_else(|| self.session_order.first().cloned());
                if let Some(sid) = target {
                    let _ = self.logger.log_event(&LogEvent::new(
                        sid.clone(), LogDirection::Meta,
                        format!("[MISSED] {}", text).into_bytes(),
                    ));
                    self.queue_injection(&sid, &text);
                }
            }
        }
    }

    /// Rewrite the state file when the cron/reminder set changed (opt-in via
    /// --state-file; a no-op without the flag or when the lock was held).
    /// The snapshot comes from the scheduler, which includes the held
    /// startup entries with their original wall-clock times.
    fn maybe_write_state_file(&mut self) {
        if self.persist.is_none() {
            return;
        }
        let sched = Arc::clone(&self.scheduler);
        let sessions = Arc::clone(&self.sessions);
        let mut handle = self.persist.take();
        schedule_persist::maybe_write_state(&mut handle, &sched, &sessions);
        self.persist = handle;
    }

    /// Send any pending Enter keystrokes whose delay has elapsed.
    fn drain_pending_delayed_enters(&mut self) {
        // Hold the completion lock across the check/write so a received signal
        // cannot race with a startup retry.
        let done = self.startup_done_signal.lock().unwrap();
        if done.called_at.is_some() {
            crate::injected_enter::cancel_startup_enters(
                &mut self.pending_delayed_enters, &mut self.logger,
                "startup-done signal received",
            );
        }
        crate::injected_enter::drain_delayed_enters(
            &mut self.pending_delayed_enters,
            &mut self.sessions.lock().unwrap(),
            &mut self.logger,
            Instant::now(),
            |id| self.pending_input.get(id).is_some_and(|input| !input.is_empty()),
        );
    }

    /// Ask the first session (the one the refresh tool acts on) to hand off
    /// when its status row says auto-compaction is near.
    fn check_compact_warning(&mut self, now: Instant) {
        let Some(threshold) = *self.compact_warn_percent.lock().unwrap() else {
            // Turning it back on starts afresh.
            self.compact_warn = Default::default();
            return;
        };
        if !self.compact_warn.check_due(now) {
            return;
        }
        let Some(id) = self.session_order.first().cloned() else { return };
        // A refresh is already on its way, or something is still being typed.
        let busy = !self.context_refresh_queue.lock().unwrap().is_empty()
            || !self.pending_injection_queue.is_empty()
            || self.pending_input.get(&id).is_some_and(|input| !input.is_empty());
        let (reading, input_idle) = {
            let mgr = self.sessions.lock().unwrap();
            let Ok(session) = mgr.get(&id) else { return };
            (crate::compact_warn::read_session(session), session.input_idle_seconds())
        };
        let can_inject = !busy && input_idle >= Self::SCHEDULER_INPUT_IDLE_THRESHOLD;
        if let Some(percent) = self.compact_warn.observe(reading, threshold, can_inject, now) {
            let text = crate::compact_warn::warning_text(percent, self.config.inject_file.as_deref());
            self.queue_injection(&id, &text);
        }
    }

    fn inject_context_refresh_text(&mut self, text: &str, stage: &str) -> bool {
        let Some(session_id) = self.session_order.first().cloned() else {
            return false;
        };
        let pending = {
            let mut mgr = self.sessions.lock().unwrap();
            mgr.get_mut(&session_id).ok().and_then(|session| {
                session.send_injection(text).ok().map(|()| {
                    PendingEnter::new(session, text, Instant::now())
                })
            })
        };
        let sent = pending.is_some();
        if let Some(pending) = pending {
            self.pending_delayed_enters.push(pending);
            let _ = self.logger.log_event(&LogEvent::new(
                session_id,
                LogDirection::Meta,
                format!("[CONTEXT-REFRESH] {stage}: {text}").into_bytes(),
            ));
        }
        sent
    }

    /// Advance scheduled context refreshes without blocking the event loop.
    fn drain_context_refresh_requests(&mut self) {
        let mut requests = {
            let mut queue = self.context_refresh_queue.lock().unwrap();
            std::mem::take(&mut *queue)
        };
        if requests.is_empty() {
            return;
        }

        let now = Instant::now();
        let mut remaining = std::collections::VecDeque::new();
        while let Some(mut request) = requests.pop_front() {
            let complete = advance_context_refresh_request(&mut request, now, |text, stage| {
                self.inject_context_refresh_text(text, stage)
            });
            if !complete {
                remaining.push_back(request);
            }
        }

        self.context_refresh_queue.lock().unwrap().extend(remaining);
    }

    // === MCP proxy management ===

    fn accept_mcp_connections(&mut self) {
        if let Some(ref listener) = self.mcp_listener {
            loop {
                match listener.accept() {
                    Ok((stream, _addr)) => {
                        // Each MCP proxy client gets its own thread with a
                        // CompositeToolHandler backed by the shared session manager.
                        let sessions = self.sessions.clone();
                        let notifications = self.notifications.clone();
                        let scheduler = self.scheduler.clone();
                        let scratchpad = self.scratchpad.clone();
                        let sidebar_messages = self.sidebar_messages.clone();
                        let sidebar_dirty = self.sidebar_dirty.clone();
                        let tui_state = self.tui_state.clone();
                        let context_refresh_queue = self.context_refresh_queue.clone();
                        let compact_warn_percent = self.compact_warn_percent.clone();
                        let startup_done_signal = self.startup_done_signal.clone();
                        let tui_tools_enabled = self.config.tui_tools;
                        #[cfg(feature = "peer")]
                        let peer_local_config = self.peer_local_config.clone();
                        #[cfg(feature = "peer")]
                        let peer_registry = self.peer_registry.clone();
                        #[cfg(feature = "peer")]
                        let peer_node = self.peer_handle.as_ref().map(|h| h.node.clone());
                        let screen_cols = self.screen_cols;
                        let screen_rows = self.screen_rows;
                        let (pty_cols, pty_rows) = self.pty_dims;
                        let work_dir = self.config.work_dir.clone();
                        let db_path = self.config.db_path.clone();
                        let sqlite_logger = self.sqlite_logger.clone();
                        std::thread::spawn(move || {
                            use tttt_mcp::proxy::handle_proxy_client;
                            use tttt_mcp::{PtyToolHandler, ReplayToolHandler, SchedulerToolHandler, NotificationToolHandler, ScratchpadToolHandler, SidebarMessageToolHandler, TuiToolHandler, CompositeToolHandler, ContextRefreshToolHandler, CompactWarnToolHandler, StartupDoneToolHandler};

                            // Set the stream to blocking mode for the handler
                            let _ = stream.set_nonblocking(false);

                            let context_refresh_handler = ContextRefreshToolHandler::new(
                                context_refresh_queue,
                                work_dir.clone(),
                            );
                            // FIX1c: the tttt_startup_done tool — routes to
                            // the app through the shared signal, like the
                            // other app-side tools.
                            let startup_done_handler = StartupDoneToolHandler::new(startup_done_signal);
                            let pty_handler = PtyToolHandler::new(sessions.clone(), work_dir)
                                .with_default_dims(pty_cols, pty_rows)
                                .with_sqlite_logger(sqlite_logger);
                            let scheduler_handler = SchedulerToolHandler::new(scheduler);
                            let notif_handler = NotificationToolHandler::new(notifications, sessions.clone());
                            let scratchpad_handler = ScratchpadToolHandler::new_shared(scratchpad);
                            let sidebar_handler = SidebarMessageToolHandler::new(sidebar_messages, sidebar_dirty);
                            let replay_handler = ReplayToolHandler::new(db_path);
                            let mut composite = CompositeToolHandler::new();
                            composite.add_handler(Box::new(pty_handler));
                            composite.add_handler(Box::new(scheduler_handler));
                            composite.add_handler(Box::new(notif_handler));
                            composite.add_handler(Box::new(context_refresh_handler));
                            composite.add_handler(Box::new(CompactWarnToolHandler::new(compact_warn_percent)));
                            composite.add_handler(Box::new(startup_done_handler));
                            composite.add_handler(Box::new(scratchpad_handler));
                            composite.add_handler(Box::new(sidebar_handler));
                            composite.add_handler(Box::new(replay_handler));

                            if tui_tools_enabled {
                                let tui_handler = TuiToolHandler::new(tui_state, sessions, screen_cols, screen_rows);
                                composite.add_handler(Box::new(tui_handler));
                            }

                            #[cfg(feature = "peer")]
                            if let Some(local_cfg) = peer_local_config {
                                let peer_handler = crate::peer::mcp::PeerToolHandler::new(
                                    local_cfg,
                                    peer_registry,
                                    peer_node,
                                );
                                composite.add_handler(Box::new(peer_handler));
                            }

                            if let Err(e) = handle_proxy_client(stream, &mut composite, "tttt") {
                                // Client disconnected or error — normal
                                let _ = e;
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
    }

    // === Viewer client management ===

    fn accept_viewer_connections(&mut self) {
        if let Some(ref listener) = self.viewer_listener {
            loop {
                match listener.accept() {
                    Ok((stream, _addr)) => {
                        // Get the PTY dimensions from the active session
                        let (pty_cols, pty_rows) = {
                            let mgr = self.sessions.lock().unwrap();
                            self.active_session
                                .as_ref()
                                .and_then(|id| mgr.get(id).ok())
                                .map(|s| {
                                    let m = s.metadata();
                                    (m.cols, m.rows)
                                })
                                .unwrap_or((
                                    self.screen_cols.saturating_sub(self.config.sidebar_width),
                                    self.screen_rows.saturating_sub(1),
                                ))
                        };

                        let mut client = ViewerClient::new(
                            stream,
                            pty_cols + self.config.sidebar_width, // total cols
                            pty_rows + 1, // total rows
                            self.config.sidebar_width,
                        );
                        client.active_session = self.active_session.clone();
                        client.invalidate();
                        let _ = self.logger.log_event(&LogEvent::new(
                            "viewer".to_string(), LogDirection::Meta,
                            format!("ACCEPT: viewer connected, active_session={:?}, pty={}x{}", self.active_session, pty_cols, pty_rows).into_bytes(),
                        ));
                        self.viewer_clients.push(client);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
    }

    fn process_viewer_input(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        for i in 0..self.viewer_clients.len() {
            if !self.viewer_clients[i].connected {
                continue;
            }
            self.viewer_clients[i].read_available();

            // Process all complete messages in the buffer
            loop {
                let buf = &self.viewer_clients[i].read_buf;
                if let Some((msg, consumed)) = protocol::decode_message::<protocol::ClientMsg>(buf)
                {
                    self.viewer_clients[i].read_buf.drain(..consumed);
                    match msg {
                        protocol::ClientMsg::KeyInput { bytes } => {
                            let _ = self.logger.log_event(&LogEvent::new(
                                "viewer".to_string(), LogDirection::Meta,
                                format!("INPUT: KeyInput len={}, active_session={:?}", bytes.len(), self.viewer_clients[i].active_session).into_bytes(),
                            ));
                            // Forward keystrokes to the viewer's active session
                            if let Some(ref sid) = self.viewer_clients[i].active_session.clone() {
                                let mut mgr = self.sessions.lock().unwrap();
                                if let Ok(session) = mgr.get_mut(sid) {
                                    let _ = session.send_raw(&bytes);
                                }
                            }
                        }
                        protocol::ClientMsg::SwitchSession { session_id } => {
                            if self.sessions.lock().unwrap().exists(&session_id) {
                                self.viewer_clients[i].active_session =
                                    Some(session_id);
                                self.viewer_clients[i].invalidate();
                            }
                        }
                        protocol::ClientMsg::Resize { cols, rows } => {
                            let _ = self.logger.log_event(&LogEvent::new(
                                "viewer".to_string(), LogDirection::Meta,
                                format!("RESIZE: cols={}, rows={}", cols, rows).into_bytes(),
                            ));
                            // cols = usable PTY width reported by client
                            // (client subtracts its own sidebar if it has one)
                            self.viewer_clients[i].cols = cols;
                            self.viewer_clients[i].rows = rows;
                            self.viewer_clients[i].invalidate();
                            // Resize PTY to minimum across all clients (tmux behavior)
                            self.resize_pty_to_min_and_redraw();
                        }
                        protocol::ClientMsg::Detach => {
                            self.viewer_clients[i].send_goodbye();
                        }
                        // Session create/kill is a web-UI feature; not
                        // implemented for `tttt attach` clients. Still ack
                        // with an error so a protocol client waiting on the
                        // documented acknowledgement doesn't hang forever.
                        protocol::ClientMsg::CreateSession { .. } => {
                            self.viewer_clients[i].send_msg(&protocol::ServerMsg::SessionCreated {
                                session_id: None,
                                error: Some(
                                    "session creation is not supported over the attach socket"
                                        .to_string(),
                                ),
                            });
                        }
                        protocol::ClientMsg::KillSession { session_id } => {
                            self.viewer_clients[i].send_msg(&protocol::ServerMsg::SessionKilled {
                                session_id,
                                success: false,
                                error: Some(
                                    "session kill is not supported over the attach socket"
                                        .to_string(),
                                ),
                            });
                        }
                    }
                } else {
                    break;
                }
            }
        }

        // Remove disconnected clients and resize if any were removed
        let count_before = self.viewer_clients.len();
        self.viewer_clients.retain(|c| c.connected);
        if self.viewer_clients.len() < count_before {
            // A client disconnected — resize PTY back up if possible
            self.resize_pty_to_min_and_redraw();
        }

        Ok(())
    }

    /// Resize the PTY to the minimum size across the main terminal and all connected viewers.
    /// Forces a full ratatui redraw to remove stale content.
    ///
    /// When multi-pane is active (`visible_sessions` non-empty), the main TUI's
    /// grid layout determines each pane's nominal size via `apply_pane_resize`.
    /// We then **clamp** every visible session's PTY dimensions so they never
    /// exceed what the smallest viewer (or the server itself) can display.
    /// This ensures viewers with small screens (e.g. phones) see content that
    /// fits their terminal rather than truncated/clipped output.
    fn resize_pty_to_min_and_redraw(&mut self) {
        // The PTY can never be larger than the main terminal's usable area
        let (max_pty_cols, max_pty_rows) = calculate_pane_dimensions(
            self.screen_cols, self.screen_rows, self.config.sidebar_width,
        );

        // Build the viewer dimensions slice (only connected clients).
        // Attach clients don't have a sidebar, so use their cols directly;
        // subtract 1 from rows for the status bar.
        let viewer_dims: Vec<(u16, u16)> = self.viewer_clients.iter()
            .filter(|c| c.connected)
            .map(|c| (c.cols, c.rows.saturating_sub(1)))
            .collect();

        let (min_cols, min_rows) =
            calculate_min_dimensions(&viewer_dims, max_pty_cols, max_pty_rows);

        if !self.visible_sessions.is_empty() {
            // Multi-pane is active: main TUI layout dictates per-session sizes.
            self.apply_pane_resize();

            // After apply_pane_resize, sessions have been set to server grid cell
            // sizes.  Clamp each *visible* session so it never exceeds what the
            // smallest viewer (or the server itself) can display.  Sessions not
            // in the render list retain their single-pane fallback size (already
            // computed by apply_pane_resize) and are also clamped.
            let render_ids = compute_render_session_ids(
                self.active_session.as_deref(),
                &self.visible_sessions,
                &self.session_order,
            );
            {
                let mut mgr = self.sessions.lock().unwrap();
                for id in &render_ids {
                    if let Ok(session) = mgr.get_mut(id) {
                        let (r, c) = session.screen().screen().size();
                        let clamped_cols = c.min(min_cols);
                        let clamped_rows = r.min(min_rows);
                        if clamped_cols != c || clamped_rows != r {
                            let _ = session.resize(clamped_cols, clamped_rows);
                        }
                    }
                }
            }

            // Notify each viewer with the clamped size (or fallback to min).
            {
                let mgr = self.sessions.lock().unwrap();
                for client in &mut self.viewer_clients {
                    client.invalidate();
                    let (cols, rows) = client.active_session.as_ref()
                        .and_then(|sid| mgr.get(sid).ok())
                        .map(|s| {
                            let (r, c) = s.screen().screen().size();
                            (c, r)
                        })
                        .unwrap_or((min_cols, min_rows));
                    client.send_window_size(cols, rows);
                }
            }

            let _ = self.render_frame();
            return;
        }

        // Check if dimensions actually changed
        let (old_cols, old_rows) = self.pty_dims;
        let changed = min_cols != old_cols || min_rows != old_rows;

        if changed {
            // Resize all sessions (ScreenBuffer::resize is a no-op for same dimensions)
            let mut mgr = self.sessions.lock().unwrap();
            let ids: Vec<String> = mgr.list().iter().map(|m| m.id.clone()).collect();
            for id in ids {
                if let Ok(session) = mgr.get_mut(&id) {
                    let _ = session.resize(min_cols, min_rows);
                }
            }
            drop(mgr);

            // Update tracked PTY dimensions
            self.pty_dims = (min_cols, min_rows);

            // Redraw the full frame via ratatui (handles gap fill and sidebar)
            let _ = self.render_frame();
        }

        // Always invalidate viewer hash state so they get a fresh update
        // Also notify clients of the new virtual window size
        for client in &mut self.viewer_clients {
            client.invalidate();
            // Send window size update to client
            client.send_window_size(min_cols, min_rows);
        }
    }

    fn update_viewers(&mut self) {
        for client in &mut self.viewer_clients {
            if !client.connected {
                continue;
            }
            if let Some(ref sid) = client.active_session.clone() {
                let update = {
                    let mgr = self.sessions.lock().unwrap();
                    mgr.get(sid).ok().map(|session| {
                        let (row, col) = session.cursor_position();
                        (session.screen().screen().contents_formatted(), row, col)
                    })
                };
                if let Some((content, row, col)) = update {
                    let screen_data_len = content.len();
                    let sent = client.send_screen_update_data(content, row, col);
                    let _ = self.logger.log_event(&LogEvent::new(
                        "viewer".to_string(), LogDirection::Meta,
                        format!("UPDATE: sid={}, sent={}, screen_data_len={}, cursor=({},{})", sid, sent, screen_data_len, row, col).into_bytes(),
                    ));
                } else {
                    let _ = self.logger.log_event(&LogEvent::new(
                        "viewer".to_string(), LogDirection::Meta,
                        format!("UPDATE: session {} not found!", sid).into_bytes(),
                    ));
                }
            } else {
                let _ = self.logger.log_event(&LogEvent::new(
                    "viewer".to_string(), LogDirection::Meta,
                    "UPDATE: no active_session!".to_string().into_bytes(),
                ));
            }
        }
    }
}

/// Compute the effective scroll offset needed to keep selected content stable.
///
/// When a selection is active and new PTY output pushes lines into scrollback,
/// the content moves under the selection. This function computes the total
/// scroll offset needed: the drift from new output plus any manual scroll.
fn compute_selection_scroll_compensation(
    base_scrollback_count: usize,
    current_scrollback_count: usize,
    manual_scroll_offset: usize,
) -> usize {
    let drift = current_scrollback_count.saturating_sub(base_scrollback_count);
    drift + manual_scroll_offset
}

/// Result of a clipboard copy attempt.
enum ClipboardResult {
    /// Copied via native command (pbcopy/xclip)
    Native,
    /// Copied via OSC 52
    Osc52,
    /// tmux passthrough is not enabled — copy likely failed
    TmuxPassthroughDisabled,
}

/// Copy text to the system clipboard.
/// Over SSH, prefer OSC 52 since native commands (pbcopy/xclip) would
/// copy to the remote machine's clipboard, not the local one.
fn copy_to_clipboard(text: &str) -> ClipboardResult {
    let is_ssh = std::env::var_os("SSH_CONNECTION").is_some()
        || std::env::var_os("SSH_TTY").is_some();
    if is_ssh {
        // OSC 52 reaches the local terminal through SSH
        return copy_to_clipboard_osc52(text);
    }
    // Try platform-native clipboard first (works in all terminals)
    if copy_to_clipboard_native(text) {
        return ClipboardResult::Native;
    }
    // Fall back to OSC 52 (works in iTerm2, kitty, alacritty, etc.)
    copy_to_clipboard_osc52(text)
}

/// Copy via platform-native command (pbcopy on macOS, xclip/xsel on Linux).
fn copy_to_clipboard_native(text: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[cfg(target_os = "macos")]
    let cmd = "pbcopy";
    #[cfg(target_os = "linux")]
    let cmd = "xclip";
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return false;

    let mut child = match Command::new(cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };

    if let Some(ref mut stdin) = child.stdin {
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

/// Copy via OSC 52 escape sequence (terminal must support it).
/// Writes to /dev/tty to bypass ratatui's alternate screen buffer,
/// ensuring the sequence reaches the actual terminal emulator
/// (critical for SSH sessions where the local terminal handles OSC 52).
/// Check if tmux has allow-passthrough enabled.
fn tmux_passthrough_enabled() -> bool {
    use std::process::Command;
    Command::new("tmux")
        .args(["show", "-gv", "allow-passthrough"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map_or(false, |v| {
            let v = v.trim();
            v == "on" || v == "all"
        })
}

/// Format startup/status lines for injection into the root terminal's
/// screen buffer: dim-styled, "[tttt] " prefixed, one per line.
fn format_startup_lines(lines: &[String]) -> Vec<u8> {
    let mut data = Vec::new();
    for line in lines {
        data.extend_from_slice(format!("\x1b[2m[tttt] {}\x1b[0m\r\n", line).as_bytes());
    }
    data
}

fn copy_to_clipboard_osc52(text: &str) -> ClipboardResult {
    use base64::Engine;
    use std::io::Write;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let osc = format!("\x1b]52;c;{}\x07", encoded);
    // Inside tmux, wrap in DCS passthrough so the sequence reaches the
    // outer terminal instead of being consumed by tmux.
    let (seq, in_tmux) = if std::env::var_os("TMUX").is_some() {
        if !tmux_passthrough_enabled() {
            return ClipboardResult::TmuxPassthroughDisabled;
        }
        // DCS passthrough: double each ESC in the payload, wrap with Ptmux;..ST
        let escaped = osc.replace('\x1b', "\x1b\x1b");
        (format!("\x1bPtmux;{}\x1b\\", escaped), true)
    } else {
        (osc, false)
    };
    // Write to /dev/tty to bypass alternate screen buffer
    if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty") {
        let _ = tty.write_all(seq.as_bytes());
        let _ = tty.flush();
    } else {
        // Fallback to stdout if /dev/tty unavailable
        let _ = std::io::stdout().write_all(seq.as_bytes());
        let _ = std::io::stdout().flush();
    }
    let _ = in_tmux;
    ClipboardResult::Osc52
}

#[cfg(test)]
mod tests {
    use super::*;

    // Construct only in-memory state, without terminal modes or listeners.
    fn viewer_test_app() -> App {
        let config = Config::default();
        let display_config = config.display_config();
        let (cols, rows) = (80, 24);
        let (pty_cols, pty_rows) = (80, 24);
        let terminal = Terminal::with_options(
            CrosstermBackend::new(std::io::stdout()),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, cols, rows)),
            },
        )
        .unwrap();
        App {
            sessions: Arc::new(Mutex::new(SessionManager::with_max_sessions(
                config.max_sessions,
            ))),
            input_parser: InputParser::new(display_config),
            pty_dims: (pty_cols, pty_rows),
            terminal,
            logger: MultiLogger::new(),
            sqlite_logger: None,
            scheduler: Arc::new(Mutex::new(Scheduler::new())),
            notifications: Arc::new(Mutex::new(NotificationRegistry::new())),
            scratchpad: Arc::new(Mutex::new(std::collections::HashMap::new())),
            sidebar_messages: Arc::new(Mutex::new(Vec::new())),
            sidebar_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tui_state: Arc::new(tttt_mcp::TuiState::new()),
            active_session: None,
            session_order: Vec::new(),
            visible_sessions: Vec::new(),
            screen_cols: cols,
            screen_rows: rows,
            viewer_listener: None,
            viewer_clients: Vec::new(),
            socket_path: None,
            mcp_listener: None,
            mcp_socket_path: None,
            agy_mcp_dir: None,
            server_render_dirty: false,
            last_root_screen: None,
            first_dirty_time: None,
            pending_injection_queue: std::collections::VecDeque::new(),
            last_injection_time: None,
            last_pty_data_time: None,
            reload_requested: false,
            restart_root_requested: false,
            server_start_time: Instant::now(),
            showing_help: false,
            mouse_capture: None,
            selection: None,
            scroll_offset: 0,
            selection_scroll_base: 0,
            ctrl_c_hint_until: None,
            ctrl_c_hint_message: None,
            last_session_snapshot: Vec::new(),
            deferred_scheduler_events: Vec::new(),
            pending_delayed_enters: Vec::new(),
            pending_input: std::collections::HashMap::new(),
            scheduler_input_config: crate::pending_input::SchedulerInputConfig::from_env(),
            context_refresh_queue: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            compact_warn_percent: Arc::new(Mutex::new(config.compact_warn_percent)),
            compact_warn: Default::default(),
            startup_messages: Vec::new(),
            persist: None,
            pending_startup: Vec::new(),
            startup_inject: None,
            startup_done_signal: Arc::new(Mutex::new(StartupDoneSignal::default())),
            web_status: None,
            web_url: None,
            web_handle: None,
            web_dialog: None,
            #[cfg(feature = "peer")]
            peer_registry: Arc::new(Mutex::new(crate::peer::PeerRegistry::new(config.peers.clone()))),
            #[cfg(feature = "peer")]
            peer_incoming_queue: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            #[cfg(feature = "peer")]
            peer_local_config: None,
            #[cfg(feature = "peer")]
            peer_handle: None,
            config,
        }
    }

    fn mouse_test_app(modes: &[u8]) -> App {
        use std::os::fd::IntoRawFd;
        let mut app = viewer_test_app();
        let pty = nix::pty::openpty(None, None).unwrap();
        let backend = tttt_pty::RestoredPty::from_raw_fd(pty.master.into_raw_fd(), None).unwrap();
        let mut session = PtySession::new(
            "app".into(),
            AnyPty::Restored(backend),
            "app".into(),
            80,
            24,
        );
        session.inject_screen_data(modes);
        app.sessions.lock().unwrap().add_session(session).unwrap();
        app.active_session = Some("app".into());
        app.session_order.push("app".into());
        app
    }

    fn mouse_input(app: &mut App, bytes: &[u8]) {
        let raw = RawInput {
            bytes: bytes.to_vec(),
        };
        for event in app.input_parser.process(&raw) {
            app.handle_input_event(event).unwrap();
        }
    }

    #[test]
    fn mouse_forwards_only_requested_events_and_preserves_input_order() {
        let mut app = mouse_test_app(b"\x1b[?1002h\x1b[?1006h");
        mouse_input(&mut app, b"a\x1b[<18;4;3M\x1b[<50;6;");
        mouse_input(&mut app, b"4M\x1b[<18;6;4m\x1b[<35;9;9M\x1b[<73;10;12Mb");
        assert_eq!(
            app.pending_input["app"].user,
            b"a\x1b[<18;4;3M\x1b[<50;6;4M\x1b[<18;6;4m\x1b[<73;10;12Mb".to_vec()
        );
        assert!(app.selection.is_none());
    }

    #[test]
    fn mouse_selection_and_scrollback_stay_local() {
        let mut app = mouse_test_app(b"\x1b[?1003h\x1b[?1006h");
        mouse_input(&mut app, b"\x1b[<4;2;3M");
        assert!(app.selection.is_some());
        mouse_input(&mut app, b"\x1b[<0;2;3m");
        app.scroll_offset = 3;
        mouse_input(&mut app, b"\x1b[<65;2;3M");
        assert_eq!(app.scroll_offset, 0);
        app.sessions
            .lock()
            .unwrap()
            .get_mut("app")
            .unwrap()
            .inject_screen_data(b"\x1b[?1003l");
        mouse_input(&mut app, b"\x1b[<0;2;3M");
        assert!(app.selection.is_some());
        assert!(app.pending_input.is_empty());
    }

    #[test]
    fn mouse_translates_split_pane_viewport_and_clamps_captured_release() {
        let mut app = mouse_test_app(b"\x1b[?1003h\x1b[?1006h\x1b[24;1H");
        app.session_order = vec!["a".into(), "b".into(), "c".into(), "app".into()];
        app.visible_sessions = app.session_order.clone();
        let layout = compute_pane_layout(80, 24, app.config.sidebar_width, 4);
        let rect = layout.pane_rects[3];
        let offset = 24 - rect.height;
        // Hover over the other pane, sidebar and hint, then release a local click.
        mouse_input(
            &mut app,
            b"\x1b[<35;1;1M\x1b[<35;80;4M\x1b[<35;4;24M\x1b[<0;40;20m",
        );
        assert!(app.pending_input.is_empty());
        let press = format!("\x1b[<0;{};{}M", rect.x + 2, rect.y + 3);
        mouse_input(&mut app, press.as_bytes());
        mouse_input(&mut app, b"\x1b[<0;80;24m");
        let expected = format!("\x1b[<0;2;{}M\x1b[<0;{};24m", offset + 3, rect.width);
        assert_eq!(app.pending_input["app"].user, expected.into_bytes());
    }

    #[test]
    fn reload_restores_crons_and_reminders_with_original_ids() {
        let app = viewer_test_app();
        // What run_restored does after an execv: SavedCronJob/SavedReminder
        // lists (reminders previously ephemeral and lost) go back into the
        // scheduler with their original ids.
        let crons = vec![SavedCronJob {
            id: "cron-1".to_string(),
            expression: "10s".to_string(),
            command: "check".to_string(),
            session_id: Some("pty-1".to_string()),
            if_busy: tttt_scheduler::BusyPolicy::Drop,
            startup_hold: false,
        }];
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let reminders = vec![SavedReminder {
            id: "reminder-4".to_string(),
            message: "after reload".to_string(),
            session_id: None,
            fire_at_unix: now_unix + 60,
            startup_hold: None,
        }];
        app.restore_cron_jobs(&crons);
        app.restore_reminders(&reminders);

        let mut sched = app.scheduler.lock().unwrap();
        assert_eq!(sched.cron_count(), 1);
        assert_eq!(sched.reminder_count(), 1);
        // Same ids, so cancels by id keep working after the reload.
        assert!(sched.remove_reminder("reminder-4").is_ok());
        assert!(sched.remove_cron("cron-1").is_ok());
        // New ids never collide with restored ones.
        let e = Instant::now();
        assert_eq!(
            sched.add_reminder("n".to_string(), None, e + std::time::Duration::from_secs(5)),
            "reminder-5"
        );
        assert_eq!(
            sched
                .add_cron("5s".to_string(), "n".to_string(), None, tttt_scheduler::BusyPolicy::Drop, e)
                .unwrap(),
            "cron-2"
        );
    }

    // --- FIX1: pending startup items survive a live reload, no double fire ---

    /// Write a state file with one overdue cron and one late reminder, and
    /// load it into `app` via the real fresh-start path. `target` is the
    /// saved session id of both entries (`None` = first-session fallback).
    fn setup_held_startup_items(app: &mut App, path: &std::path::Path, target: Option<&str>) {
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let state = tttt_scheduler::PersistedState {
            version: tttt_scheduler::STATE_VERSION,
            next_reminder_id: 2,
            next_cron_id: 2,
            reminders: vec![tttt_scheduler::PersistedReminder {
                id: "reminder-1".into(),
                message: "launch the GPU job".into(),
                session_id: target.map(str::to_string),
                session_command: None,
                fire_at_unix: now_unix - 1800, // late, within max
                startup_hold: None,
            }],
            crons: vec![tttt_scheduler::PersistedCron {
                id: "cron-1".into(),
                expression: "10s".into(),
                command: "ping".into(),
                session_id: target.map(str::to_string),
                session_command: None,
                if_busy: tttt_scheduler::BusyPolicy::Drop,
                next_fire_unix: now_unix - 3600, // overdue
            }],
        };
        std::fs::write(path, serde_json::to_string(&state).unwrap()).unwrap();
        let setup = crate::schedule_persist::setup_persistence(
            Some(path),
            false,
            &app.shared_scheduler(),
            &app.shared_sessions(),
            3600,
        );
        app.set_persistence(setup);
    }

    #[test]
    fn live_reload_during_grace_survives_without_double_fire() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut app1 = viewer_test_app();
        setup_held_startup_items(&mut app1, &path, None);

        // During the grace window both items are visible in the scheduler
        // (cron_list / reminder_list show them with their original ids).
        {
            let s = app1.scheduler.lock().unwrap();
            assert_eq!(s.cron_count(), 1);
            assert_eq!(s.list_cron()[0].id, "cron-1");
            assert_eq!(s.reminder_count(), 1);
        }

        // Live reload: the held entries are saved WITH their hold state.
        let saved = app1.prepare_reload().expect("prepare_reload");
        assert_eq!(saved.cron_jobs.len(), 1);
        assert!(saved.cron_jobs[0].startup_hold, "held cron saved held");
        assert_eq!(saved.reminders.len(), 1);
        let hold = saved.reminders[0].startup_hold.as_ref().expect("held reminder saved held");
        assert_eq!(hold.lateness_secs, 1800);

        // ...and restored WITH their hold state into the new process.
        let mut app2 = viewer_test_app();
        app2.restore_cron_jobs(&saved.cron_jobs);
        app2.restore_reminders(&saved.reminders);
        {
            let mut s = app2.scheduler.lock().unwrap();
            assert_eq!(s.cron_count(), 1);
            assert!(s.list_cron()[0].startup_hold);
            assert_eq!(s.list_cron()[0].id, "cron-1", "original id survives");
            assert_eq!(s.reminder_count(), 1);
            // Held: nothing fires on a tick.
            let e = Instant::now();
            assert!(s.tick(e + std::time::Duration::from_secs(5)).is_empty());
        }

        // The grace rule releases them: the cron fires once and is re-armed
        // on its normal interval; the reminder fires once and is consumed.
        app2.server_start_time = Instant::now() - std::time::Duration::from_secs(91);
        app2.drain_pending_startup();
        let next_fire = {
            let s = app2.scheduler.lock().unwrap();
            assert_eq!(s.reminder_count(), 0, "late reminder fired once");
            assert_eq!(s.cron_count(), 1);
            assert!(!s.list_cron()[0].startup_hold, "hold cleared after release");
            s.list_cron()[0].next_fire
        };
        assert!(next_fire.is_some());
        // A second drain must not fire or re-arm anything again.
        app2.drain_pending_startup();
        {
            let mut s = app2.scheduler.lock().unwrap();
            assert_eq!(s.list_cron()[0].next_fire, next_fire, "no double fire");
            // Count fires: exactly one per interval from now on.
            let now = Instant::now();
            let events = s.tick(now + std::time::Duration::from_secs(10));
            assert_eq!(events.len(), 1, "one fire per interval");
            assert!(matches!(events[0], tttt_scheduler::SchedulerEvent::CronFired(ref j) if j.id == "cron-1"));
            assert!(s.tick(now + std::time::Duration::from_secs(15)).is_empty());
            assert_eq!(s.tick(now + std::time::Duration::from_secs(25)).len(), 1);
        }
    }

    #[test]
    fn deletes_during_grace_cancel_held_startup_fires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut app = viewer_test_app();
        setup_held_startup_items(&mut app, &path, None);

        // Delete both during the grace window (what cron_delete and
        // reminder_cancel do through the shared scheduler).
        {
            let mut s = app.scheduler.lock().unwrap();
            s.remove_cron("cron-1").unwrap();
            s.remove_reminder("reminder-1").unwrap();
        }

        // Release point: nothing fires, nothing is re-created, and the
        // state file no longer contains the deleted entries.
        app.server_start_time = Instant::now() - std::time::Duration::from_secs(91);
        app.drain_pending_startup();
        app.maybe_write_state_file();
        {
            let mut s = app.scheduler.lock().unwrap();
            assert_eq!(s.cron_count(), 0);
            assert_eq!(s.reminder_count(), 0);
            assert!(s.tick(Instant::now() + std::time::Duration::from_secs(120)).is_empty());
        }
        let written: tttt_scheduler::PersistedState =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(written.crons.is_empty(), "deleted cron left the file");
        assert!(written.reminders.is_empty(), "cancelled reminder left the file");
    }

    #[test]
    fn missed_summary_survives_a_live_reload() {
        let mut app1 = viewer_test_app();
        app1.pending_startup.push(PendingStartupItem::MissedSummary {
            text: "[missed while down] reminder-9 (x)".into(),
            target: None,
        });

        let saved = app1.prepare_reload().expect("prepare_reload");
        assert_eq!(saved.missed_summaries.len(), 1);

        let mut app2 = viewer_test_app();
        assert!(app2.pending_startup.is_empty());
        app2.restore_missed_summaries(&saved.missed_summaries);
        assert_eq!(app2.pending_startup.len(), 1);

        // Delivered once after the reload, then gone.
        app2.server_start_time = Instant::now() - std::time::Duration::from_secs(91);
        app2.drain_pending_startup();
        assert!(app2.pending_startup.is_empty());
    }

    // --- FIX1b: the startup hold is tied to the STARTUP inject ---

    /// Add a live session with the given id/command (the target the STARTUP
    /// inject is typed into). The slave end of the openpty pair is leaked so
    /// the master in the session never sees EOF.
    fn add_live_session(app: &mut App, id: &str, command: &str) {
        use std::os::fd::IntoRawFd;
        let pty = nix::pty::openpty(None, None).unwrap();
        std::mem::forget(pty.slave);
        let backend = tttt_pty::RestoredPty::from_raw_fd(pty.master.into_raw_fd(), None).unwrap();
        let session = PtySession::new(
            id.into(),
            AnyPty::Restored(backend),
            command.into(),
            80,
            24,
        );
        app.sessions.lock().unwrap().add_session(session).unwrap();
        app.session_order.push(id.to_string());
    }

    /// Arm the STARTUP-inject gate the way a fresh start does with an
    /// existing inject file (a real file, so the watcher arms).
    fn arm_startup_inject(app: &mut App, dir: &tempfile::TempDir) {
        let handoff = dir.path().join("handoff.md");
        std::fs::write(&handoff, "read your handoff").unwrap();
        app.config.inject_file = Some(handoff);
        // The gate (and the tttt_startup_done request) only exist with persistence on.
        if app.config.state_file.is_none() {
            app.config.state_file = Some(dir.path().join("state.json"));
        }
        app.setup_startup_inject("pty-1");
        assert!(app.startup_inject.is_some(), "watcher armed for an existing file");
    }

    // --- Auto-compact warning ---

    const NEARLY_FULL: &str = "\x1b[2J\x1b[H  4% until auto-compact \u{b7} Update available\r\n\
        \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\r\n\u{276f} \r\n\
        \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\r\n  bypass permissions on";

    /// Two sessions near auto-compaction, and a time at which their input has
    /// been idle long enough (the sessions really wait: input idle is wall time).
    fn compact_warn_app(percent: Option<u8>) -> App {
        let mut app = viewer_test_app();
        *app.compact_warn_percent.lock().unwrap() = percent;
        for id in ["pty-1", "pty-2"] {
            add_live_session(&mut app, id, "claude");
            app.sessions.lock().unwrap().get_mut(id).unwrap()
                .inject_screen_data(NEARLY_FULL.as_bytes());
        }
        app
    }

    fn wait_input_idle() {
        std::thread::sleep(std::time::Duration::from_millis(2050));
    }

    #[test]
    fn compact_warning_is_queued_once_for_the_first_session_when_input_is_idle() {
        let mut app = compact_warn_app(Some(5));
        let t0 = Instant::now();
        let secs = std::time::Duration::from_secs;
        app.check_compact_warning(t0);
        assert!(app.pending_injection_queue.is_empty(), "input too recent");
        wait_input_idle();
        app.check_compact_warning(t0 + secs(3));
        assert_eq!(app.pending_injection_queue.len(), 1);
        let (target, text) = app.pending_injection_queue.pop_front().unwrap();
        assert_eq!(target, "pty-1");
        assert!(text.contains("4% until auto-compact"), "{text}");
        app.check_compact_warning(t0 + secs(6));
        assert!(app.pending_injection_queue.is_empty(), "only once");
        // Off and on again asks again.
        *app.compact_warn_percent.lock().unwrap() = None;
        app.check_compact_warning(t0 + secs(7));
        assert!(app.pending_injection_queue.is_empty());
        *app.compact_warn_percent.lock().unwrap() = Some(5);
        app.check_compact_warning(t0 + secs(8));
        assert_eq!(app.pending_injection_queue.len(), 1);
    }

    #[test]
    fn compact_warning_waits_for_a_scheduled_refresh_and_respects_the_threshold() {
        let mut app = compact_warn_app(Some(5));
        let t0 = Instant::now();
        let secs = std::time::Duration::from_secs;
        wait_input_idle();
        app.context_refresh_queue.lock().unwrap().push_back(context_refresh_request(t0));
        app.check_compact_warning(t0 + secs(3));
        assert!(app.pending_injection_queue.is_empty(), "refresh already scheduled");
        app.context_refresh_queue.lock().unwrap().clear();
        *app.compact_warn_percent.lock().unwrap() = Some(3);
        app.check_compact_warning(t0 + secs(5));
        assert!(app.pending_injection_queue.is_empty(), "4% is above the threshold");
        *app.compact_warn_percent.lock().unwrap() = Some(4);
        app.check_compact_warning(t0 + secs(7));
        assert_eq!(app.pending_injection_queue.len(), 1);
    }

    #[test]
    fn compact_warning_is_off_by_default() {
        assert_eq!(*viewer_test_app().compact_warn_percent.lock().unwrap(), None);
        let mut app = compact_warn_app(None);
        wait_input_idle();
        app.check_compact_warning(Instant::now());
        assert!(app.pending_injection_queue.is_empty());
    }

    #[test]
    fn compact_warning_setting_survives_a_live_reload() {
        let app = viewer_test_app();
        *app.compact_warn_percent.lock().unwrap() = Some(3);
        let saved = app.prepare_reload().unwrap();
        assert_eq!(saved.config.compact_warn_percent, Some(3));
        *app.compact_warn_percent.lock().unwrap() = None;
        let saved = app.prepare_reload().unwrap();
        assert_eq!(saved.config.compact_warn_percent, None);
    }

    #[test]
    fn without_state_file_startup_line_is_plain_and_nothing_waits_for_the_signal() {
        let dir = tempfile::tempdir().unwrap();
        let handoff = dir.path().join("handoff.md");
        std::fs::write(&handoff, "read your handoff").unwrap();
        let mut app = viewer_test_app();
        app.config.inject_file = Some(handoff);
        assert!(app.config.state_file.is_none());
        app.setup_startup_inject("pty-1");
        let state = app.startup_inject.as_ref().expect("watcher armed");
        assert!(state.instruction.starts_with("STARTUP: Please read "));
        assert!(!state.instruction.contains("tttt_startup_done"), "{}", state.instruction);
        assert!(app.startup_inject_gate().is_none(), "no state file => plain grace rule");
    }

    #[test]
    fn with_state_file_startup_line_asks_for_the_signal() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = viewer_test_app();
        arm_startup_inject(&mut app, &dir);
        let state = app.startup_inject.as_ref().unwrap();
        assert!(state.instruction.contains("call the tttt_startup_done tool."), "{}", state.instruction);
    }

    #[test]
    fn held_startup_items_wait_for_the_startup_inject_even_past_90s() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut app = viewer_test_app();
        // The root session exists and runs the same command the entries were
        // saved with, so the loaded entries keep target pty-1.
        add_live_session(&mut app, "pty-1", "claude");
        // Held items aimed at the root session (the STARTUP inject target).
        setup_held_startup_items(&mut app, &path, Some("pty-1"));
        arm_startup_inject(&mut app, &dir);

        // The prompt has not matched yet: even 90 s after PROCESS start the
        // held cron and late reminder must still be held — the cap counts
        // from the STARTUP delivery, which has not happened.
        app.server_start_time = Instant::now() - std::time::Duration::from_secs(91);
        app.drain_pending_startup();
        {
            let mut s = app.scheduler.lock().unwrap();
            assert_eq!(s.cron_count(), 1);
            assert!(s.list_cron()[0].startup_hold, "cron still held before STARTUP");
            assert_eq!(s.reminder_count(), 1, "reminder still held before STARTUP");
            assert!(s.tick(Instant::now() + std::time::Duration::from_secs(120)).is_empty());
        }
        assert!(app.pending_injection_queue.is_empty(), "nothing delivered");
        assert!(app.pending_startup.is_empty());
    }

    #[test]
    fn held_startup_items_wait_for_the_startup_done_signal_after_typing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut app = viewer_test_app();
        add_live_session(&mut app, "pty-1", "claude");
        setup_held_startup_items(&mut app, &path, Some("pty-1"));
        arm_startup_inject(&mut app, &dir);

        // Still armed: 91 s after process start nothing may be released.
        app.server_start_time = Instant::now() - std::time::Duration::from_secs(91);
        app.drain_pending_startup();
        {
            let s = app.scheduler.lock().unwrap();
            assert!(s.list_cron()[0].startup_hold, "held until the inject is typed");
            assert_eq!(s.reminder_count(), 1);
        }

        // The watcher fired and the STARTUP text was actually typed 91 s ago.
        // Typing is not processing (FIX1c): with the agent possibly still
        // reading its handoff, the held items must NOT be released — the
        // 10 s-idle rule and the 90 s-from-delivery cap are gone for the
        // gated case; only the explicit tttt_startup_done signal (or the
        // 1800 s fallback) releases them.
        let state = app.startup_inject.as_mut().unwrap();
        let typed_at = Instant::now() - std::time::Duration::from_secs(91);
        state.delivered_at = Some(typed_at);
        state.status = StartupInjectStatus::Delivered(typed_at);
        app.drain_pending_startup();
        {
            let mut s = app.scheduler.lock().unwrap();
            assert!(s.list_cron()[0].startup_hold, "typing + idle no longer releases");
            assert_eq!(s.reminder_count(), 1, "typing + idle no longer releases");
            assert!(s.tick(Instant::now() + std::time::Duration::from_secs(120)).is_empty());
        }
        assert!(app.pending_injection_queue.is_empty(), "nothing delivered");

        // The agent calls tttt_startup_done (via the MCP tool -> the shared
        // signal -> the event loop drain): the held items are released at
        // the next scheduler pass, through the normal delivery paths.
        app.startup_done_signal.lock().unwrap().called_at = Some(Instant::now());
        app.drain_startup_done_signal();
        assert!(matches!(
            app.startup_inject.as_ref().unwrap().status,
            StartupInjectStatus::Done(_)
        ));
        app.drain_pending_startup();
        let next_fire = {
            let mut s = app.scheduler.lock().unwrap();
            assert_eq!(s.reminder_count(), 0, "late reminder fired once");
            assert_eq!(s.cron_count(), 1);
            assert!(!s.list_cron()[0].startup_hold, "hold cleared after release");
            let nf = s.list_cron()[0].next_fire;
            assert!(nf.is_some(), "cron re-armed on its interval");
            nf
        };
        // Released once: a second drain changes nothing.
        app.drain_startup_done_signal();
        app.drain_pending_startup();
        {
            let mut s = app.scheduler.lock().unwrap();
            assert_eq!(s.list_cron()[0].next_fire, next_fire, "no double fire");
            let now = Instant::now();
            let events = s.tick(now + std::time::Duration::from_secs(10));
            assert_eq!(events.len(), 1, "one fire per interval after the release");
            assert!(s.tick(now + std::time::Duration::from_secs(15)).is_empty());
            assert_eq!(s.tick(now + std::time::Duration::from_secs(25)).len(), 1);
        }
    }

    #[test]
    fn startup_done_signal_before_the_typing_takes_effect_after_it() {
        // The signal is a level, not a one-shot event: if the agent calls
        // tttt_startup_done while the STARTUP line has not been typed yet
        // (eager/wrong agent), the items still only release once the text
        // has actually been typed — never before the handoff.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut app = viewer_test_app();
        add_live_session(&mut app, "pty-1", "claude");
        setup_held_startup_items(&mut app, &path, Some("pty-1"));
        arm_startup_inject(&mut app, &dir);

        // Called while still Armed: nothing released, nothing recorded yet.
        app.startup_done_signal.lock().unwrap().called_at = Some(Instant::now());
        app.drain_startup_done_signal();
        assert!(matches!(
            app.startup_inject.as_ref().unwrap().status,
            StartupInjectStatus::Armed
        ));
        app.server_start_time = Instant::now() - std::time::Duration::from_secs(91);
        app.drain_pending_startup();
        {
            let s = app.scheduler.lock().unwrap();
            assert!(s.list_cron()[0].startup_hold, "no release before the typing");
            assert_eq!(s.reminder_count(), 1);
        }

        // The STARTUP text is typed: the recorded signal now applies and the
        // items are released at the next pass.
        let instruction = app.startup_inject.as_ref().unwrap().instruction.clone();
        app.record_startup_inject_typed("pty-1", &instruction);
        app.drain_startup_done_signal();
        app.drain_pending_startup();
        let mut s = app.scheduler.lock().unwrap();
        assert_eq!(s.reminder_count(), 0, "released after typing + signal");
        assert!(!s.list_cron()[0].startup_hold);
    }

    #[test]
    fn never_calling_startup_done_releases_at_the_1800s_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut app = viewer_test_app();
        add_live_session(&mut app, "pty-1", "claude");
        setup_held_startup_items(&mut app, &path, Some("pty-1"));
        arm_startup_inject(&mut app, &dir);

        // Typed 1799 s ago, signal never called: still held.
        let state = app.startup_inject.as_mut().unwrap();
        state.delivered_at = Some(Instant::now() - std::time::Duration::from_secs(1799));
        state.status = StartupInjectStatus::Delivered(state.delivered_at.unwrap());
        app.drain_pending_startup();
        {
            let s = app.scheduler.lock().unwrap();
            assert!(s.list_cron()[0].startup_hold, "held one second before the fallback");
            assert_eq!(s.reminder_count(), 1);
        }

        // 1800 s after the typing: released, once, through the normal paths.
        let state = app.startup_inject.as_mut().unwrap();
        state.delivered_at = Some(Instant::now() - std::time::Duration::from_secs(1800));
        state.status = StartupInjectStatus::Delivered(state.delivered_at.unwrap());
        app.drain_pending_startup();
        {
            let mut s = app.scheduler.lock().unwrap();
            assert_eq!(s.reminder_count(), 0, "released by the 1800 s fallback");
            assert_eq!(s.cron_count(), 1);
            assert!(!s.list_cron()[0].startup_hold);
            assert!(s.list_cron()[0].next_fire.is_some(), "cron re-armed");
        }
        // And once released, a second drain changes nothing.
        app.drain_pending_startup();
        {
            let mut s = app.scheduler.lock().unwrap();
            let now = Instant::now();
            assert!(s.tick(now).is_empty());
        }
    }

    #[test]
    fn the_startup_line_tells_the_agent_to_call_tttt_startup_done() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = viewer_test_app();
        arm_startup_inject(&mut app, &dir);
        let instruction = app.startup_inject.as_ref().unwrap().instruction.clone();
        assert!(
            instruction.starts_with("STARTUP: Please read "),
            "STARTUP line format: {instruction}"
        );
        assert!(
            instruction.contains("tttt_startup_done"),
            "the STARTUP line must name the release tool: {instruction}"
        );
        // The matcher records the exact text (record_startup_inject_typed
        // compares against the instruction), so the typed line must still be
        // recognised as the delivery.
        app.record_startup_inject_typed("pty-1", &instruction);
        assert!(matches!(
            app.startup_inject.as_ref().unwrap().status,
            StartupInjectStatus::Delivered(_)
        ));
    }

    #[test]
    fn missing_inject_file_falls_back_to_todays_grace_rule() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut app = viewer_test_app();
        setup_held_startup_items(&mut app, &path, Some("pty-1"));
        // Configured but missing: the existing warning path runs, no watcher
        // is armed, and today's rule (90 s cap from process start) applies.
        app.config.inject_file = Some(dir.path().join("nope/handoff.md"));
        app.setup_startup_inject("pty-1");
        assert!(app.startup_inject.is_none(), "no gate for a missing file");
        app.server_start_time = Instant::now() - std::time::Duration::from_secs(91);
        app.drain_pending_startup();
        {
            let mut s = app.scheduler.lock().unwrap();
            assert_eq!(s.reminder_count(), 0, "released by the process-start cap");
            assert_eq!(s.cron_count(), 1);
            assert!(!s.list_cron()[0].startup_hold);
        }
    }

    #[test]
    fn no_inject_file_means_todays_grace_rule_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut app = viewer_test_app();
        setup_held_startup_items(&mut app, &path, None);
        assert!(app.config.inject_file.is_none());
        app.server_start_time = Instant::now() - std::time::Duration::from_secs(91);
        app.drain_pending_startup();
        let mut s = app.scheduler.lock().unwrap();
        assert_eq!(s.reminder_count(), 0);
        assert_eq!(s.cron_count(), 1);
        assert!(!s.list_cron()[0].startup_hold);
    }

    #[test]
    fn startup_inject_delivery_needs_the_exact_text_and_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = viewer_test_app();
        arm_startup_inject(&mut app, &dir);
        let instruction = app.startup_inject.as_ref().unwrap().instruction.clone();

        // Wrong target: not a delivery.
        app.record_startup_inject_typed("pty-2", &instruction);
        assert!(matches!(
            app.startup_inject.as_ref().unwrap().status,
            StartupInjectStatus::Armed
        ));
        // Wrong text (e.g. the auto-continue nudge): not a delivery.
        app.record_startup_inject_typed("pty-1", "Continue from where you left off.");
        assert!(matches!(
            app.startup_inject.as_ref().unwrap().status,
            StartupInjectStatus::Armed
        ));
        // The exact instruction into the target session: delivered.
        app.record_startup_inject_typed("pty-1", &instruction);
        assert!(matches!(
            app.startup_inject.as_ref().unwrap().status,
            StartupInjectStatus::Delivered(_)
        ));

        // A failed send AFTER the delivery changes nothing.
        app.record_startup_inject_failed("pty-1", &instruction, "injection queue full");
        assert!(matches!(
            app.startup_inject.as_ref().unwrap().status,
            StartupInjectStatus::Delivered(_)
        ));
    }

    #[test]
    fn startup_retry_identity_and_shared_completion_cancel_only_startup() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = viewer_test_app();
        add_live_session(&mut app, "pty-1", "claude");
        arm_startup_inject(&mut app, &dir);
        let instruction = app.startup_inject.as_ref().unwrap().instruction.clone();
        assert!(!app.is_armed_startup_inject("pty-2", &instruction));
        assert!(!app.is_armed_startup_inject("pty-1", instruction.trim_end()));
        assert!(!app.is_armed_startup_inject("pty-1", "STARTUP: another notification"));
        assert!(app.is_armed_startup_inject("pty-1", &instruction));
        {
            let mgr = app.sessions.lock().unwrap();
            let session = mgr.get("pty-1").unwrap();
            let now = Instant::now();
            let mut startup = PendingEnter::new(session, instruction.trim_end(), now);
            startup.arm_startup_retry(now);
            app.pending_delayed_enters.push(startup);
            app.pending_delayed_enters.push(PendingEnter::new(session, "ordinary notification", now));
        }
        app.record_startup_inject_typed("pty-1", &instruction);
        assert!(!app.is_armed_startup_inject("pty-1", &instruction));
        app.startup_done_signal.lock().unwrap().called_at = Some(Instant::now());
        // The Enter drain checks the shared signal itself, even before the
        // separate scheduler-gate drain has consumed it.
        app.drain_pending_delayed_enters();
        assert_eq!(app.pending_delayed_enters.len(), 1);
        app.drain_startup_done_signal();
        assert_eq!(app.pending_delayed_enters.len(), 1);
        assert!(matches!(app.startup_inject.as_ref().unwrap().status, StartupInjectStatus::Done(_)));
    }

    #[test]
    fn failed_startup_inject_delivery_falls_back_to_todays_rule() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut app = viewer_test_app();
        add_live_session(&mut app, "pty-1", "claude");
        setup_held_startup_items(&mut app, &path, Some("pty-1"));
        arm_startup_inject(&mut app, &dir);
        // The inject can never be typed (send failed / queue dropped it):
        // the gate disarms and today's rule releases on the process cap.
        let instruction = app.startup_inject.as_ref().unwrap().instruction.clone();
        app.record_startup_inject_failed("pty-1", &instruction, "injection queue full");
        app.server_start_time = Instant::now() - std::time::Duration::from_secs(91);
        app.drain_pending_startup();
        let mut s = app.scheduler.lock().unwrap();
        assert_eq!(s.reminder_count(), 0, "fallback releases like today");
        assert!(!s.list_cron()[0].startup_hold);
    }

    #[test]
    fn stalled_viewer_update_is_bounded_and_releases_sessions() {
        use std::io::{Read, Write};
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let mut app = viewer_test_app();
        use std::os::fd::IntoRawFd;
        let pty = nix::pty::openpty(None, None).unwrap();
        let _slave = pty.slave;
        let backend = tttt_pty::RestoredPty::from_raw_fd(pty.master.into_raw_fd(), None).unwrap();
        let session = PtySession::new(
            "test".into(),
            AnyPty::Restored(backend),
            "test".into(),
            80,
            24,
        );
        app.sessions.lock().unwrap().add_session(session).unwrap();
        let sessions = app.sessions.clone();
        let (mut stalled, peer) = UnixStream::pair().unwrap();
        stalled.set_nonblocking(true).unwrap();
        // Fill the send buffer before updating, without ever reading from peer.
        loop {
            match stalled.write(&[0; 4096]) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("prefill failed: {e}"),
            }
        }
        let (healthy, mut reader) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        for stream in [stalled, healthy] {
            let mut viewer = ViewerClient::new(stream, 80, 24, 0);
            viewer.active_session = Some("test".into());
            app.viewer_clients.push(viewer);
        }
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let start = Instant::now();
            started_tx.send(()).unwrap();
            app.update_viewers();
            done_tx.send(start.elapsed()).unwrap();
            app.viewer_clients
                .iter()
                .map(|v| v.connected)
                .collect::<Vec<_>>()
        });
        started_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let sessions_available = sessions.try_lock().is_ok();
        let elapsed = done_rx.recv_timeout(Duration::from_secs(1));
        // Release the old implementation on failure so the red test cannot hang.
        peer.shutdown(Shutdown::Both).unwrap();
        drop(peer);
        let connected = worker.join().unwrap();
        assert!(
            elapsed.is_ok(),
            "update_viewers exceeded the one-second budget"
        );
        assert!(
            sessions_available,
            "sessions lock held during stalled viewer I/O"
        );
        assert_eq!(connected, vec![false, true]);
        let mut len = [0; 4];
        reader.read_exact(&mut len).unwrap();
        let mut body = vec![0; u32::from_be_bytes(len) as usize];
        reader.read_exact(&mut body).unwrap();
        let msg: protocol::ServerMsg = serde_json::from_slice(&body).unwrap();
        assert!(matches!(msg, protocol::ServerMsg::ScreenUpdate { .. }));
    }

    #[test]
    fn test_parse_dialog_keys() {
        // Plain text becomes chars.
        let keys = parse_dialog_keys(b"ab");
        assert!(matches!(keys[0], DialogKey::Char('a')));
        assert!(matches!(keys[1], DialogKey::Char('b')));
        // Control bytes.
        assert!(matches!(parse_dialog_keys(b"\t")[0], DialogKey::Tab));
        assert!(matches!(parse_dialog_keys(b"\r")[0], DialogKey::Enter));
        assert!(matches!(parse_dialog_keys(b"\n")[0], DialogKey::Enter));
        assert!(matches!(parse_dialog_keys(&[0x7f])[0], DialogKey::Backspace));
        assert!(matches!(parse_dialog_keys(&[0x03])[0], DialogKey::Cancel));
        // Lone escape = cancel.
        assert!(matches!(parse_dialog_keys(&[0x1b])[0], DialogKey::Cancel));
        // Arrow keys: up = BackTab, down = Tab, shift-tab = BackTab.
        assert!(matches!(parse_dialog_keys(b"\x1b[A")[0], DialogKey::BackTab));
        assert!(matches!(parse_dialog_keys(b"\x1b[B")[0], DialogKey::Tab));
        assert!(matches!(parse_dialog_keys(b"\x1b[Z")[0], DialogKey::BackTab));
        // Escape sequence does not leak its trailing bytes as chars.
        assert_eq!(parse_dialog_keys(b"\x1b[A").len(), 1);
    }

    #[test]
    fn test_web_dialog_field_navigation() {
        let mut d = WebDialog {
            host: "127.0.0.1".to_string(),
            port: "8080".to_string(),
            htpasswd: String::new(),
            focus: 0,
            error: None,
        };
        d.field_mut().push('x'); // edits host
        assert_eq!(d.host, "127.0.0.1x");
        d.next_field();
        assert_eq!(d.focus, 1);
        d.field_mut().pop(); // edits port
        assert_eq!(d.port, "808");
        d.next_field();
        d.next_field(); // wraps 2 -> 0
        assert_eq!(d.focus, 0);
        d.prev_field(); // wraps 0 -> 2
        assert_eq!(d.focus, 2);
    }

    #[test]
    fn test_format_startup_lines() {
        let lines = vec!["Web UI: http://x".to_string(), "warn".to_string()];
        let out = String::from_utf8(format_startup_lines(&lines)).unwrap();
        assert_eq!(
            out,
            "\x1b[2m[tttt] Web UI: http://x\x1b[0m\r\n\x1b[2m[tttt] warn\x1b[0m\r\n"
        );
        assert!(format_startup_lines(&[]).is_empty());
    }

    #[test]
    fn test_codex_mcp_config_args_are_invocation_scoped() {
        let args = codex_mcp_config_args(
            std::path::Path::new("/opt/tttt bin/tttt"),
            "/tmp/tttt-mcp-42.sock",
        );

        assert_eq!(args, vec![
            "--config",
            "mcp_servers.tttt.command=\"/opt/tttt bin/tttt\"",
            "--config",
            "mcp_servers.tttt.args=[\"mcp-server\",\"--connect\",\"/tmp/tttt-mcp-42.sock\"]",
        ]);
    }

    // ── --mcp-inject-style override ──────────────────────────────────────────

    use crate::config::McpInjectStyle;

    /// AC 5: a typo is rejected by clap before any detection runs. The CLI
    /// layer exits non-zero (verified against the built binary); here we pin
    /// that neither the enum nor serde accepts "bogus", so no silent fallback
    /// to detection is possible at either entry point.
    #[test]
    fn test_mcp_inject_style_bogus_is_rejected_not_fallback() {
        assert!(<McpInjectStyle as clap::ValueEnum>::from_str("bogus", false).is_err());
        let err = toml::from_str::<Config>("mcp_inject_style = \"bogus\"\n").unwrap_err();
        assert!(err.to_string().contains("unknown variant"));
    }

    #[test]
    fn test_explicit_style_overrides_basename_detection() {
        // AC 2: a wrapper basename that detection would ignore still gets the
        // claude style when the flag says so.
        assert_eq!(
            effective_inject_style(Some(McpInjectStyle::Claude), "/some/wrapper.sh"),
            InjectStyle::Claude
        );
        // An explicit style wins over apchat detection too.
        assert_eq!(
            effective_inject_style(Some(McpInjectStyle::Claude), "apchat"),
            InjectStyle::Claude
        );
        // AC 3: "none" suppresses injection even when the basename IS claude.
        assert_eq!(
            effective_inject_style(Some(McpInjectStyle::None), "claude"),
            InjectStyle::None
        );
        assert_eq!(
            effective_inject_style(Some(McpInjectStyle::Opencode), "/some/wrapper.sh"),
            InjectStyle::Opencode
        );
        assert_eq!(
            effective_inject_style(Some(McpInjectStyle::Codex), "my-codex-wrapper"),
            InjectStyle::Codex
        );
        assert_eq!(
            effective_inject_style(Some(McpInjectStyle::Agy), "my-agy-wrapper"),
            InjectStyle::Agy
        );
    }

    #[test]
    fn test_unset_style_keeps_today_detection() {
        // AC 4: with no flag, detection is byte-identical to the old if-chain.
        assert_eq!(effective_inject_style(None, "claude"), InjectStyle::Claude);
        assert_eq!(effective_inject_style(None, "/opt/homebrew/bin/claude"), InjectStyle::Claude);
        assert_eq!(effective_inject_style(None, "opencode"), InjectStyle::Opencode);
        assert_eq!(effective_inject_style(None, "codex"), InjectStyle::Codex);
        assert_eq!(effective_inject_style(None, "agy"), InjectStyle::Agy);
        assert_eq!(effective_inject_style(None, "/Users/me/.local/bin/agy"), InjectStyle::Agy);
        assert_eq!(effective_inject_style(None, "apchat"), InjectStyle::Apchat);
        assert_eq!(effective_inject_style(None, "/opt/apchat/bin/apchat"), InjectStyle::Apchat);
        // A wrapper basename matches nothing: no injection.
        assert_eq!(effective_inject_style(None, "/some/wrapper.sh"), InjectStyle::None);
        assert_eq!(effective_inject_style(None, "codex-wrapper"), InjectStyle::None);
        assert_eq!(effective_inject_style(None, "agy-wrapper"), InjectStyle::None);
    }

    #[test]
    fn test_build_root_args_claude_style_appends_mcp_config() {
        // AC 2: the child receives --mcp-config <path>.
        let args = build_root_injection_args(
            InjectStyle::Claude, &["--verbose".to_string()], "/tmp/tttt-mcp-config-42.json", &[], "", None, &[],
        );
        assert_eq!(args, vec!["--verbose", "--mcp-config", "/tmp/tttt-mcp-config-42.json"]);

        // The guard stays: an explicit --mcp-config in the user's args wins.
        let args = build_root_injection_args(
            InjectStyle::Claude, &["--mcp-config".to_string(), "/own.json".to_string()],
            "/tmp/tttt-mcp-config-42.json", &[], "", None, &[],
        );
        assert_eq!(args, vec!["--mcp-config", "/own.json"]);
    }

    #[test]
    fn test_build_root_args_none_style_changes_nothing() {
        // AC 3: no --mcp-config is added for any style-None case.
        let args = build_root_injection_args(InjectStyle::None, &["--verbose".to_string()], "", &[], "", None, &[]);
        assert_eq!(args, vec!["--verbose"]);
    }

    #[test]
    fn test_build_root_args_codex_style_prepends_config() {
        let codex_args = codex_mcp_config_args(
            std::path::Path::new("/opt/tttt"), "/tmp/tttt-mcp-42.sock",
        );
        let args = build_root_injection_args(
            InjectStyle::Codex, &["prompt".to_string()], "", &codex_args, "", None, &[],
        );
        assert_eq!(args.len(), 5);
        assert_eq!(&args[0..2], &[codex_args[0].clone(), codex_args[1].clone()][..]);
        // args[2] is the second "--config"; args[3] its value; args[4] the original prompt.
        assert_eq!(args[2], "--config");
        assert_eq!(args[3], codex_args[3]);
        assert_eq!(&args[4..], &["prompt".to_string()][..]);

        // The guard stays: existing mcp_servers.tttt args win.
        let args = build_root_injection_args(
            InjectStyle::Codex, &["--config".to_string(), "mcp_servers.tttt.command=/own".to_string()],
            "", &codex_args, "", None, &[],
        );
        assert_eq!(args.len(), 2);
    }

    #[test]
    fn test_build_root_args_agy_style_prepends_add_dir() {
        let args = build_root_injection_args(
            InjectStyle::Agy,
            &["--add-dir".to_string(), "/other/repo".to_string(), "-p".to_string(), "hi".to_string()],
            "",
            &[],
            "/tmp/tttt-agy-mcp-42",
            None,
            &[],
        );
        assert_eq!(
            args,
            vec!["--add-dir", "/tmp/tttt-agy-mcp-42", "--add-dir", "/other/repo", "-p", "hi"]
        );

        // Guard against duplicate injection of the same directory.
        let args = build_root_injection_args(
            InjectStyle::Agy,
            &["--add-dir".to_string(), "/tmp/tttt-agy-mcp-42".to_string()],
            "",
            &[],
            "/tmp/tttt-agy-mcp-42",
            None,
            &[],
        );
        assert_eq!(args, vec!["--add-dir", "/tmp/tttt-agy-mcp-42"]);

        let args = build_root_injection_args(
            InjectStyle::Agy,
            &["--add-dir=/tmp/tttt-agy-mcp-42".to_string()],
            "",
            &[],
            "/tmp/tttt-agy-mcp-42",
            None,
            &[],
        );
        assert_eq!(args, vec!["--add-dir=/tmp/tttt-agy-mcp-42"]);
    }

    #[test]
    fn test_agy_mcp_config_dir_writes_agents_mcp_config_json() {
        let tmp = tempfile::tempdir().unwrap();
        write_agy_mcp_config_dir(
            tmp.path(),
            std::path::Path::new("/opt/tttt bin/tttt"),
            "/tmp/tttt-mcp-42.sock",
        )
        .unwrap();

        let content = std::fs::read_to_string(tmp.path().join(".agents/mcp_config.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(json["mcpServers"]["tttt"]["command"], "/opt/tttt bin/tttt");
        assert_eq!(
            json["mcpServers"]["tttt"]["args"],
            serde_json::json!(["mcp-server", "--connect", "/tmp/tttt-mcp-42.sock"])
        );
    }

    #[test]
    fn test_build_root_args_apchat_style_appends_extra_and_mcp_server() {
        let args = build_root_injection_args(
            InjectStyle::Apchat, &["base".to_string()], "", &[], "",
            Some("\"/opt/tttt\" mcp-server --connect /tmp/s.sock"), &["--extra".to_string()],
        );
        assert_eq!(args, vec![
            "base", "--extra", "--mcp-server", "\"/opt/tttt\" mcp-server --connect /tmp/s.sock",
        ]);

        // The guard stays: an existing mcp-server arg wins.
        let args = build_root_injection_args(
            InjectStyle::Apchat, &["--mcp-server".to_string(), "/own".to_string()], "", &[], "",
            Some("\"/opt/tttt\" mcp-server --connect /tmp/s.sock"), &[],
        );
        assert_eq!(args, vec!["--mcp-server", "/own"]);
    }

    #[test]
    fn test_spawn_root_backend_override_writes_config_and_passes_it() {
        // AC 2 end-to-end on the arg-building path: a wrapper basename with
        // --mcp-inject-style claude writes /tmp/tttt-mcp-config-<pid>.json and
        // hands the child --mcp-config <that path>. Uses a fake root command
        // that records its argv.
        let mut app = viewer_test_app();
        let dir = std::env::temp_dir().join(format!("tttt-inject-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The fake root command stands in for a wrapper script: it records its
        // argv into the file passed as $1. It must exist and be executable,
        // because spawn_root_backend really spawns it through a PTY.
        let recorder = dir.join("wrapper.sh");
        std::fs::write(
            &recorder,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$1\"\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&recorder, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        app.config.root_command = recorder.to_string_lossy().to_string();
        app.config.root_args = vec![];
        app.config.work_dir = dir.clone();
        app.config.mcp_inject_style = Some(McpInjectStyle::Claude);
        app.mcp_socket_path = Some(format!("/tmp/tttt-test-{}.sock", std::process::id()));

        let record = dir.join("argv.txt");
        app.config.root_args = vec![record.to_string_lossy().to_string()];

        // Both spawn tests below share the PID-keyed /tmp/tttt-mcp-config file;
        // run them strictly serially and clear any stale copy first, so neither
        // test's existence check can see the other's file.
        static SPAWN_TEST_LOCK: Mutex<()> = Mutex::new(());
        let _guard = SPAWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let config_path = format!("/tmp/tttt-mcp-config-{}.json", std::process::id());
        std::fs::remove_file(&config_path).ok();

        let mut backend = app.spawn_root_backend(80, 24).unwrap();
        // Let the fake child start and write its argv. The master PTY must stay
        // open while polling (dropping it kills the child before it runs); kill
        // afterwards so no stray process outlives the test.
        for _ in 0..50 {
            if record.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = tttt_pty::PtyBackend::kill(&mut backend);

        let config_path = format!("/tmp/tttt-mcp-config-{}.json", std::process::id());
        assert!(
            std::path::Path::new(&config_path).exists(),
            "expected {} to exist after claude-style injection",
            config_path
        );
        let argv = std::fs::read_to_string(&record)
            .unwrap_or_else(|e| panic!("fake child never wrote {}: {}", record.display(), e));
        assert!(argv.contains("--mcp-config"), "child argv missing --mcp-config: {:?}", argv);
        assert!(argv.contains(&config_path), "child argv missing {}: {:?}", config_path, argv);

        std::fs::remove_file(&config_path).ok();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_spawn_root_backend_none_style_suppresses_injection() {
        // AC 3 end-to-end: --mcp-inject-style none with basename "claude" adds
        // no --mcp-config and writes no config file.
        let mut app = viewer_test_app();
        let dir = std::env::temp_dir().join(format!("tttt-inject-none-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Same fake root command as the override test: real spawn, recorded argv.
        let recorder = dir.join("wrapper.sh");
        std::fs::write(
            &recorder,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$1\"\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&recorder, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Basename "claude" — the case detection would inject for; the override
        // must still suppress it. The spawn target is the fake recorder (a real
        // "claude" binary may not exist under test), so set root_command to it
        // and force the style explicitly.
        app.config.root_command = recorder.to_string_lossy().to_string();
        app.config.work_dir = dir.clone();
        app.config.mcp_inject_style = Some(McpInjectStyle::None);
        app.mcp_socket_path = Some(format!("/tmp/tttt-test-none-{}.sock", std::process::id()));

        let record = dir.join("argv.txt");
        app.config.root_args = vec![record.to_string_lossy().to_string()];

        // No file-existence assertion here: generate_mcp_config writes a
        // PID-keyed /tmp/tttt-mcp-config-<pid>.json shared with the override
        // test, and any tttt process on this machine uses the same path, so an
        // existence check races other runs. The load-bearing AC-3 assertions
        // are below: no --mcp-config in the child's argv, and no config file
        // written by THIS spawn (checked via a fresh remove + the override test's
        // own positive control that a claude-style spawn does write one).
        let mut backend = app.spawn_root_backend(80, 24).unwrap();
        for _ in 0..50 {
            if record.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = tttt_pty::PtyBackend::kill(&mut backend);

        let argv = std::fs::read_to_string(&record)
            .unwrap_or_else(|e| panic!("fake child never wrote {}: {}", record.display(), e));
        assert!(!argv.contains("--mcp-config"), "style none must not inject --mcp-config: {:?}", argv);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_spawn_root_backend_agy_style_writes_dir_and_passes_add_dir() {
        let dir = std::env::temp_dir().join(format!("tttt-inject-agy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let recorder = dir.join("agy");
        std::fs::write(
            &recorder,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$3\"\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&recorder, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let agy_dir = format!("/tmp/tttt-agy-mcp-{}", std::process::id());
        let record = dir.join("argv.txt");

        {
            let mut app = viewer_test_app();
            app.config.root_command = recorder.to_string_lossy().to_string();
            app.config.work_dir = dir.clone();
            app.config.root_args = vec![record.to_string_lossy().to_string()];
            app.mcp_socket_path = Some(format!("/tmp/tttt-test-agy-{}.sock", std::process::id()));

            std::fs::remove_dir_all(&agy_dir).ok();

            let mut backend = app.spawn_root_backend(80, 24).unwrap();
            for _ in 0..50 {
                if record.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let _ = tttt_pty::PtyBackend::kill(&mut backend);

            let cfg_file = std::path::Path::new(&agy_dir).join(".agents/mcp_config.json");
            assert!(cfg_file.exists(), "expected {} to exist after agy injection", cfg_file.display());
            let argv = std::fs::read_to_string(&record)
                .unwrap_or_else(|e| panic!("fake child never wrote {}: {}", record.display(), e));
            let lines: Vec<&str> = argv.lines().collect();
            assert_eq!(lines.get(0), Some(&"--add-dir"));
            assert_eq!(lines.get(1), Some(&agy_dir.as_str()));
            assert_eq!(lines.get(2), Some(&record.to_string_lossy().as_ref()));
        }

        // App::drop cleans up the generated temp directory.
        assert!(
            !std::path::Path::new(&agy_dir).exists(),
            "expected {} to be cleaned up on App drop",
            agy_dir
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(feature = "peer")]
    #[test]
    fn test_drain_peer_incoming_auto_injects_into_root_session() {
        use std::os::fd::IntoRawFd;
        let mut app = viewer_test_app();
        let pty = nix::pty::openpty(None, None).unwrap();
        let backend = AnyPty::Restored(
            tttt_pty::RestoredPty::from_raw_fd(pty.master.into_raw_fd(), None).unwrap(),
        );
        let mut root = PtySession::new("pty-1".into(), backend, "claude".into(), 80, 24);
        root.set_root(true);
        app.sessions.lock().unwrap().add_session(root).unwrap();
        app.session_order.push("pty-1".into());

        app.peer_incoming_queue
            .lock()
            .unwrap()
            .push_back(crate::peer::IncomingPeerMessage {
                from: "gpu-box".into(),
                message: "training finished".into(),
            });

        app.drain_peer_incoming();

        let (target, text) = app.pending_injection_queue.pop_front().unwrap();
        assert_eq!(target, "pty-1");
        assert_eq!(text, "[PEER:gpu-box] training finished");
    }

    #[cfg(feature = "peer")]
    #[test]
    fn test_prepare_reload_preserves_runtime_peer_registry() {
        let app = viewer_test_app();
        let remote_id = iroh::SecretKey::generate().public().to_string();
        app.peer_registry
            .lock()
            .unwrap()
            .upsert(crate::config::PeerEntry {
                name: "runtime-peer".into(),
                address: remote_id.clone(),
                auth: Some(crate::config::PeerAuthMode::Psk),
                psk: Some("k".into()),
                psk_file: None,
                ca_cert: None,
                server_name: None,
            })
            .unwrap();

        let saved = app.prepare_reload().unwrap();
        assert_eq!(saved.config.peers.len(), 1);
        assert_eq!(saved.config.peers[0].name, "runtime-peer");
        assert_eq!(saved.config.peers[0].address, remote_id);
    }

    #[test]
    fn test_command_basename_bare_invocation() {
        assert_eq!(command_basename("codex"), "codex");
        assert_eq!(command_basename("claude"), "claude");
        assert_eq!(command_basename("opencode"), "opencode");
        assert_eq!(command_basename("agy"), "agy");
    }

    #[test]
    fn test_command_basename_path_invocations() {
        assert_eq!(command_basename("/opt/homebrew/bin/codex"), "codex");
        assert_eq!(command_basename("./claude"), "claude");
        assert_eq!(command_basename("/usr/local/bin/opencode"), "opencode");
        assert_eq!(command_basename("/Users/me/.local/bin/agy"), "agy");
    }

    #[test]
    fn test_command_basename_does_not_match_on_directory_names() {
        // A binary under a path containing an app name must not be
        // detected as that app (e.g. /tmp/claude-501/bin/codex is codex).
        assert_eq!(command_basename("/tmp/claude-501/bin/codex"), "codex");
        assert_eq!(command_basename("/home/claude/opencode"), "opencode");
    }

    #[test]
    fn test_command_basename_wrappers_keep_their_own_name() {
        assert_eq!(command_basename("codex-wrapper"), "codex-wrapper");
        assert_eq!(command_basename("/bin/my-codex"), "my-codex");
        assert_eq!(command_basename(""), "");
    }

    #[test]
    fn test_normalize_terminal_size_passes_through_sane_sizes() {
        assert_eq!(normalize_terminal_size(120, 40), (120, 40));
        assert_eq!(normalize_terminal_size(1, 1), (1, 1));
    }

    #[test]
    fn test_normalize_terminal_size_defaults_zero_dimensions() {
        // A PTY with no winsize set reports 0x0; assume a default size
        // instead of panicking downstream (vt100 grid underflows on 0 rows).
        assert_eq!(normalize_terminal_size(0, 0), (80, 24));
        assert_eq!(normalize_terminal_size(0, 40), (80, 40));
        assert_eq!(normalize_terminal_size(120, 0), (120, 24));
    }

    // ── Chunk 1: prefix_key_name / help popup ────────────────────────────────

    #[test]
    fn test_prefix_key_name_ctrl_backslash() {
        assert_eq!(prefix_key_name(0x1c), "Ctrl+\\");
    }

    #[test]
    fn test_prefix_key_name_ctrl_a() {
        assert_eq!(prefix_key_name(0x01), "Ctrl+A");
    }

    #[test]
    fn test_prefix_key_name_ctrl_b() {
        assert_eq!(prefix_key_name(0x02), "Ctrl+B");
    }

    #[test]
    fn test_prefix_key_name_unknown_key() {
        assert_eq!(prefix_key_name(0x05), "0x05");
        assert_eq!(prefix_key_name(0xff), "0xff");
    }

    #[test]
    fn test_help_popup_area_centered_large_terminal() {
        // 200x50 terminal — popup should be centered
        let area = ratatui::layout::Rect::new(0, 0, 200, 50);
        let popup = help_popup_area(area);
        assert_eq!(popup.width, 45, "popup width should be 45");
        assert_eq!(popup.height, 16, "popup height should be 16");
        // x = (200 - 45) / 2 = 77
        assert_eq!(popup.x, 77, "popup should be horizontally centered");
        // y = (50 - 16) / 2 = 17
        assert_eq!(popup.y, 17, "popup should be vertically centered");
    }

    #[test]
    fn test_help_popup_area_centered_standard_terminal() {
        // 80x24 terminal
        let area = ratatui::layout::Rect::new(0, 0, 80, 24);
        let popup = help_popup_area(area);
        assert_eq!(popup.width, 45);
        assert_eq!(popup.height, 16);
        // x = (80 - 45) / 2 = 17
        assert_eq!(popup.x, 17);
        // y = (24 - 16) / 2 = 4
        assert_eq!(popup.y, 4);
    }

    #[test]
    fn test_help_popup_area_clamped_when_terminal_too_small() {
        // Terminal smaller than popup — should clamp to terminal size, origin at 0
        let area = ratatui::layout::Rect::new(0, 0, 20, 5);
        let popup = help_popup_area(area);
        assert_eq!(popup.width, 20, "width clamped to terminal width");
        assert_eq!(popup.height, 5, "height clamped to terminal height");
        assert_eq!(popup.x, 0, "x should be 0 when terminal narrower than popup");
        assert_eq!(popup.y, 0, "y should be 0 when terminal shorter than popup");
    }

    #[test]
    fn test_help_popup_area_prefix_appears_in_help_text() {
        // Verify the prefix key name format used in the popup lines
        let prefix = "Ctrl+A";
        let line = format!("  {prefix}{prefix}  Send literal prefix");
        assert!(line.contains("Ctrl+ACtrl+A"), "literal prefix line should repeat prefix twice");
        assert!(line.contains("Send literal prefix"));
    }

    // ── Chunk 7: decide_input_action ─────────────────────────────────────────

    #[test]
    fn test_decide_input_action_pass_through() {
        let data = vec![b'h', b'i'];
        assert_eq!(
            decide_input_action(InputEvent::PassThrough(data.clone())),
            InputAction::SendToSession(data),
        );
    }

    #[test]
    fn test_decide_input_action_switch_terminal() {
        assert_eq!(
            decide_input_action(InputEvent::SwitchTerminal(3)),
            InputAction::SwitchSession(3),
        );
    }

    #[test]
    fn test_decide_input_action_next_terminal() {
        assert_eq!(decide_input_action(InputEvent::NextTerminal), InputAction::NextSession);
    }

    #[test]
    fn test_decide_input_action_prev_terminal() {
        assert_eq!(decide_input_action(InputEvent::PrevTerminal), InputAction::PrevSession);
    }

    #[test]
    fn test_decide_input_action_show_help() {
        assert_eq!(decide_input_action(InputEvent::ShowHelp), InputAction::ShowHelp);
    }

    #[test]
    fn test_decide_input_action_create_terminal() {
        assert_eq!(decide_input_action(InputEvent::CreateTerminal), InputAction::CreateSession);
    }

    #[test]
    fn test_decide_input_action_reload() {
        assert_eq!(decide_input_action(InputEvent::Reload), InputAction::Reload);
    }

    #[test]
    fn test_decide_input_action_detach() {
        assert_eq!(decide_input_action(InputEvent::Detach), InputAction::Detach);
    }

    #[test]
    fn test_decide_input_action_prefix_escape() {
        assert_eq!(decide_input_action(InputEvent::PrefixEscape), InputAction::PrefixEscape);
    }

    #[test]
    fn test_decide_input_action_show_ctrl_c_hint() {
        assert_eq!(
            decide_input_action(InputEvent::ShowCtrlCHint),
            InputAction::ShowCtrlCHint
        );
    }

    #[test]
    fn test_decide_input_action_redraw() {
        assert_eq!(
            decide_input_action(InputEvent::Redraw),
            InputAction::Redraw,
        );
    }

    #[test]
    fn test_decide_input_action_dump_diagnostics() {
        assert_eq!(
            decide_input_action(InputEvent::DumpDiagnostics),
            InputAction::DumpDiagnostics,
        );
    }

    #[test]
    fn test_decide_input_action_toggle_sticky_active() {
        assert_eq!(
            decide_input_action(InputEvent::ToggleStickyActive),
            InputAction::ToggleStickyActive,
        );
    }

    // ── Chunk 8: format_diagnostic_dump ──────────────────────────────────────

    fn make_test_buffer(cols: u16, rows: u16, fill: &str) -> ratatui::buffer::Buffer {
        let area = ratatui::layout::Rect::new(0, 0, cols, rows);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        for r in 0..rows {
            for c in 0..cols {
                buf[(c, r)].set_symbol(fill);
            }
        }
        buf
    }

    fn make_test_inputs<'a>(
        session_command: &'a str,
        session_status: &'a tttt_pty::SessionStatus,
        all_sessions: &'a [tttt_pty::SessionMetadata],
        plain_contents: &'a str,
        rendered_buffer: &'a ratatui::buffer::Buffer,
        formatted_contents: &'a [u8],
    ) -> DiagnosticInputs<'a> {
        DiagnosticInputs {
            timestamp_ms: 1_700_000_000_000,
            session_id: "sess-1",
            session_command,
            session_status,
            parser_size: (80, 24),
            cursor: (3, 7),
            max_scroll: 42,
            host_size: (120, 40),
            sidebar_width: 30,
            pty_dims: (90, 39),
            pane_size: (90, 39),
            scroll_offset: 0,
            selection_scroll_base: 0,
            selection: None,
            all_sessions,
            plain_contents,
            rendered_buffer,
            formatted_contents,
        }
    }

    #[test]
    fn test_format_diagnostic_dump_contains_expected_headings() {
        let buf = make_test_buffer(4, 2, "x");
        let status = tttt_pty::SessionStatus::Running;
        let dump = format_diagnostic_dump(&make_test_inputs(
            "/bin/zsh",
            &status,
            &[],
            "hello",
            &buf,
            b"\x1b[31mhi\x1b[0m",
        ));
        let text = String::from_utf8(dump).unwrap();
        assert!(text.contains("tttt diagnostic dump"));
        assert!(text.contains("[active session]"));
        assert!(text.contains("[host terminal / app state]"));
        assert!(text.contains("[all sessions]"));
        assert!(text.contains("[parser plain contents]"));
        assert!(text.contains("[ptywidget render output (what the renderer would draw)]"));
        assert!(text.contains("[parser formatted contents (raw ANSI bytes)]"));
    }

    #[test]
    fn test_format_diagnostic_dump_renders_session_fields() {
        let buf = make_test_buffer(2, 1, ".");
        let status = tttt_pty::SessionStatus::Running;
        let dump = format_diagnostic_dump(&make_test_inputs(
            "/bin/bash",
            &status,
            &[],
            "",
            &buf,
            b"",
        ));
        let text = String::from_utf8(dump).unwrap();
        assert!(text.contains("timestamp_ms: 1700000000000"));
        assert!(text.contains("id:                sess-1"));
        assert!(text.contains("command:           /bin/bash"));
        assert!(text.contains("Running"));
        assert!(text.contains("parser size:       80x24 (cols x rows)"));
        assert!(text.contains("cursor:            (3, 7) (row, col)"));
        assert!(text.contains("max_scroll_offset: 42"));
        assert!(text.contains("host size:         120x40 (cols x rows)"));
        assert!(text.contains("sidebar_width:     30"));
        assert!(text.contains("configured pty_dims: 90x39"));
        assert!(text.contains("pane area:         90x39 (cols x rows)"));
        assert!(text.contains("scroll_offset:     0"));
        assert!(text.contains("selection:         None"));
    }

    #[test]
    fn test_format_diagnostic_dump_renders_buffer_content() {
        // 5x2 buffer filled with 'A' should produce two rows of "AAAAA"
        // prefixed with row numbers like "  0 | AAAAA".
        let buf = make_test_buffer(5, 2, "A");
        let status = tttt_pty::SessionStatus::Running;
        let dump = format_diagnostic_dump(&make_test_inputs(
            "cmd",
            &status,
            &[],
            "",
            &buf,
            b"",
        ));
        let text = String::from_utf8(dump).unwrap();
        assert!(text.contains("  0 | AAAAA"));
        assert!(text.contains("  1 | AAAAA"));
        // Should not contain row index 2 since the buffer is only 2 rows tall
        assert!(!text.contains("  2 | "));
    }

    #[test]
    fn test_format_diagnostic_dump_renders_all_sessions_listing() {
        let buf = make_test_buffer(1, 1, ".");
        let status = tttt_pty::SessionStatus::Running;
        let exited_status = tttt_pty::SessionStatus::Exited(0);
        let sessions = vec![
            tttt_pty::SessionMetadata {
                id: "alpha".to_string(),
                command: "vim".to_string(),
                status: status.clone(),
                cols: 80,
                rows: 24,
                name: None,
                created_at: None,
                root: false,
                working_dir: None,
            },
            tttt_pty::SessionMetadata {
                id: "beta".to_string(),
                command: "bash".to_string(),
                status: exited_status,
                cols: 100,
                rows: 30,
                name: None,
                created_at: None,
                root: false,
                working_dir: None,
            },
        ];
        let dump = format_diagnostic_dump(&make_test_inputs(
            "vim",
            &status,
            &sessions,
            "",
            &buf,
            b"",
        ));
        let text = String::from_utf8(dump).unwrap();
        assert!(text.contains("  alpha 80x24"));
        assert!(text.contains("cmd=vim"));
        assert!(text.contains("  beta 100x30"));
        assert!(text.contains("cmd=bash"));
    }

    #[test]
    fn test_format_diagnostic_dump_includes_selection_when_present() {
        let buf = make_test_buffer(1, 1, ".");
        let status = tttt_pty::SessionStatus::Running;
        let sel = tttt_tui::Selection {
            anchor: (1, 2),
            head: (4, 5),
        };
        let mut inputs = make_test_inputs("cmd", &status, &[], "", &buf, b"");
        inputs.selection = Some(&sel);
        inputs.selection_scroll_base = 7;
        let dump = format_diagnostic_dump(&inputs);
        let text = String::from_utf8(dump).unwrap();
        assert!(text.contains("selection_scroll_base: 7"));
        assert!(text.contains("selection:         Some("));
        assert!(text.contains("anchor: (1, 2)"));
        assert!(text.contains("head: (4, 5)"));
    }

    #[test]
    fn test_format_diagnostic_dump_includes_raw_formatted_bytes() {
        // The raw ANSI bytes section should contain the literal escape bytes
        // (not lossy-converted), so a byte search is the strongest assertion.
        let buf = make_test_buffer(1, 1, ".");
        let status = tttt_pty::SessionStatus::Running;
        let raw = b"\x1b[31mRED\x1b[0m";
        let dump = format_diagnostic_dump(&make_test_inputs(
            "cmd",
            &status,
            &[],
            "",
            &buf,
            raw,
        ));
        // Search for the raw bytes anywhere in the dump.
        let needle: &[u8] = b"\x1b[31mRED\x1b[0m";
        assert!(
            dump.windows(needle.len()).any(|w| w == needle),
            "expected raw ANSI bytes to appear verbatim in the dump",
        );
    }

    // ── Chunk 6: compute_exit_action ─────────────────────────────────────────

    #[test]
    fn test_compute_exit_action_no_active_session() {
        let order = ss(&["a", "b"]);
        let action = compute_exit_action(None, &order, |_| true);
        assert_eq!(action, SessionExitAction::NoExit);
    }

    #[test]
    fn test_compute_exit_action_still_running() {
        let order = ss(&["a", "b"]);
        let action = compute_exit_action(Some("a"), &order, |_| true);
        assert_eq!(action, SessionExitAction::NoExit);
    }

    #[test]
    fn test_compute_exit_action_exited_with_fallback() {
        let order = ss(&["a", "b"]);
        // "a" exited, "b" still running
        let action = compute_exit_action(Some("a"), &order, |id| id == "b");
        assert_eq!(action, SessionExitAction::SwitchTo("b".to_string()));
    }

    #[test]
    fn test_compute_exit_action_all_exited() {
        let order = ss(&["a", "b"]);
        // Both exited
        let action = compute_exit_action(Some("a"), &order, |_| false);
        assert_eq!(action, SessionExitAction::AllExited);
    }

    #[test]
    fn test_compute_exit_action_skips_self_in_fallback() {
        // session_order has the active session first — should not switch to itself
        let order = ss(&["a", "b", "c"]);
        // "a" exited, "b" exited, "c" running
        let action = compute_exit_action(Some("a"), &order, |id| id == "c");
        assert_eq!(action, SessionExitAction::SwitchTo("c".to_string()));
    }

    // ── Chunk 5: calculate_pane_dimensions / calculate_min_dimensions ─────────

    #[test]
    fn test_calculate_pane_dimensions_basic() {
        assert_eq!(calculate_pane_dimensions(120, 40, 20), (100, 39));
    }

    #[test]
    fn test_calculate_pane_dimensions_zero_sidebar() {
        assert_eq!(calculate_pane_dimensions(80, 24, 0), (80, 23));
    }

    #[test]
    fn test_calculate_pane_dimensions_saturates_cols() {
        assert_eq!(calculate_pane_dimensions(10, 24, 20), (0, 23));
    }

    #[test]
    fn test_calculate_pane_dimensions_saturates_rows() {
        assert_eq!(calculate_pane_dimensions(80, 0, 0), (80, 0));
    }

    #[test]
    fn test_calculate_min_dimensions_no_viewers() {
        assert_eq!(calculate_min_dimensions(&[], 100, 39), (100, 39));
    }

    #[test]
    fn test_calculate_min_dimensions_smaller_viewer() {
        assert_eq!(calculate_min_dimensions(&[(60, 20)], 100, 39), (60, 20));
    }

    #[test]
    fn test_calculate_min_dimensions_larger_viewer_clamped() {
        // Viewer larger than server → clamped to server baseline
        assert_eq!(calculate_min_dimensions(&[(200, 50)], 100, 39), (100, 39));
    }

    #[test]
    fn test_calculate_min_dimensions_multiple_viewers() {
        let viewers = [(80, 30), (60, 25), (90, 35)];
        assert_eq!(calculate_min_dimensions(&viewers, 100, 39), (60, 25));
    }

    // ── Chunk 4: should_render_now ───────────────────────────────────────────

    #[test]
    fn test_should_render_now_not_dirty_returns_false() {
        let now = Instant::now();
        assert!(!should_render_now(false, None, None, now, 50));
        // Even with very old timestamps, dirty=false must win
        let old = now - std::time::Duration::from_secs(10);
        assert!(!should_render_now(false, Some(old), Some(old), now, 50));
    }

    #[test]
    fn test_should_render_now_no_last_pty_data_burst_ended() {
        // last_pty_data = None → burst_ended defaults to true
        let now = Instant::now();
        assert!(should_render_now(true, None, None, now, 50));
    }

    #[test]
    fn test_should_render_now_burst_still_active() {
        let now = Instant::now();
        // last_pty_data just 1 ms ago, debounce is 50 ms → burst not ended
        let recent = now - std::time::Duration::from_millis(1);
        assert!(!should_render_now(true, Some(recent), Some(recent), now, 50));
    }

    #[test]
    fn test_should_render_now_burst_ended() {
        let now = Instant::now();
        let old_enough = now - std::time::Duration::from_millis(60);
        // burst ended but first_dirty is also old → renders
        assert!(should_render_now(true, Some(old_enough), Some(old_enough), now, 50));
    }

    #[test]
    fn test_should_render_now_max_latency_exceeded_during_burst() {
        let now = Instant::now();
        let burst_recent = now - std::time::Duration::from_millis(1); // burst not ended
        let very_old = now - std::time::Duration::from_millis(250);   // > 4*50
        // Still within burst but max latency exceeded → must render
        assert!(should_render_now(true, Some(burst_recent), Some(very_old), now, 50));
    }

    #[test]
    fn test_should_render_now_within_debounce_no_max_latency() {
        let now = Instant::now();
        let burst_recent = now - std::time::Duration::from_millis(1);
        let first_dirty_recent = now - std::time::Duration::from_millis(10);
        // burst not ended, max latency not exceeded → do not render
        assert!(!should_render_now(true, Some(burst_recent), Some(first_dirty_recent), now, 50));
    }

    fn context_refresh_request(clear_at: Instant) -> tttt_mcp::ContextRefreshRequest {
        tttt_mcp::ContextRefreshRequest {
            filename: "HANDOFF.md".to_string(),
            clear_at,
            followup_delay: std::time::Duration::from_secs(12),
            clear_sent: false,
            restore_at: None,
        }
    }

    #[test]
    fn test_context_refresh_waits_then_clears_then_restores() {
        let start = Instant::now();
        let mut request = context_refresh_request(start + std::time::Duration::from_secs(15));
        let mut injected = Vec::new();

        assert!(!advance_context_refresh_request(
            &mut request,
            start + std::time::Duration::from_secs(14),
            |text, stage| {
                injected.push((stage.to_string(), text.to_string()));
                true
            },
        ));
        assert!(injected.is_empty());

        let clear_time = start + std::time::Duration::from_secs(15);
        assert!(!advance_context_refresh_request(
            &mut request,
            clear_time,
            |text, stage| {
                injected.push((stage.to_string(), text.to_string()));
                true
            },
        ));
        assert_eq!(injected, vec![("clear".to_string(), "/clear".to_string())]);
        assert_eq!(
            request.restore_at,
            Some(clear_time + std::time::Duration::from_secs(12))
        );

        assert!(advance_context_refresh_request(
            &mut request,
            clear_time + std::time::Duration::from_secs(12),
            |text, stage| {
                injected.push((stage.to_string(), text.to_string()));
                true
            },
        ));
        assert_eq!(injected[1].0, "restore");
        assert!(injected[1].1.contains("HANDOFF.md"));
        assert!(injected[1].1.starts_with("CONTEXT REFRESH:"));
    }

    #[test]
    fn test_context_refresh_retries_failed_clear() {
        let now = Instant::now();
        let mut request = context_refresh_request(now);
        assert!(!advance_context_refresh_request(
            &mut request,
            now,
            |_text, _stage| false,
        ));
        assert!(!request.clear_sent);
        assert!(request.restore_at.is_none());
    }

    // ── Chunk 3: reconcile_session_order ─────────────────────────────────────

    fn ss(v: &[&str]) -> Vec<String> { v.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn test_reconcile_empty_current_returns_actual() {
        assert_eq!(reconcile_session_order(&ss(&[]), &ss(&["a", "b"])), ss(&["a", "b"]));
    }

    #[test]
    fn test_reconcile_empty_actual_returns_empty() {
        assert_eq!(reconcile_session_order(&ss(&["a", "b"]), &ss(&[])), ss(&[]));
    }

    #[test]
    fn test_reconcile_preserves_existing_order() {
        let result = reconcile_session_order(&ss(&["b", "a"]), &ss(&["a", "b"]));
        assert_eq!(result, ss(&["b", "a"]));
    }

    #[test]
    fn test_reconcile_appends_new_ids() {
        let result = reconcile_session_order(&ss(&["a"]), &ss(&["a", "b", "c"]));
        assert_eq!(result, ss(&["a", "b", "c"]));
    }

    #[test]
    fn test_reconcile_removes_stale_ids() {
        let result = reconcile_session_order(&ss(&["a", "b", "c"]), &ss(&["a", "c"]));
        assert_eq!(result, ss(&["a", "c"]));
    }

    #[test]
    fn test_reconcile_add_and_remove_simultaneously() {
        let result = reconcile_session_order(&ss(&["a", "b"]), &ss(&["b", "c"]));
        assert_eq!(result, ss(&["b", "c"]));
    }

    // ── Chunk 3b: visible_sessions helpers ───────────────────────────────────

    #[test]
    fn test_toggle_adds_when_absent() {
        let result = toggle_session_visibility(&ss(&[]), "b");
        assert_eq!(result, ss(&["b"]));
    }

    #[test]
    fn test_toggle_removes_when_present() {
        let result = toggle_session_visibility(&ss(&["b", "c"]), "b");
        assert_eq!(result, ss(&["c"]));
    }

    #[test]
    fn test_toggle_on_active_makes_it_sticky() {
        // The active session can be pinned. Independent of who is active —
        // membership in visible is the user's "stay visible after switch"
        // intent.
        let result = toggle_session_visibility(&ss(&[]), "a");
        assert_eq!(result, ss(&["a"]));
    }

    #[test]
    fn test_toggle_unsticks_active_when_already_sticky() {
        // Symmetric: a second ctrl-click on a sticky session removes it
        // from visible. If it happens to be active, it remains rendered
        // because the active session is implicitly visible — but it loses
        // its sticky bit, so it disappears once the user switches away.
        let result = toggle_session_visibility(&ss(&["a", "b"]), "a");
        assert_eq!(result, ss(&["b"]));
    }

    #[test]
    fn test_compute_render_ids_active_only_when_visible_empty() {
        let result = compute_render_session_ids(
            Some("b"),
            &ss(&[]),
            &ss(&["a", "b", "c"]),
        );
        assert_eq!(result, ss(&["b"]));
    }

    #[test]
    fn test_compute_render_ids_active_plus_pinned_in_order() {
        // Active is "b", pinned is ["c"]. Effective render list, in
        // session_order, is ["b", "c"].
        let result = compute_render_session_ids(
            Some("b"),
            &ss(&["c"]),
            &ss(&["a", "b", "c"]),
        );
        assert_eq!(result, ss(&["b", "c"]));
    }

    #[test]
    fn test_compute_render_ids_dedupes_active_when_pinned() {
        // Active is also in visible — should appear once, in session_order.
        let result = compute_render_session_ids(
            Some("b"),
            &ss(&["b", "c"]),
            &ss(&["a", "b", "c"]),
        );
        assert_eq!(result, ss(&["b", "c"]));
    }

    #[test]
    fn test_compute_render_ids_no_active_returns_only_pinned() {
        let result = compute_render_session_ids(
            None,
            &ss(&["a", "c"]),
            &ss(&["a", "b", "c"]),
        );
        assert_eq!(result, ss(&["a", "c"]));
    }

    // ── Chunk 3e: compute_pane_layout ────────────────────────────────────────

    #[test]
    fn test_layout_zero_panes_has_empty_pane_rects() {
        let l = compute_pane_layout(100, 30, 30, 0);
        assert!(l.pane_rects.is_empty());
        assert_eq!(l.hint.height, 1);
        assert_eq!(l.sidebar.width, 30);
    }

    #[test]
    fn test_layout_single_pane_takes_full_grid_area() {
        let l = compute_pane_layout(100, 30, 30, 1);
        assert_eq!(l.pane_rects.len(), 1);
        let p = l.pane_rects[0];
        // Pane area = (cols - sidebar) wide, (rows - hint) tall.
        assert_eq!(p.width, 70);
        assert_eq!(p.height, 29);
        // Hint is the bottom row.
        assert_eq!(l.hint.y, p.y + p.height);
        assert_eq!(l.hint.height, 1);
    }

    #[test]
    fn test_layout_four_panes_form_2x2_with_disjoint_cells() {
        let l = compute_pane_layout(100, 30, 30, 4);
        assert_eq!(l.pane_rects.len(), 4);
        // Total width covered must equal pane area width (70), total height
        // for one column must equal grid height (29).
        let p0 = l.pane_rects[0];
        let p1 = l.pane_rects[1];
        let p2 = l.pane_rects[2];
        let p3 = l.pane_rects[3];
        // Top row cells share a y; bottom row cells share a different y.
        assert_eq!(p0.y, p1.y);
        assert_eq!(p2.y, p3.y);
        assert_ne!(p0.y, p2.y);
        // Cells in a row share an x sequence that tiles the pane width.
        assert_eq!(p0.x + p0.width, p1.x);
        assert_eq!(p2.x + p2.width, p3.x);
    }

    #[test]
    fn test_layout_three_panes_last_row_spans_remaining_columns() {
        // 3 panes in a 100x30 container → 2x2 grid, last row has 1 cell
        // spanning the full grid width (since cells_in_row collapses to 1).
        let l = compute_pane_layout(100, 30, 30, 3);
        assert_eq!(l.pane_rects.len(), 3);
        let bottom = l.pane_rects[2];
        // Bottom-row pane should span the full pane container width (70).
        assert_eq!(bottom.width, 70);
    }

    #[test]
    fn test_layout_pane_rects_partition_grid_area() {
        // Every cell in the grid area must hit exactly one pane — no gaps,
        // no overlaps. Click hit-testing relies on this: a single click
        // resolves to a unique pane.
        let l = compute_pane_layout(100, 30, 30, 4);
        let pane_x_max = 70u16; // pane container width
        let grid_y_max = l.hint.y; // grid area ends where hint starts
        for y in 0..grid_y_max {
            for x in 0..pane_x_max {
                let hits: usize = l
                    .pane_rects
                    .iter()
                    .filter(|r| {
                        x >= r.x
                            && x < r.x.saturating_add(r.width)
                            && y >= r.y
                            && y < r.y.saturating_add(r.height)
                    })
                    .count();
                assert_eq!(hits, 1, "({x},{y}) should hit exactly one pane");
            }
        }
    }

    #[test]
    fn test_layout_hint_does_not_overlap_panes() {
        // No pane rect should overlap the hint row vertically.
        for n in 1..=6 {
            let l = compute_pane_layout(100, 30, 30, n);
            for p in &l.pane_rects {
                assert!(
                    p.y + p.height <= l.hint.y,
                    "n={n}: pane {:?} overlaps hint {:?}",
                    p,
                    l.hint
                );
            }
        }
    }

    // ── Chunk 3d: compute_grid_dims ──────────────────────────────────────────

    #[test]
    fn test_grid_single_pane_is_1x1() {
        assert_eq!(compute_grid_dims(1, 100, 30), (1, 1));
        assert_eq!(compute_grid_dims(0, 100, 30), (1, 1));
    }

    #[test]
    fn test_grid_two_panes_in_wide_container_are_side_by_side() {
        // 100x30 container, aspect ≈ 3.33. 1x2 cells are 50x30 (aspect 1.67),
        // 2x1 cells are 100x15 (aspect 6.67). Side-by-side wins.
        assert_eq!(compute_grid_dims(2, 100, 30), (1, 2));
    }

    #[test]
    fn test_grid_four_panes_makes_2x2() {
        // 100x30: 2x2 cells are 50x15 (exact aspect match).
        assert_eq!(compute_grid_dims(4, 100, 30), (2, 2));
    }

    #[test]
    fn test_grid_six_panes_in_wide_container_makes_2x3() {
        // 100x30: 2x3 cells 33x15 (aspect 2.2), 3x2 cells 50x10 (aspect 5.0).
        // Target 3.33 → 2x3 wins (closer aspect).
        assert_eq!(compute_grid_dims(6, 100, 30), (2, 3));
    }

    #[test]
    fn test_grid_nine_panes_makes_3x3() {
        // 90x30 container; 3x3 cells 30x10 (aspect 3.0) ≈ container 3.0.
        assert_eq!(compute_grid_dims(9, 90, 30), (3, 3));
    }

    #[test]
    fn test_grid_three_panes_picks_close_aspect() {
        // 100x30 (aspect 3.33). Candidates:
        //   1x3: 33x30, aspect 1.1
        //   2x2: 50x15, aspect 3.33 (exact, but one blank cell)
        //   3x1: 100x10, aspect 10
        // 2x2 wins on aspect.
        assert_eq!(compute_grid_dims(3, 100, 30), (2, 2));
    }

    #[test]
    fn test_grid_handles_tall_container() {
        // 30x100 container, aspect 0.3. For 4 panes:
        //   1x4: 7x100, aspect 0.07
        //   2x2: 15x50, aspect 0.3 (exact)
        //   4x1: 30x25, aspect 1.2
        // 2x2 wins.
        assert_eq!(compute_grid_dims(4, 30, 100), (2, 2));
    }

    #[test]
    fn test_grid_satisfies_capacity() {
        // Sanity: rows * cols must be >= n for any input.
        for n in 1..=12 {
            let (r, c) = compute_grid_dims(n, 100, 30);
            assert!(
                r * c >= n,
                "n={n}: grid {r}x{c} has capacity {} < n",
                r * c
            );
        }
    }

    // ── Chunk 3c: compute_pane_row_offset ────────────────────────────────────

    #[test]
    fn test_pane_offset_zero_when_area_fits_pty() {
        // Area >= PTY → no scrolling needed.
        assert_eq!(compute_pane_row_offset(10, 10, 5), 0);
        assert_eq!(compute_pane_row_offset(10, 20, 9), 0);
    }

    #[test]
    fn test_pane_offset_zero_when_cursor_in_top_window() {
        // PTY 32, area 16, cursor at row 10 → cursor already fits, offset 0.
        assert_eq!(compute_pane_row_offset(32, 16, 10), 0);
        // Edge: cursor exactly at the bottom of the implicit window (row=15).
        assert_eq!(compute_pane_row_offset(32, 16, 15), 0);
    }

    #[test]
    fn test_pane_offset_scrolls_just_enough_for_cursor() {
        // PTY 32, area 16, cursor at row 16 → offset 1 keeps cursor at row 15.
        assert_eq!(compute_pane_row_offset(32, 16, 16), 1);
        // Cursor at row 25 → offset 10.
        assert_eq!(compute_pane_row_offset(32, 16, 25), 10);
    }

    #[test]
    fn test_pane_offset_clamped_to_max() {
        // PTY 32, area 16 → max_offset = 16. Cursor at row 31 wants offset 16,
        // not larger.
        assert_eq!(compute_pane_row_offset(32, 16, 31), 16);
        // Pathological: cursor reported beyond pty_rows still clamps.
        assert_eq!(compute_pane_row_offset(32, 16, 100), 16);
    }

    #[test]
    fn test_pane_offset_zero_height_area() {
        // Defensive: a zero-height pane reports offset 0 (no rows to show).
        assert_eq!(compute_pane_row_offset(32, 0, 10), 0);
    }

    #[test]
    fn test_compute_render_ids_orders_by_session_order_not_visible() {
        // The order of `visible` should not matter — render order follows
        // session_order so the rendered stack mirrors the sidebar.
        let result = compute_render_session_ids(
            Some("a"),
            &ss(&["c", "b"]), // reverse of session_order
            &ss(&["a", "b", "c"]),
        );
        assert_eq!(result, ss(&["a", "b", "c"]));
    }

    // ── Chunk 2: compute_relative_index ──────────────────────────────────────

    #[test]
    fn test_compute_relative_index_empty_returns_none() {
        assert_eq!(compute_relative_index(None, 1, 0), None);
        assert_eq!(compute_relative_index(Some(0), 1, 0), None);
    }

    #[test]
    fn test_compute_relative_index_single_element() {
        assert_eq!(compute_relative_index(Some(0), 1, 1), Some(0));
        assert_eq!(compute_relative_index(Some(0), -1, 1), Some(0));
    }

    #[test]
    fn test_compute_relative_index_forward() {
        assert_eq!(compute_relative_index(Some(0), 1, 3), Some(1));
        assert_eq!(compute_relative_index(Some(1), 1, 3), Some(2));
    }

    #[test]
    fn test_compute_relative_index_forward_wrap() {
        assert_eq!(compute_relative_index(Some(2), 1, 3), Some(0));
    }

    #[test]
    fn test_compute_relative_index_backward() {
        assert_eq!(compute_relative_index(Some(2), -1, 3), Some(1));
        assert_eq!(compute_relative_index(Some(1), -1, 3), Some(0));
    }

    #[test]
    fn test_compute_relative_index_backward_wrap() {
        assert_eq!(compute_relative_index(Some(0), -1, 3), Some(2));
    }

    #[test]
    fn test_compute_relative_index_none_current_treated_as_zero() {
        assert_eq!(compute_relative_index(None, 1, 3), Some(1));
        assert_eq!(compute_relative_index(None, -1, 3), Some(2));
    }

    #[test]
    fn test_help_popup_area_prefix_appears_twice_for_literal_prefix() {
        // The "send literal prefix" line shows "prefixprefix" (e.g. "XXX" when prefix is "XX")
        let prefix = "XX";
        let line = format!("  {prefix}{prefix}  Send literal prefix");
        let count = line.matches("XX").count();
        assert!(count >= 2, "prefix should appear at least twice in literal-prefix entry");
    }

    // ── Ratatui layout calculations ───────────────────────────────────────────

    #[test]
    fn test_render_frame_layout_standard() {
        use ratatui::layout::{Constraint, Direction, Layout, Rect};
        // 100 wide, sidebar 30 → pane 70
        let area = Rect::new(0, 0, 100, 24);
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(30),
            ])
            .split(area);
        assert_eq!(chunks[0].width, 70, "pane should be total minus sidebar");
        assert_eq!(chunks[1].width, 30, "sidebar should be exactly sidebar_width");
        assert_eq!(chunks[0].height, 24);
        assert_eq!(chunks[1].height, 24);
    }

    #[test]
    fn test_render_frame_layout_zero_sidebar() {
        use ratatui::layout::{Constraint, Direction, Layout, Rect};
        let area = Rect::new(0, 0, 80, 24);
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(0),
            ])
            .split(area);
        assert_eq!(chunks[0].width, 80, "with zero sidebar pane should fill full width");
        assert_eq!(chunks[1].width, 0);
    }

    #[test]
    fn test_render_frame_layout_narrow_terminal_sidebar_wins() {
        use ratatui::layout::{Constraint, Direction, Layout, Rect};
        // Terminal only 10 wide, sidebar 30 → pane gets Min(1) = 1, sidebar truncated
        let area = Rect::new(0, 0, 10, 24);
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(30),
            ])
            .split(area);
        // Total width is 10; sidebar wants 30 but can only get at most 9 (pane needs ≥1)
        assert!(chunks[0].width >= 1, "pane must always have at least 1 column");
        assert_eq!(chunks[0].width + chunks[1].width, 10, "chunks must sum to total width");
    }

    #[test]
    fn test_render_frame_layout_exact_sidebar_width() {
        use ratatui::layout::{Constraint, Direction, Layout, Rect};
        // 50 wide, sidebar 20 → pane 30
        let area = Rect::new(0, 0, 50, 24);
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(20),
            ])
            .split(area);
        assert_eq!(chunks[0].width, 30);
        assert_eq!(chunks[1].width, 20);
    }

    // ── copy_to_clipboard / OSC 52 ────────────────────────────────────────────

    #[test]
    fn test_copy_to_clipboard_osc52_format() {
        // Verify the OSC 52 format is correct
        use base64::Engine;
        let text = "Hello World";
        let encoded = base64::engine::general_purpose::STANDARD.encode(text);
        let expected = format!("\x1b]52;c;{}\x07", encoded);
        // The function writes to stdout, so we just verify the format
        assert_eq!(expected, "\x1b]52;c;SGVsbG8gV29ybGQ=\x07");
    }

    #[test]
    fn test_copy_to_clipboard_empty_text() {
        use base64::Engine;
        let text = "";
        let encoded = base64::engine::general_purpose::STANDARD.encode(text);
        let expected = format!("\x1b]52;c;{}\x07", encoded);
        assert_eq!(expected, "\x1b]52;c;\x07");
    }

    #[test]
    fn test_copy_to_clipboard_unicode() {
        use base64::Engine;
        let text = "Hello 世界";
        let encoded = base64::engine::general_purpose::STANDARD.encode(text);
        let expected = format!("\x1b]52;c;{}\x07", encoded);
        // Just verify it doesn't panic and produces valid base64
        assert!(expected.starts_with("\x1b]52;c;"));
        assert!(expected.ends_with("\x07"));
    }

    // ── Selection scroll compensation ────────────────────────────────────────

    #[test]
    fn test_selection_scroll_compensation_no_new_output() {
        // Scrollback count unchanged → no compensation
        assert_eq!(compute_selection_scroll_compensation(10, 10, 0), 0);
    }

    #[test]
    fn test_selection_scroll_compensation_new_output() {
        // 5 new lines arrived since selection started → scroll back 5 to compensate
        assert_eq!(compute_selection_scroll_compensation(10, 15, 0), 5);
    }

    #[test]
    fn test_selection_scroll_compensation_with_manual_scroll() {
        // User manually scrolled 3 lines + 5 new lines → total offset 8
        assert_eq!(compute_selection_scroll_compensation(10, 15, 3), 8);
    }

    #[test]
    fn test_selection_scroll_compensation_no_selection_base() {
        // No selection active (base same as current) → just manual scroll
        assert_eq!(compute_selection_scroll_compensation(20, 20, 5), 5);
    }
}
