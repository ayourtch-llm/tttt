# tttt — Takes Two To Tango

**tttt** (*Takes Two To Tango*) is a Rust-based terminal multiplexer purpose-built for AI agent orchestration. It allows a root AI agent (e.g., Claude Opus) to spawn, monitor, and coordinate multiple worker agents (e.g., Claude Sonnet, local models like Qwen) — each running in its own PTY session — while maintaining full control through MCP (Model Context Protocol) tools.

Think of it as **tmux designed for AI agents**: session management, screen reading, keystroke injection, pattern-based notifications, live reload, and remote monitoring — all exposed as MCP tools that AI agents can call programmatically.

![tttt in action — sidebar shows 4 sessions and reminder messages](images/screenshot.jpg)

> **WARNING: This software gives AI agents direct access to terminal sessions, including the ability to execute commands, send keystrokes, and manage processes. Session sandboxing is not yet implemented. Use only in experimental / proof-of-concept environments and always supervise the running agents. Do not deploy in production or on systems with sensitive data without proper isolation in place. ALSO: If you enable the input logging, everything including your password keystrokes are logged into ~/.local/share/tttt/tttt.db - keep this in mind and avoid entering any sensitive info ! **

## Why This Exists

Current AI coding assistants run as single agents in a single terminal. When tasks get complex, you want multiple agents working in parallel — but coordinating them requires infrastructure that doesn't exist in standard terminal multiplexers.

**tttt** was built to answer: *What if the AI agent could manage its own workspace?*

The result: Claude Opus running inside tttt can autonomously launch Sonnet workers, delegate implementation tasks, monitor progress, review and commit code, restart itself to pick up new tools, and even message the human on Webex when it needs input — all without human intervention.

## Demo: What a Real Session Looks Like

In a single session, Claude Opus (running as the root agent inside tttt):

1. **Launched a Sonnet worker** in a new terminal and sent it a feature spec
2. **Monitored progress** using `tttt_get_status` (idle time, last output line)
3. **Approved permissions** when Sonnet hit permission prompts
4. **Reviewed the code**, ran tests, and committed — all while Sonnet worked on the next task
5. **Live-reloaded** tttt with `SIGUSR1` to pick up code changes without losing any sessions
6. **Restarted itself** with `SIGUSR2` to discover newly-added MCP tools, auto-continuing via `--resume`
7. **Messaged the human on Webex** when it needed input, read the reply, and continued working

All of this happened in a single 3-hour session where 16 features were implemented — most by delegating to Sonnet.

## Features

### Terminal Management (MCP Tools)
- **`tttt_pty_launch`** — Spawn new terminal sessions with custom commands, dimensions, working directories
- **`tttt_pty_get_screen`** — Read current screen contents (what the human would see)
- **`tttt_pty_send_keys`** — Inject keystrokes (including special keys like Ctrl+C, Enter, arrow keys)
- **`tttt_pty_list`** / **`tttt_get_status`** — Dashboard view of all sessions with idle times and last output
- **`tttt_pty_wait_for`** — Block until a regex pattern appears on screen
- **`tttt_pty_wait_for_idle`** — Block until a session stops producing output (with `ignore_pattern` for filtering timestamps)
- **`tttt_pty_kill`** / **`tttt_pty_resize`** — Session lifecycle management
- **`tttt_pty_start_capture`** / **`tttt_pty_stop_capture`** — Capture raw PTY output to file

### Agent Coordination
- **`tttt_notify_on_pattern`** — Watch a session's screen and inject text into another session when a pattern matches
- **`tttt_notify_on_prompt`** — One-shot version for prompt detection
- **`tttt_self_inject`** — Agent injects text into its own session
- **`tttt_compact_warn`** — Turn the auto-compact warning on or off while tttt is running, or change its percentage (same setting as `--compact-warn`)
- **`--compact-warn[=PERCENT]`** — Opt-in: when Claude Code in the first terminal shows `N% until auto-compact` at or below `PERCENT` (default 5), tttt asks it once to write and commit a handoff file (the `--inject-file` if set, otherwise `handoff.md`) and refresh into it with `tttt_clear_and_read_handoff_md`. Also available as `compact_warn_percent` in the config file
- **`tttt_pty_handle_rate_limit`** — Detects Claude Code rate limit dialogs, parses the reset time (timezone-aware), waits, and auto-continues

### Session Replay
- **`tttt replay`** — Interactive ratatui-based TUI for browsing and replaying recorded terminal sessions
- **Differential logging** — All PTY output is automatically logged to SQLite with timestamps (only new bytes per update)
- **Full-color playback** — Replays terminal output with accurate colors, bold, italic, underline, and cursor positioning
- **Playback controls** — Play/pause, speed control (0.125x–16x), frame stepping, seeking via keyboard
- **MCP replay tools** — `tttt_replay_list_sessions`, `tttt_replay_get_screen`, `tttt_replay_get_timeline` for programmatic access
- **Legacy database support** — Works with databases created before session tracking was added
- **`--danger-log-user-input-including-passwords`** — Opt-in flag to also record keystrokes (disabled by default for security)

### Persistence & Communication
- **`tttt_scratchpad_write`** / **`tttt_scratchpad_read`** — Key-value store that persists across reloads
- **`tttt_sidebar_message`** / **`tttt_sidebar_list`** — Display messages in the TUI sidebar (persists across reloads)
- **Scheduler** — Cron jobs and one-shot reminders with `tttt_cron_create` / `tttt_reminder_set`
- **`--state-file PATH`** — Opt-in persistence for cron jobs and reminders across full restarts. Every
  change to the set is written atomically to `PATH` (write `PATH.tmp`, fsync, rename, fsync directory);
  on the next start the jobs are recreated with the same ids. Reminders due while tttt was down and
  overdue crons are visible right away in `tttt_reminder_list` / `tttt_cron_list` with their original
  ids (held: they do not fire and can be cancelled/deleted) and fire after the agent has been
  output-idle for 10 s (at most 90 s after start); late reminders are prefixed with the
  lateness and original due time, e.g. `[late 13h02m, was due 2026-10-09 19:57] `. When
  `--inject-file` is configured, the STARTUP handoff line typed into the root session reads
  `STARTUP: Please read <file> and follow the instructions in it.`; with `--state-file` also set it
  additionally asks `When you have finished them, call the tttt_startup_done tool.` — and held items
  for the root session wait until that line has been
  typed AND the agent has called **`tttt_startup_done`** (typing is not processing: the agent may
  still be reading its handoff when a held item arrives). If the tool is never called, a fallback
  releases the held items 30 minutes (1800 s) after the STARTUP line was typed, so a crashed or
  wedged agent cannot hold scheduled work forever. A missing inject file or a failed STARTUP
  delivery falls back to the plain rule (10 s idle, 90 s cap from start); items for other sessions
  are never gated. Reminders later than
  `--late-reminder-max SECS` (default 3600) are not fired: they are reported in a single
  `[missed while down] ...` inject. Overdue crons fire exactly once (no catch-up storm) and then
  continue on their normal interval. An advisory lock on `PATH.lock` makes a second tttt pointed at the
  same file run without persistence instead of clobbering it; a corrupt file is renamed to
  `PATH.bad-<epoch>` and the next start is empty. Live reloads (`SIGUSR1`/`SIGUSR2`) always keep
  reminders now — with the flag set, the reload state wins and the state file is rewritten from it.
- **`tttt_startup_done`** — Call once when you have finished the STARTUP instructions; releases
  scheduled items held since tttt started (idempotent; a plain "nothing held" answer when no
  STARTUP inject is configured — never an error).

### Live Reload
- **`SIGUSR1`** — Lightweight reload via `execv()`: replaces the binary while preserving all PTY sessions (child processes never notice — same PID, inherited FDs). Cron jobs and reminders are restored too (reminders since the persistence lane, 2026-10-09)
- **`SIGUSR2`** — Full reload: kills and relaunches the root agent with `--resume`, enabling new MCP tool discovery while auto-continuing the conversation
- **MCP proxy auto-reconnect** — The MCP proxy detects socket disconnection during reload and reconnects with backoff
- **Attach viewer auto-reconnect** — Remote viewers (`tttt attach`) survive reloads seamlessly

### Keyboard Shortcuts

All keybindings use a prefix key: **`Ctrl+\`** (like tmux's `Ctrl+b`).

| Keys | Action |
|------|--------|
| `Ctrl+\` then `0`-`9` | Switch to terminal N |
| `Ctrl+\` then `n` | Next terminal |
| `Ctrl+\` then `p` | Previous terminal |
| `Ctrl+\` then `c` | Create new terminal session |
| `Ctrl+\` then `r` | Live reload (SIGUSR1 equivalent) |
| `Ctrl+\` then `w` | Enable/disable the web server (opens a host/port/htpasswd dialog) |
| `Ctrl+\` then `d` | Detach / quit |
| `Ctrl+\` then `?` | Show help |
| `Ctrl+\` then `Ctrl+\` | Send literal `Ctrl+\` to the terminal |

### Mouse controls

Apps that enable mouse tracking receive clicks and scrolling in the focused pane, plus drags or pointer movement when requested. Click another pane once to focus it. Sidebar clicks stay in tttt.

For apps without mouse tracking, drag to select and copy text or use the wheel to scroll through history. Hold **Shift** to use these controls while an app is tracking the mouse. Some terminals handle Shift themselves for native selection.

### Remote Monitoring
- **`tttt attach`** — Connect from another terminal (or phone via SSH) to watch the AI work in real-time
- **Virtual screen rendering** — Attach uses a virtual vt100 screen to absorb rapid updates, only rendering the final state
- **Bracketed paste detection** — Prevents accidental detach during paste operations

### Web Console (EXPERIMENTAL)

> ⚠️ **The web console is experimental.** Use it only on trusted local
> networks or over a VPN. Do **not** expose it to the open internet: the
> feature is young, the auth is a single shared token or htpasswd file, and
> whoever connects can type into your terminal sessions.

An optional browser UI (xterm.js over WebSocket) for watching and driving
sessions when SSH isn't handy:

```bash
# Loopback only (default; no auth required)
tttt --http-port 8080 -e "claude"

# LAN/VPN bind: an access token is auto-generated and printed in the URL,
# and it survives SIGUSR1 live reloads
tttt --http-port 8080 --http-host 0.0.0.0 -e "claude"

# HTTPS with a self-signed certificate (or supply --tls-cert/--tls-key)
tttt --http-port 8080 --http-host 0.0.0.0 --secure -e "claude"

# Username/password auth (bcrypt, apr1, {SHA} and plaintext entries);
# can be combined with --token
tttt --http-port 8080 --http-host 0.0.0.0 --htpasswd users.htpasswd -e "claude"
```

- Toggle it at runtime with `Ctrl+\` `w` — a dialog prompts for host, port,
  and an optional htpasswd file (prepopulated from any CLI/config values)
- Watch and type into any session; create and close sessions from the sidebar
- Follows the PTY size owned by the TUI (the browser never resizes your terminal)
- The access URL is shown at the top of the root terminal on startup and in
  the help overlay (`Ctrl+\` `?`)
- Config keys (`http_port`, `http_host`, `secure`, `tls_cert`, `tls_key`,
  `htpasswd`, `token`) and `TTTT_HTTP_PORT`/`TTTT_HTTP_HOST`/`TTTT_SECURE`
  env vars mirror the CLI flags

### Peer-to-Peer Instance Communication via iroh (Opt-In, `--features peer`)

> **Build flag**: Peer-to-peer support (including `iroh`, `--peer-*` CLI flags, `tttt peer` provisioning subcommands, and `tttt_peer_*` MCP tools) is compile-time gated behind the optional Cargo feature `peer` (`cargo build --features peer`). Default builds omit it completely.

Multiple `tttt` instances (on the same machine, across a LAN, or behind NATs over the internet) can opt in to communicate directly over **[iroh](https://iroh.computer)** (peer-to-peer QUIC with automatic NAT traversal and relay fallback), allowing agents on different instances to send messages to each other (auto-injected into the target's root session as `[PEER:<name>] <message>`) and read each other's screens.

Peer communication is **disabled by default** and refuses to accept inbound connections without authentication. Two mutually-authenticated modes are supported (or both together for defense-in-depth), both cryptographically bound to the active iroh QUIC connection's TLS exporter (`export_keying_material`) and both peers' `EndpointId`s:

- **Mutual X.509 Certificate Auth (`mTLS`)**: both sides present CA-signed X.509 certificates and sign the channel-bound transcript (`--peer-ca`, `--peer-cert`, `--peer-key`).
- **Pre-Shared Key (`PSK`)**: channel-bound mutual HMAC-SHA256 authentication (`--peer-psk-file`, `--peer-psk`, or `TTTT_PEER_PSK`).

Built-in provisioning helpers:

```bash
# Optional: generate a persistent iroh secret key so each node keeps a stable EndpointId
tttt peer gen-key --out ./box-a.key
tttt peer gen-key --out ./box-b.key

# Option A: Mutual certificate auth
tttt peer init-ca --out-dir ./certs
tttt peer gen-cert box-a --ca-cert ./certs/ca.pem --ca-key ./certs/ca.key.pem --out-dir ./certs
tttt peer gen-cert box-b --ca-cert ./certs/ca.pem --ca-key ./certs/ca.key.pem --out-dir ./certs

# Option B: Pre-shared key (mode 0600)
tttt peer gen-psk --out ./peer.psk
```

Example launch (mTLS over iroh):

```bash
# On box-a (prints its iroh EndpointId and copy-pasteable tttt-peer:<ticket> on startup)
tttt --peer-name box-a --peer-secret-key ./box-a.key \
     --peer-ca ./certs/ca.pem --peer-cert ./certs/box-a.pem --peer-key ./certs/box-a.key.pem \
     --peer box-b=<box-b-endpoint-id-or-ticket> -e "claude"

# On box-b
tttt --peer-name box-b --peer-secret-key ./box-b.key \
     --peer-ca ./certs/ca.pem --peer-cert ./certs/box-b.pem --peer-key ./certs/box-b.key.pem \
     --peer box-a=<box-a-endpoint-id-or-ticket> -e "agy"
```

Example launch (PSK over iroh, or LAN-only with `--peer-relay disabled`):

```bash
tttt --peer-name box-a --peer-secret-key ./box-a.key --peer-psk-file ./peer.psk \
     --peer box-b=<box-b-endpoint-id-or-ticket> -e "claude"
```

Peers can also be configured in `tttt.toml` (`peer_name`, `peer_secret_key`, `peer_relay`, `peer_host`, `peer_port`, `peer_ca`, `peer_cert`, `peer_key`, `peer_psk_file`, `[[peers]]`) or env vars (`TTTT_PEER_*`), and added or removed dynamically at runtime via MCP tools (surviving `SIGUSR1`/`SIGUSR2` live reloads):

- **`tttt_peer_list`** — Show this instance's iroh `EndpointId`, shareable `tttt-peer:<ticket>`, inbound status, and configured peers (secrets redacted)
- **`tttt_peer_add`** / **`tttt_peer_remove`** — Register or remove peers at runtime by iroh `EndpointId` or `tttt-peer:<ticket>` (with optional per-peer `auth`, `psk`/`psk_file`, `ca_cert`, `server_name`)
- **`tttt_peer_ping`** — Verify iroh connectivity and mutual authentication
- **`tttt_peer_send`** — Send a message auto-injected into the remote peer's root session (`[PEER:<name>] ...`)
- **`tttt_peer_list_sessions`** — List active terminal sessions on a remote peer
- **`tttt_peer_get_screen`** — Read a remote peer's terminal screen (defaults to its root session)

## Architecture

```
tttt (TUI process)
 |
 ├── PTY sessions (managed via SessionManager<AnyPty>)
 │   ├── pty-1: root agent (Claude Opus)
 │   ├── pty-2: worker agent (Claude Sonnet)
 │   ├── pty-3: local model (apchat + Qwen)
 │   └── pty-N: ...
 │
 ├── MCP proxy socket (/tmp/tttt-mcp-PID.sock)
 │   └── JSON-RPC bridge: Claude Code ←stdio→ proxy ←socket→ tttt
 │
 ├── Viewer socket (/tmp/tttt-PID.sock)
 │   └── Remote attach clients (screen streaming + input relay)
 │
 ├── Notification system (pattern watchers + injection queue)
 ├── Scheduler (cron + reminders)
 ├── Logger (text + SQLite)
 └── Sidebar renderer (sessions + messages + uptime)
```

### Workspace Crates

| Crate | Purpose |
|-------|---------|
| `tttt-pty` | PTY session management, MockPty for testing, RestoredPty for live reload |
| `tttt-mcp` | MCP server implementation, 15 tool handlers, proxy with auto-reconnect |
| `tttt-tui` | Terminal UI: sidebar, pane rendering, input parsing, viewer protocol |
| `tttt-log` | Logging to text files + SQLite, session replay engine |
| `tttt-scheduler` | Cron job parsing and reminder system |
| `tttt-sandbox` | Session sandboxing profiles (placeholder for future isolation) |
| `vt100` | Vendored vt100 terminal emulator (modified for scrollback + formatting) |

## Quick Start

```bash
# Build
cargo build

# Run with Claude Code as the root agent
./target/debug/tttt -e "claude"

# Attach from another terminal to watch
./target/debug/tttt attach

# Or watch from a browser (EXPERIMENTAL — local networks/VPNs only)
./target/debug/tttt -e "claude" --http-port 8080

# Replay recorded sessions
./target/debug/tttt replay

# Live reload after code changes
kill -USR1 $(pgrep -f "target/debug/tttt -e")

# Full reload (restarts root agent, discovers new tools)
kill -USR2 $(pgrep -f "target/debug/tttt -e")
```

### Docker

A pre-built Docker image is available. By default it runs `tttt -e docker`, which uses the Docker-specific environment configuration:

```bash
# Run with the default Docker environment
docker run -it ghcr.io/ayourtch-llm/tttt:latest

# Pass custom arguments to tttt instead
docker run -it ghcr.io/ayourtch-llm/tttt:latest -e "claude --prompt 'hello'"
```

When no arguments are given, the entrypoint launches `tttt -e docker`. Any arguments you supply are passed directly to `tttt`, replacing the default.

### MCP Configuration

tttt automatically generates an MCP config and injects it when it detects a supported root command:

- **Claude Code**: injects `--mcp-config` with a generated config file containing the `tttt` MCP server.
- **opencode**: injects the `tttt` MCP server via the `OPENCODE_CONFIG_CONTENT` environment variable (merged with any existing opencode config).
- **Codex CLI**: injects invocation-scoped `--config` overrides for the `tttt` MCP server, without modifying `~/.codex/config.toml`.
- **Antigravity CLI (`agy`)**: injects an invocation-scoped `--add-dir` pointing at a temporary directory with `.agents/mcp_config.json`, without modifying `~/.gemini/config/mcp_config.json`.

The root agent gets all `tttt_*` tools available immediately.

For external MCP tools (e.g., Webex messaging), add them to `~/.claude.json` (Claude), your `opencode.json` (opencode), `~/.codex/config.toml` (Codex), or `~/.gemini/config/mcp_config.json` (Antigravity CLI):

```json
{
  "mcpServers": {
    "webex": {
      "command": "/path/to/mcp-webex-messaging"
    }
  }
}
```

## The Autonomous Agent Loop

With tttt, the root agent can operate fully autonomously:

```
1. Receive task from human (or Webex message)
2. Write plan to scratchpad
3. Launch Sonnet worker: tttt_pty_launch("claude --model sonnet")
4. Send task spec: tttt_pty_send_keys(spec)
5. Wait for completion: tttt_pty_wait_for_idle(session, 30s)
6. Review output: tttt_pty_get_screen(session)
7. Run tests: cargo test
8. Commit if passing
9. Build and reload: cargo build && kill -USR1
10. If new tools needed: kill -USR2 (auto-restarts with --resume)
11. If stuck or need human input: send_webex_message(...)
12. If rate limited: tttt_pty_handle_rate_limit (auto-waits and resumes)
13. Loop
```

## Testing

```bash
# Run all tests (~140 tests across all crates)
cargo test

# Run specific crate tests
cargo test -p tttt-mcp    # MCP tools and handlers
cargo test -p tttt-pty    # PTY session management
```

## Status

This project is under active development. The core infrastructure is solid and battle-tested through real autonomous coding sessions. The web console is **experimental** — keep it on trusted local networks or VPNs. Key areas for future work:

- **TextFSMPlus integration** — Automated permission approval via state machine templates
- **Git worktree isolation** — Per-worker sandboxed repositories
- **Heterogeneous agent teams** — Mixing different AI models with role-based routing

## Background: An AI-Designed Tool for AI Agents

tttt has an unusual origin story — it was **designed by an AI, for AI agents, based on real operational pain points.**

### Phase 1: The Research Session (8+ hours)

A Claude Opus instance was orchestrating a Claude Sonnet executor via tmux to run 60+ medical survival prediction experiments. Over 8 hours, the root agent encountered every pain point that tttt now solves: 80+ manual permission approvals, 40% of tokens wasted on polling, messages lost to scroll, UI state confusion, and no way to run experiments in parallel.

The two-Claude collaboration beat the Kaggle competition winner (0.7231 vs 0.7424) — but the interaction overhead was brutal. Afterward, the root Claude documented everything as **18 user stories** with prioritized pain points, design principles, and hard-won lessons (see [`docs/user-stories/`](docs/user-stories/)).

Key insights from that session:
- *"Permission prompts are blocking — if the root agent doesn't notice, the executor sits frozen indefinitely"* (now solved by `tttt_pty_handle_rate_limit` and notification watchers)
- *"The sleep-tail-read cycle wasted 40% of tool calls"* (now solved by `tttt_pty_wait_for_idle`)
- *"After ~4 hours, earlier results get compressed away. The scratchpad is not a nice-to-have — it's essential"* (now solved by persistent scratchpad and sidebar messages)
- *"AI agents think out loud with creative verbs: 'Crunching...', 'Prestidigitating...' — match on spinner characters, not verbs"* (pattern matching in notification system)

### Phase 2: Implementation

The harness was built iteratively with Claude as both architect and primary user. The test suite was designed based on a test plan written by the "Original Claude" from the research session.

### Phase 3: Self-Hosting

Once the core was functional, development shifted to a bootstrapping model: Claude Opus running *inside* tttt orchestrated Claude Sonnet workers to implement new features — using the harness itself as the development environment. In a single session, 16 features were shipped with Sonnet implementing most of them in 3-5 minutes each, while Opus reviewed, tested, committed, and live-reloaded without restarting.

The companion [mcp-webex-messaging](https://github.com/ayourtch-llm/mcp-webex-messaging) MCP server was also built during self-hosting, enabling the root agent to contact the human via Webex when operating autonomously.

This bootstrapping loop — AI agents building their own orchestration infrastructure while using it — validated every design decision in real-time and continues to drive development.

## Author

**Andrew Yourtchenko** — Systems engineer with deep expertise in AI agent infrastructure, terminal systems, and autonomous workflows.

- Building tools at the intersection of AI and systems programming
- Experienced in designing multi-agent orchestration architectures
- Available for consulting on AI agent infrastructure, MCP tool development, and autonomous workflow design

[GitHub](https://github.com/ayourtch) | [AI Agent Projects](https://github.com/ayourtch-llm) | [Email](mailto:ayourtch@gmail.com)

## Built With

tttt was built collaboratively with [Claude Code](https://claude.ai/code) by Anthropic. The architecture was designed by Claude Opus, and many features were implemented by Claude Sonnet workers running *inside tttt itself* — making this one of the first projects where AI agents built their own orchestration infrastructure while using it.

The [mcp-webex-messaging](https://github.com/ayourtch-llm/mcp-webex-messaging) companion crate (MCP server for Webex messaging) was also built during the same session, enabling the root agent to contact the human via Webex when operating autonomously.

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT License ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.
