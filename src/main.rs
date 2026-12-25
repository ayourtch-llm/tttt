mod app;
mod attach;
mod compact_warn;
mod config;
pub mod ctl;
mod diag;
mod injected_enter;
#[cfg(feature = "peer")]
mod peer;
mod pending_input;
mod reload;
mod replay_tui;
mod schedule_persist;
mod web;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "tttt", about = "Autonomous multiagent terminal harness")]
struct Cli {
    /// Path to config file
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Command to run as root process (overrides config)
    #[arg(short = 'e', long)]
    command: Option<String>,

    /// Working directory
    #[arg(short, long)]
    workdir: Option<PathBuf>,

    /// Show full initial screen dump on exit (default: first 10 lines)
    #[arg(long)]
    full_dump: bool,

    /// Log user keystrokes (input events) to SQLite. WARNING: this records
    /// everything typed, including passwords. Disabled by default.
    #[arg(long)]
    danger_log_user_input_including_passwords: bool,

    /// Enable TUI control MCP tools (tui_switch, tui_get_info, tui_highlight)
    #[arg(long)]
    tui_tools: bool,

    /// Override how the tttt MCP server is injected into the root agent.
    /// By default the style is detected from the root command basename; this
    /// flag forces it instead (useful when launching through a wrapper script).
    /// "none" disables injection entirely. An invalid value is rejected at
    /// startup — there is no silent fallback to detection.
    #[arg(long, value_enum, value_name = "STYLE")]
    mcp_inject_style: Option<config::McpInjectStyle>,

    /// EXPERIMENTAL: enable the web UI and bind it to this HTTP port
    /// (e.g. 8080). The web console is experimental — use it only on
    /// trusted local networks or over a VPN, never on the open internet.
    #[arg(long)]
    http_port: Option<u16>,

    /// Host/address to bind the web UI HTTP server to (default: 127.0.0.1).
    /// Keep non-loopback binds within trusted local networks or VPNs.
    #[arg(long)]
    http_host: Option<String>,

    /// Serve the web UI over HTTPS. Generates a self-signed cert unless
    /// --tls-cert/--tls-key are supplied. (Web UI is experimental.)
    #[arg(long)]
    secure: bool,

    /// TLS certificate (PEM) for --secure
    #[arg(long)]
    tls_cert: Option<PathBuf>,

    /// TLS private key (PEM) for --secure
    #[arg(long)]
    tls_key: Option<PathBuf>,

    /// htpasswd file (username:hash lines) for web UI basic auth
    #[arg(long)]
    htpasswd: Option<PathBuf>,

    /// Access token for the web UI (auto-generated when binding a non-loopback address)
    #[arg(long)]
    token: Option<String>,

    /// On startup, once the root agent is ready, inject an instruction to
    /// read this file and follow it (e.g. handoff.md — the same file the
    /// context-refresh tool uses). Write the file idempotently: it may be
    /// injected again after every restart.
    #[arg(long)]
    inject_file: Option<PathBuf>,

    /// Opt-in: persist the cron/reminder set to this file (atomically, on
    /// every change) and restore it after a full restart. Without this flag
    /// crons and reminders stay in memory only, exactly as before.
    #[arg(long)]
    state_file: Option<PathBuf>,

    /// With --state-file: a reminder whose fire time passed while tttt was
    /// down by more than this many seconds is NOT fired; it is reported in a
    /// single "[missed while down]" inject instead. Default: 3600.
    #[arg(long)]
    late_reminder_max: Option<u64>,

    /// When Claude Code in the first terminal is about to auto-compact, ask it
    /// to write and commit a handoff file and refresh into it. Warns at 5% left
    /// unless another percentage is given (--compact-warn=3). Off by default;
    /// the tttt_compact_warn MCP tool changes it at runtime.
    #[arg(
        long,
        value_name = "PERCENT",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "5",
        value_parser = clap::value_parser!(u8).range(1..=100)
    )]
    compact_warn: Option<u8>,

    /// Name identifying this instance to remote peers (enables peer mode; default: hostname)
    #[cfg(feature = "peer")]
    #[arg(long)]
    peer_name: Option<String>,

    /// Optional UDP port to bind for the iroh peer-to-peer endpoint
    #[cfg(feature = "peer")]
    #[arg(long)]
    peer_port: Option<u16>,

    /// Optional bind host/IP for the iroh peer-to-peer UDP socket
    #[cfg(feature = "peer")]
    #[arg(long)]
    peer_host: Option<String>,

    /// Path to persist this instance's iroh Ed25519 secret key (keeps EndpointId stable)
    #[cfg(feature = "peer")]
    #[arg(long)]
    peer_secret_key: Option<PathBuf>,

    /// Relay mode for iroh peer-to-peer transport: default, disabled, or a custom https://... relay URL
    #[cfg(feature = "peer")]
    #[arg(long)]
    peer_relay: Option<String>,

    /// CA certificate PEM for mutual certificate peer authentication
    #[cfg(feature = "peer")]
    #[arg(long)]
    peer_ca: Option<PathBuf>,

    /// This instance's certificate PEM for mutual certificate peer authentication
    #[cfg(feature = "peer")]
    #[arg(long)]
    peer_cert: Option<PathBuf>,

    /// This instance's private key PEM for mutual certificate peer authentication
    #[cfg(feature = "peer")]
    #[arg(long)]
    peer_key: Option<PathBuf>,

    /// Pre-shared key for peer-to-peer authentication (prefer --peer-psk-file or TTTT_PEER_PSK)
    #[cfg(feature = "peer")]
    #[arg(long)]
    peer_psk: Option<String>,

    /// Path to a file containing the pre-shared key for peer-to-peer authentication
    #[cfg(feature = "peer")]
    #[arg(long)]
    peer_psk_file: Option<PathBuf>,

    /// Known remote peer as NAME=<ENDPOINT_ID_OR_TICKET> (repeatable; peers can also be added at runtime via MCP)
    #[cfg(feature = "peer")]
    #[arg(long = "peer", value_name = "NAME=ID_OR_TICKET")]
    peers: Vec<String>,

    /// Arguments to pass to the root command (after --)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    root_args: Vec<String>,

    #[command(subcommand)]
    subcommand: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run as an MCP proxy server (for integration with AI agents)
    /// Always connects to a running tttt instance via Unix socket.
    McpServer {
        /// Working directory for PTY sessions (when running standalone, not in proxy mode)
        #[arg(short, long)]
        workdir: Option<PathBuf>,

        /// Connect to a running tttt instance via Unix socket (proxy mode).
        /// When set, tool calls are forwarded to the TUI's shared SessionManager.
        #[arg(short, long)]
        connect: Option<String>,

        /// Use newline-delimited JSON framing instead of length-prefixed binary.
        /// Allows debugging with standard Unix tools (socat, jq, etc).
        #[arg(long)]
        debug_protocol: bool,
    },

    /// Attach to a running tttt instance as a viewer
    Attach {
        /// Socket path (default: auto-detect from /tmp/tttt-*.sock)
        #[arg(short, long)]
        socket: Option<String>,
    },

    /// Replay a recorded terminal session
    Replay {
        /// Path to the SQLite database (default: from config)
        #[arg(short, long)]
        database: Option<std::path::PathBuf>,

        /// Session ID to open directly (default: show session list)
        #[arg(short, long)]
        session: Option<String>,
    },

    /// Replay a recorded session and report unhandled VT100/escape sequences
    Diag {
        /// Path to the SQLite database (default: from config)
        #[arg(short, long)]
        database: Option<std::path::PathBuf>,

        /// Session ID to analyse
        #[arg(short, long)]
        session: String,
    },

    /// CLI bridge for controlling a running tttt instance via MCP socket
    Ctl {
        #[command(subcommand)]
        command: ctl::CtlCommand,
    },

    /// Provision certificates and pre-shared keys for peer-to-peer tttt communication
    #[cfg(feature = "peer")]
    Peer {
        #[command(subcommand)]
        command: peer::PeerCommand,
    },
}

fn main() {
    // Check for restore mode FIRST — before parsing CLI args
    if let Ok(restore_file) = std::env::var(reload::RESTORE_ENV_VAR) {
        std::env::remove_var(reload::RESTORE_ENV_VAR);
        run_restored(&restore_file);
        return;
    }

    // argv[0] dispatch: if invoked as "tttt-ctl" (e.g. via symlink), run ctl mode
    if let Some(bin_name) = std::env::args()
        .next()
        .as_ref()
        .and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|n| n.to_str())
    {
        if bin_name == "tttt-ctl" {
            ctl::main();
        }
    }

    let cli = Cli::parse();

    match cli.subcommand {
        Some(Commands::McpServer {
            workdir,
            connect,
            debug_protocol,
        }) => {
            if let Some(socket_path) = connect {
                run_proxy_mcp_server(&socket_path, debug_protocol);
            } else {
                run_standalone_mcp_server(workdir);
            }
        }
        Some(Commands::Attach { socket }) => {
            run_attach(socket);
        }
        Some(Commands::Replay { database, session }) => {
            let db_path = database.unwrap_or_else(|| {
                config::Config::load_default().db_path
            });
            if let Err(e) = replay_tui::run_replay(&db_path, session.as_deref()) {
                eprintln!("Replay error: {}", e);
                std::process::exit(1);
            }
        }
        Some(Commands::Diag { database, session }) => {
            let db_path = database.unwrap_or_else(|| {
                config::Config::load_default().db_path
            });
            if let Err(e) = diag::run(&db_path, &session) {
                eprintln!("Diag error: {}", e);
                std::process::exit(1);
            }
        }
        Some(Commands::Ctl { command }) => {
            ctl::run_command(command);
        }
        #[cfg(feature = "peer")]
        Some(Commands::Peer { command }) => {
            peer::run_command(command);
        }
        None => {
            run_tui(cli);
        }
    }
}


fn run_tui(cli: Cli) {
    let mut config = match cli.config {
        Some(path) => config::Config::load(&path).unwrap_or_else(|e| {
            eprintln!("Warning: failed to load config {}: {}", path.display(), e);
            config::Config::default()
        }),
        None => config::Config::load_default(),
    };

    config.apply_env_overrides();

    if let Some(cmd) = cli.command {
        // Shell-style parsing: supports quotes and escapes
        // e.g., -e 'claude --prompt "hello world"' → ["claude", "--prompt", "hello world"]
        match shell_words::split(&cmd) {
            Ok(parts) if !parts.is_empty() => {
                config.root_command = parts[0].clone();
                config.root_args = parts[1..].to_vec();
            }
            _ => {
                config.root_command = cmd;
            }
        }
    }
    // Append any trailing arguments (after --)
    if !cli.root_args.is_empty() {
        config.root_args.extend(cli.root_args);
    }
    if let Some(dir) = cli.workdir {
        config.work_dir = dir;
    }
    if cli.danger_log_user_input_including_passwords {
        config.log_input = true;
    }
    if cli.tui_tools {
        config.tui_tools = true;
    }
    // Explicit MCP injection style overrides basename detection (and "none"
    // suppresses injection even when the basename would trigger it).
    if let Some(style) = cli.mcp_inject_style {
        config.mcp_inject_style = Some(style);
    }
    // Web UI settings (merged into config so they survive live reload)
    if let Some(p) = cli.http_port {
        config.http_port = Some(p);
    }
    if let Some(h) = cli.http_host {
        config.http_host = Some(h);
    }
    if cli.secure {
        config.secure = true;
    }
    if cli.tls_cert.is_some() {
        config.tls_cert = cli.tls_cert.clone();
    }
    if cli.tls_key.is_some() {
        config.tls_key = cli.tls_key.clone();
    }
    if cli.htpasswd.is_some() {
        config.htpasswd = cli.htpasswd.clone();
    }
    if cli.token.is_some() {
        config.token = cli.token.clone();
    }
    if cli.inject_file.is_some() {
        config.inject_file = cli.inject_file.clone();
    }
    if let Some(ref sf) = cli.state_file {
        config.state_file = Some(sf.clone());
    }
    if let Some(max) = cli.late_reminder_max {
        config.late_reminder_max = max;
    }
    if cli.compact_warn.is_some() {
        config.compact_warn_percent = cli.compact_warn;
    }
    #[cfg(feature = "peer")]
    {
        if cli.peer_name.is_some() {
            config.peer_name = cli.peer_name.clone();
        }
        if cli.peer_port.is_some() {
            config.peer_port = cli.peer_port;
        }
        if cli.peer_host.is_some() {
            config.peer_host = cli.peer_host.clone();
        }
        if cli.peer_secret_key.is_some() {
            config.peer_secret_key = cli.peer_secret_key.clone();
        }
        if cli.peer_relay.is_some() {
            config.peer_relay = cli.peer_relay.clone();
        }
        if cli.peer_ca.is_some() {
            config.peer_ca = cli.peer_ca.clone();
        }
        if cli.peer_cert.is_some() {
            config.peer_cert = cli.peer_cert.clone();
        }
        if cli.peer_key.is_some() {
            config.peer_key = cli.peer_key.clone();
        }
        if cli.peer_psk.is_some() {
            config.peer_psk = cli.peer_psk.clone();
        }
        if cli.peer_psk_file.is_some() {
            config.peer_psk_file = cli.peer_psk_file.clone();
        }
        for spec in &cli.peers {
            match peer::parse_cli_peer(spec) {
                Ok(entry) => {
                    // Replace any config-file peer with the same name.
                    config.peers.retain(|p| p.name != entry.name);
                    config.peers.push(entry);
                }
                Err(e) => {
                    eprintln!("Invalid --peer argument: {e}");
                    std::process::exit(2);
                }
            }
        }
    }
    // Generate the web access token (if one will be needed) into the config
    // BEFORE App::new clones it, so the token survives SIGUSR1 live reload
    // and open browser sessions keep working across reloads.
    web::ensure_token(&mut config);

    let mut app = app::App::new(config.clone());

    if let Err(e) = app.init_loggers() {
        app.queue_startup_message(format!("Warning: failed to initialize loggers: {}", e));
    }

    // Start MCP proxy socket listener
    if let Err(e) = app.start_mcp_listener() {
        app.queue_startup_message(format!("Warning: failed to start MCP listener: {}", e));
    }

    // Start viewer socket listener
    if let Err(e) = app.start_viewer_listener() {
        app.queue_startup_message(format!("Warning: failed to start viewer listener: {}", e));
    }

    // Start web UI server (if configured)
    app.start_web_from_config();

    // Start opt-in peer-to-peer TLS server / initialize peer mode (if configured)
    #[cfg(feature = "peer")]
    app.start_peer_from_config();

    let root_id = match app.launch_root() {
        Ok(id) => id,
        Err(e) => {
            eprintln!("Failed to launch root session: {}", e);
            std::process::exit(1);
        }
    };
    // Fresh start only (reloads keep the session alive): once the root agent
    // is ready, inject the startup instruction file if one is configured.
    app.setup_startup_inject(&root_id);

    // Persisted scheduler state (--state-file): take the flock, load the
    // file, and queue late/overdue fires behind the startup grace period.
    // Fresh start only — after a reload the SavedState wins and the state
    // file is not read.
    let setup = schedule_persist::setup_persistence(
        config.state_file.as_deref(),
        false,
        &app.shared_scheduler(),
        &app.shared_sessions(),
        config.late_reminder_max,
    );
    app.set_persistence(setup);

    // Show queued startup info (web URL, warnings) at the top of the root
    // terminal — stderr is invisible under the alternate screen.
    app.flush_startup_messages();

    if let Err(e) = app.run() {
        eprintln!("\nError: {}", e);
        std::process::exit(1);
    }

    // If reload was requested, perform execv (does not return on success)
    if app.reload_requested {
        if let Err(e) = app.execute_reload() {
            eprintln!("Reload failed: {}", e);
            eprintln!("Continuing with current process...");
            // Fall through to normal exit
        }
    }

    // Show root session's last screen on exit for diagnostics
    if let Some((screen, status)) = &app.last_root_screen {
        let screen_trimmed = screen.trim();
        if !screen_trimmed.is_empty() {
            let exit_info = match status {
                tttt_pty::SessionStatus::Exited(code) => format!("exited with code {}", code),
                tttt_pty::SessionStatus::Running => "still running".to_string(),
            };
            eprintln!("\n--- Root session {} ---", exit_info);
            let lines: Vec<&str> = screen_trimmed.lines().collect();
            if cli.full_dump || lines.len() <= 10 {
                eprintln!("{}", screen_trimmed);
            } else {
                for line in &lines[..10] {
                    eprintln!("{}", line);
                }
                eprintln!("... ({} more lines, use --full-dump to show all)", lines.len() - 10);
            }
            eprintln!("---");
        }
    }

    // Clean up sockets
    if let Some(ref path) = app.socket_path {
        let _ = std::fs::remove_file(path);
    }
    if let Some(ref path) = app.mcp_socket_path {
        let _ = std::fs::remove_file(path);
    }
}

/// Restore from a saved state file after execv().
fn run_restored(restore_file: &str) {
    let state = match reload::SavedState::read_from_file(restore_file) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to read restore state: {}", e);
            eprintln!("Starting fresh instead.");
            // Parse CLI and start normally
            let cli = Cli::parse();
            run_tui(cli);
            return;
        }
    };

    let config = state.config.clone();

    // Check if root session should be restarted:
    // - Explicitly requested via SIGUSR2 (restart_root flag in saved state)
    // - Only if the fresh agent can recover its context: either the root
    //   command has --resume, or an inject-file will point it at a handoff.
    let restart_root = state.restart_root
        && (config.root_args.iter().any(|a| a == "--resume")
            || config.inject_file.is_some());

    let mut app = app::App::new(config.clone());

    if let Err(e) = app.init_loggers() {
        app.queue_startup_message(format!("Warning: failed to initialize loggers: {}", e));
    }

    // Restore all sessions from inherited FDs (including root).
    // This preserves session_order exactly as it was.
    let root_session_id = state.sessions.iter()
        .find(|s| s.root)
        .map(|s| s.id.clone());

    if let Err(e) = app.restore_sessions(&state) {
        app.queue_startup_message(format!("Warning: failed to restore some sessions: {}", e));
    }

    // Re-create socket listeners
    if let Err(e) = app.start_mcp_listener() {
        app.queue_startup_message(format!("Warning: failed to start MCP listener: {}", e));
    }
    if let Err(e) = app.start_viewer_listener() {
        app.queue_startup_message(format!("Warning: failed to start viewer listener: {}", e));
    }

    // Restart the web UI server (config preserved in saved state)
    app.start_web_from_config();

    // Restart opt-in peer-to-peer listener / restore peer mode (peers preserved in saved state)
    #[cfg(feature = "peer")]
    app.start_peer_from_config();

    // For SIGUSR2: kill the old root child and respawn a fresh one in the same
    // session slot. This preserves the session ID, position, and sidebar order.
    if restart_root {
        if let Some(ref root_id) = root_session_id {
            if let Err(e) = app.respawn_root_session(root_id) {
                eprintln!("Failed to respawn root session: {}", e);
                std::process::exit(1);
            }
            // Prefer the inject-file handoff when configured; the generic
            // "continue" nudge only makes sense for a --resume'd conversation.
            if config.inject_file.is_some() {
                app.setup_startup_inject(root_id);
            } else {
                app.setup_auto_continue(root_id);
            }
        }
    }

    // For lightweight reloads (SIGUSR1), the root session is still alive but Claude
    // may go quiet. Queue a "Continue" injection into the root session so it gets
    // kicked automatically after the event loop starts.
    if !restart_root {
        if let Some(ref root_id) = root_session_id {
            app.queue_injection(root_id, "Continue from where you left off.");
        }
    }

    // Restore cron jobs
    app.restore_cron_jobs(&state.cron_jobs);

    // Restore reminders (previously ephemeral and lost)
    app.restore_reminders(&state.reminders);

    // Restore "[missed while down]" summaries that were still waiting when
    // the reload happened; the grace rule releases them after the reload.
    app.restore_missed_summaries(&state.missed_summaries);

    // Persisted scheduler state (--state-file): take the flock. After a
    // reload the SavedState WINS and the state file is NOT read; it is
    // rewritten from the restored set on the first event-loop pass.
    let setup = schedule_persist::setup_persistence(
        config.state_file.as_deref(),
        true,
        &app.shared_scheduler(),
        &app.shared_sessions(),
        config.late_reminder_max,
    );
    app.set_persistence(setup);

    // Restore notification watchers
    app.restore_watchers(&state.watchers);

    // Restore scratchpad
    app.restore_scratchpad(&state.scratchpad);

    // Restore sidebar messages
    app.restore_sidebar_messages(&state.sidebar_messages);

    // Show queued startup info (web URL, warnings) in the root terminal.
    app.flush_startup_messages();

    if let Err(e) = app.run() {
        eprintln!("\nError: {}", e);
        std::process::exit(1);
    }

    // Handle reload request from restored instance
    if app.reload_requested {
        if let Err(e) = app.execute_reload() {
            eprintln!("Reload failed: {}", e);
        }
    }

    // Clean up sockets
    if let Some(ref path) = app.socket_path {
        let _ = std::fs::remove_file(path);
    }
    if let Some(ref path) = app.mcp_socket_path {
        let _ = std::fs::remove_file(path);
    }
}

fn run_attach(socket: Option<String>) {
    let socket_path = match socket {
        Some(s) => s,
        None => {
            // Auto-detect: find /tmp/tttt-[0-9]+.sock
            match find_tttt_socket() {
                SocketResult::Found(path) => path,
                SocketResult::None => {
                    eprintln!("No running tttt instance found. Specify socket with -s.");
                    std::process::exit(1);
                }
                SocketResult::Multiple(sockets) => {
                    eprintln!("Multiple running tttt instances found:");
                    for socket in sockets {
                        eprintln!("  {}", socket);
                    }
                    eprintln!("Please use -s <socket path> to connect.");
                    std::process::exit(1);
                }
            }
        }
    };

    if let Err(e) = attach::run_attach(&socket_path) {
        eprintln!("Attach error: {}", e);
        std::process::exit(1);
    }
}

enum SocketResult {
    None,
    Found(String),
    Multiple(Vec<String>),
}

fn find_tttt_socket() -> SocketResult {
    let read_dir = match std::fs::read_dir("/tmp") {
        Ok(d) => d,
        Err(_) => return SocketResult::None,
    };
    
    let mut sockets: Vec<String> = Vec::new();
    
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // Match pattern: tttt-[digits].sock
        if name.starts_with("tttt-") && name.ends_with(".sock") {
            // Extract the numeric part to validate the pattern
            let stem = name.strip_prefix("tttt-").unwrap();
            let stem = stem.strip_suffix(".sock").unwrap();
            if stem.parse::<u64>().is_ok() {
                let path = entry.path().to_string_lossy().to_string();
                // Check if socket is alive by trying to connect
                if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                    sockets.push(path);
                }
            }
        }
    }
    
    match sockets.len() {
        0 => SocketResult::None,
        1 => SocketResult::Found(sockets.pop().unwrap()),
        _ => SocketResult::Multiple(sockets),
    }
}

/// Proxy MCP server mode — forwards JSON-RPC between Claude (stdio) and tttt TUI (socket).
fn run_proxy_mcp_server(socket_path: &str, debug_protocol: bool) {
    use tttt_mcp::proxy::run_proxy;

    let stdin = std::io::stdin();
    let stdout = std::io::stdout().lock();

    if let Err(e) = run_proxy(stdin, stdout, socket_path, debug_protocol) {
        eprintln!("MCP proxy error: {}", e);
        std::process::exit(1);
    }
}

/// Standalone MCP server mode — runs on stdin/stdout with its own session manager.
fn run_standalone_mcp_server(workdir: Option<PathBuf>) {
    use tttt_mcp::{
        CompositeToolHandler, McpServer, PtyToolHandler, SchedulerToolHandler,
        ScratchpadToolHandler,
    };
    use tttt_pty::{RealPty, SessionManager};
    use tttt_scheduler::Scheduler;

    let work_dir = workdir.unwrap_or_else(|| {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    });

    let manager: SessionManager<RealPty> = SessionManager::new();
    let pty_handler = PtyToolHandler::new_owned(manager, work_dir);

    let scheduler = Scheduler::new();
    let scheduler_handler = SchedulerToolHandler::new_owned(scheduler);

    let scratchpad_handler = ScratchpadToolHandler::new();

    let mut composite = CompositeToolHandler::new();
    composite.add_handler(Box::new(pty_handler));
    composite.add_handler(Box::new(scheduler_handler));
    composite.add_handler(Box::new(scratchpad_handler));

    let stdin = std::io::stdin().lock();
    let stdout = std::io::stdout().lock();
    let reader = std::io::BufReader::new(stdin);

    let mut server = McpServer::new(reader, stdout, composite);

    if let Err(e) = server.run() {
        eprintln!("MCP server error: {}", e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_warn_flag_takes_an_optional_percentage() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).map(|c| c.compact_warn);
        assert_eq!(parse(&["tttt"]).unwrap(), None);
        assert_eq!(parse(&["tttt", "--compact-warn"]).unwrap(), Some(5));
        assert_eq!(parse(&["tttt", "--compact-warn=3"]).unwrap(), Some(3));
        // The flag must not swallow what follows it.
        let cli = Cli::try_parse_from(["tttt", "--compact-warn", "-e", "claude"]).unwrap();
        assert_eq!((cli.compact_warn, cli.command.as_deref()), (Some(5), Some("claude")));
        assert!(parse(&["tttt", "--compact-warn=0"]).is_err());
        assert!(parse(&["tttt", "--compact-warn=101"]).is_err());
    }
}
