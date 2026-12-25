use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Top-level configuration for tttt.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The prefix key byte (default: 0x1c = Ctrl+\).
    pub prefix_key: u8,

    /// Width of the right sidebar in columns.
    pub sidebar_width: u16,

    /// Command to launch as the root process.
    pub root_command: String,

    /// Arguments for the root command.
    #[serde(default)]
    pub root_args: Vec<String>,

    /// Working directory for launched sessions.
    pub work_dir: PathBuf,

    /// Directory for text log files.
    pub log_dir: PathBuf,

    /// Path to the SQLite log database.
    pub db_path: PathBuf,

    /// Maximum concurrent sessions.
    pub max_sessions: usize,

    /// Default terminal width.
    pub default_cols: u16,

    /// Default terminal height.
    pub default_rows: u16,

    /// Log user keystrokes (input events) to SQLite. DISABLED by default because
    /// input may contain passwords and other sensitive data.
    #[serde(default)]
    pub log_input: bool,

    /// Enable TUI control MCP tools (tui_switch, tui_get_info, tui_highlight).
    #[serde(default)]
    pub tui_tools: bool,

    /// Port for the web UI HTTP server. `None` disables the web server.
    /// EXPERIMENTAL: use only on trusted local networks or over a VPN.
    #[serde(default)]
    pub http_port: Option<u16>,

    /// Host/address to bind the web UI HTTP server to.
    #[serde(default)]
    pub http_host: Option<String>,

    /// Serve the web UI over HTTPS (self-signed cert unless tls_cert/tls_key given).
    #[serde(default)]
    pub secure: bool,

    /// TLS certificate (PEM) for the web UI.
    #[serde(default)]
    pub tls_cert: Option<PathBuf>,

    /// TLS private key (PEM) for the web UI.
    #[serde(default)]
    pub tls_key: Option<PathBuf>,

    /// htpasswd file (username:hash) for web UI basic auth.
    #[serde(default)]
    pub htpasswd: Option<PathBuf>,

    /// Access token for the web UI (auto-generated when binding non-loopback).
    #[serde(default)]
    pub token: Option<String>,

    /// File whose instructions are injected into the root agent once it is
    /// ready after a fresh start (e.g. handoff.md). The agent is asked to
    /// read the file; staleness handling belongs in the file's own text.
    #[serde(default)]
    pub inject_file: Option<PathBuf>,

    /// Opt-in path for persisting the cron/reminder set across full restarts
    /// (`--state-file`). `None` keeps the old in-memory-only behaviour.
    #[serde(default)]
    pub state_file: Option<PathBuf>,

    /// Reminders later than this many seconds (due while tttt was down) are
    /// not fired; they are reported in one "[missed while down]" inject.
    #[serde(default = "default_late_reminder_max")]
    pub late_reminder_max: u64,

    /// Explicit MCP injection style for the root agent (`--mcp-inject-style`).
    /// `None` keeps today's behavior: detect the style from the root command
    /// basename. When set, it overrides that detection — including suppressing
    /// injection entirely with [`McpInjectStyle::None`].
    #[serde(default)]
    pub mcp_inject_style: Option<McpInjectStyle>,

    /// Ask the root agent to hand off and refresh its context once Claude Code
    /// shows this many percent (or fewer) until auto-compact. `None` = off.
    /// Can be changed at runtime with the `tttt_compact_warn` tool.
    #[serde(default)]
    pub compact_warn_percent: Option<u8>,

    /// Name identifying this instance to remote peers (`--peer-name`).
    #[cfg(feature = "peer")]
    #[serde(default)]
    pub peer_name: Option<String>,

    /// Optional UDP port to bind for the iroh peer-to-peer endpoint (`--peer-port`).
    /// When omitted, the OS assigns an ephemeral UDP port automatically.
    #[cfg(feature = "peer")]
    #[serde(default)]
    pub peer_port: Option<u16>,

    /// Optional bind host/IP for the iroh peer-to-peer UDP socket (`--peer-host`).
    #[cfg(feature = "peer")]
    #[serde(default)]
    pub peer_host: Option<String>,

    /// Path to persist this instance's iroh Ed25519 secret key (`--peer-secret-key`).
    /// Keeps the node's EndpointId stable across restarts.
    #[cfg(feature = "peer")]
    #[serde(default)]
    pub peer_secret_key: Option<PathBuf>,

    /// Relay mode for iroh peer-to-peer transport (`--peer-relay`):
    /// `"default"` (n0 relays + NAT traversal), `"disabled"` (LAN/direct only),
    /// or a custom relay URL (`"https://..."`).
    #[cfg(feature = "peer")]
    #[serde(default)]
    pub peer_relay: Option<String>,

    /// CA certificate PEM for mutual certificate peer authentication (`--peer-ca`).
    #[cfg(feature = "peer")]
    #[serde(default)]
    pub peer_ca: Option<PathBuf>,

    /// This instance's certificate PEM for mutual certificate peer authentication (`--peer-cert`).
    #[cfg(feature = "peer")]
    #[serde(default)]
    pub peer_cert: Option<PathBuf>,

    /// This instance's private key PEM for mutual certificate peer authentication (`--peer-key`).
    #[cfg(feature = "peer")]
    #[serde(default)]
    pub peer_key: Option<PathBuf>,

    /// Pre-shared key for peer-to-peer authentication (`--peer-psk` / `TTTT_PEER_PSK`).
    #[cfg(feature = "peer")]
    #[serde(default)]
    pub peer_psk: Option<String>,

    /// Path to a file containing the pre-shared key (`--peer-psk-file`).
    #[cfg(feature = "peer")]
    #[serde(default)]
    pub peer_psk_file: Option<PathBuf>,

    /// Initial known peer instances (`[[peers]]` in TOML or `--peer name=<id-or-ticket>`).
    #[cfg(feature = "peer")]
    #[serde(default)]
    pub peers: Vec<PeerEntry>,
}

/// Authentication mode for peer-to-peer communication.
#[cfg(feature = "peer")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum PeerAuthMode {
    /// Mutual TLS with CA-signed X.509 certificates.
    Mtls,
    /// Pre-shared key with TLS channel-bound mutual HMAC-SHA256 authentication.
    Psk,
}

/// Configuration for a known remote `tttt` peer instance.
#[cfg(feature = "peer")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerEntry {
    /// Logical peer name (used in MCP tools and `[PEER:<name>]` prefixes).
    pub name: String,
    /// Remote iroh EndpointId (64-char hex) or `tttt-peer:<ticket>` address.
    pub address: String,
    /// Optional auth mode override (`mtls` or `psk`). When omitted, uses the
    /// local instance's configured peer auth mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<PeerAuthMode>,
    /// Optional per-peer pre-shared key (overrides local `peer_psk`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psk: Option<String>,
    /// Optional path to a file containing a per-peer pre-shared key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psk_file: Option<PathBuf>,
    /// Optional CA certificate PEM override for verifying this peer in mTLS mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<PathBuf>,
    /// Optional expected X.509 DNS/CN name for certificate verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
}

/// The MCP injection style used for the root agent. Selected explicitly by
/// `--mcp-inject-style`; when unset, tttt detects it from the root command
/// basename (see `app::spawn_root_backend`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum McpInjectStyle {
    /// Claude Code: pass `--mcp-config <json file>`.
    Claude,
    /// Codex CLI: per-invocation `--config mcp_servers.tttt.*` overrides.
    Codex,
    /// opencode: merge the server in via the `OPENCODE_CONFIG_CONTENT` env var.
    Opencode,
    /// Antigravity CLI (`agy`): pass `--add-dir <dir>` pointing at a generated
    /// directory containing `.agents/mcp_config.json`.
    Agy,
    /// No injection at all — even when the basename would normally trigger one.
    None,
}

fn default_late_reminder_max() -> u64 {
    3600
}

impl Default for Config {
    fn default() -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        let data_dir = PathBuf::from(&home).join(".local/share/tttt");

        Self {
            prefix_key: 0x1c,
            sidebar_width: 30,
            root_command: std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string()),
            root_args: Vec::new(),
            work_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            log_dir: data_dir.join("logs"),
            db_path: data_dir.join("tttt.db"),
            max_sessions: 15,
            default_cols: 80,
            default_rows: 24,
            log_input: false,
            tui_tools: false,
            http_port: None,
            http_host: None,
            secure: false,
            tls_cert: None,
            tls_key: None,
            htpasswd: None,
            token: None,
            inject_file: None,
            state_file: None,
            late_reminder_max: default_late_reminder_max(),
            mcp_inject_style: None,
            compact_warn_percent: None,
            #[cfg(feature = "peer")]
            peer_name: None,
            #[cfg(feature = "peer")]
            peer_port: None,
            #[cfg(feature = "peer")]
            peer_host: None,
            #[cfg(feature = "peer")]
            peer_secret_key: None,
            #[cfg(feature = "peer")]
            peer_relay: None,
            #[cfg(feature = "peer")]
            peer_ca: None,
            #[cfg(feature = "peer")]
            peer_cert: None,
            #[cfg(feature = "peer")]
            peer_key: None,
            #[cfg(feature = "peer")]
            peer_psk: None,
            #[cfg(feature = "peer")]
            peer_psk_file: None,
            #[cfg(feature = "peer")]
            peers: Vec::new(),
        }
    }
}

impl Config {
    /// Returns true when any opt-in peer communication setting is configured.
    #[cfg(feature = "peer")]
    pub fn peer_enabled(&self) -> bool {
        self.peer_name.is_some()
            || self.peer_port.is_some()
            || self.peer_secret_key.is_some()
            || self.peer_relay.is_some()
            || self.peer_ca.is_some()
            || self.peer_cert.is_some()
            || self.peer_key.is_some()
            || self.peer_psk.is_some()
            || self.peer_psk_file.is_some()
            || !self.peers.is_empty()
    }
    /// Load configuration from a TOML file, falling back to defaults.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let contents = std::fs::read_to_string(path.as_ref())?;
        let config: Config = toml::from_str(&contents)?;
        Ok(config)
    }

    /// Load config from default locations, or return defaults if none found.
    pub fn load_default() -> Self {
        let candidates = [
            std::env::current_dir()
                .ok()
                .map(|d| d.join("tttt.toml")),
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".config/tttt/config.toml")),
        ];

        for candidate in candidates.iter().flatten() {
            if candidate.exists() {
                if let Ok(config) = Self::load(candidate) {
                    return config;
                }
            }
        }

        Self::default()
    }

    /// Apply environment variable overrides.
    pub fn apply_env_overrides(&mut self) {
        if let Ok(val) = std::env::var("TTTT_PREFIX_KEY") {
            if let Ok(byte) = val.parse::<u8>() {
                self.prefix_key = byte;
            }
        }
        if let Ok(val) = std::env::var("TTTT_SIDEBAR_WIDTH") {
            if let Ok(width) = val.parse::<u16>() {
                self.sidebar_width = width;
            }
        }
        if let Ok(val) = std::env::var("TTTT_ROOT_COMMAND") {
            self.root_command = val;
        }
        if let Ok(val) = std::env::var("TTTT_WORK_DIR") {
            self.work_dir = PathBuf::from(val);
        }
        if let Ok(val) = std::env::var("TTTT_LOG_DIR") {
            self.log_dir = PathBuf::from(val);
        }
        if let Ok(val) = std::env::var("TTTT_DB_PATH") {
            self.db_path = PathBuf::from(val);
        }
        if let Ok(val) = std::env::var("TTTT_MAX_SESSIONS") {
            if let Ok(n) = val.parse::<usize>() {
                self.max_sessions = n;
            }
        }
        if let Ok(val) = std::env::var("TTTT_HTTP_PORT") {
            if let Ok(n) = val.parse::<u16>() {
                self.http_port = Some(n);
            }
        }
        if let Ok(val) = std::env::var("TTTT_HTTP_HOST") {
            self.http_host = Some(val);
        }
        if let Ok(val) = std::env::var("TTTT_SECURE") {
            // Only apply recognized values; an unrecognized value must not
            // silently downgrade a config file's `secure = true`.
            if val == "1" || val.eq_ignore_ascii_case("true") {
                self.secure = true;
            } else if val == "0" || val.eq_ignore_ascii_case("false") {
                self.secure = false;
            }
        }
        #[cfg(feature = "peer")]
        {
            if let Ok(val) = std::env::var("TTTT_PEER_NAME") {
                if !val.is_empty() {
                    self.peer_name = Some(val);
                }
            }
            if let Ok(val) = std::env::var("TTTT_PEER_PORT") {
                if let Ok(port) = val.parse::<u16>() {
                    self.peer_port = Some(port);
                }
            }
            if let Ok(val) = std::env::var("TTTT_PEER_HOST") {
                if !val.is_empty() {
                    self.peer_host = Some(val);
                }
            }
            if let Ok(val) = std::env::var("TTTT_PEER_SECRET_KEY") {
                if !val.is_empty() {
                    self.peer_secret_key = Some(PathBuf::from(val));
                }
            }
            if let Ok(val) = std::env::var("TTTT_PEER_RELAY") {
                if !val.is_empty() {
                    self.peer_relay = Some(val);
                }
            }
            if let Ok(val) = std::env::var("TTTT_PEER_CA") {
                if !val.is_empty() {
                    self.peer_ca = Some(PathBuf::from(val));
                }
            }
            if let Ok(val) = std::env::var("TTTT_PEER_CERT") {
                if !val.is_empty() {
                    self.peer_cert = Some(PathBuf::from(val));
                }
            }
            if let Ok(val) = std::env::var("TTTT_PEER_KEY") {
                if !val.is_empty() {
                    self.peer_key = Some(PathBuf::from(val));
                }
            }
            if let Ok(val) = std::env::var("TTTT_PEER_PSK") {
                if !val.is_empty() {
                    self.peer_psk = Some(val);
                }
            }
            if let Ok(val) = std::env::var("TTTT_PEER_PSK_FILE") {
                if !val.is_empty() {
                    self.peer_psk_file = Some(PathBuf::from(val));
                }
            }
        }
    }

    /// Convert to DisplayConfig for the TUI.
    pub fn display_config(&self) -> tttt_tui::DisplayConfig {
        tttt_tui::DisplayConfig {
            sidebar_width: self.sidebar_width,
            prefix_key: self.prefix_key,
            status_line: true,
        }
    }
}

#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Parse(toml::de::Error),
}

impl From<std::io::Error> for ConfigError {
    fn from(e: std::io::Error) -> Self {
        ConfigError::Io(e)
    }
}

impl From<toml::de::Error> for ConfigError {
    fn from(e: toml::de::Error) -> Self {
        ConfigError::Parse(e)
    }
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "config I/O error: {}", e),
            ConfigError::Parse(e) => write!(f, "config parse error: {}", e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_default() {
        let config = Config::default();
        assert_eq!(config.prefix_key, 0x1c);
        assert_eq!(config.sidebar_width, 30);
        assert_eq!(config.max_sessions, 15);
        assert_eq!(config.default_cols, 80);
        assert_eq!(config.default_rows, 24);
        assert!(!config.log_input, "input logging must be disabled by default");
    }

    #[test]
    fn test_config_log_input_default_false() {
        // log_input must be false when not set in TOML
        let config: Config = toml::from_str("").unwrap();
        assert!(!config.log_input);
    }

    #[test]
    fn test_config_log_input_can_be_enabled() {
        let config: Config = toml::from_str("log_input = true").unwrap();
        assert!(config.log_input);
    }

    #[test]
    fn test_config_from_toml() {
        let toml_str = r#"
prefix_key = 1
sidebar_width = 40
root_command = "/usr/bin/fish"
max_sessions = 10
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.prefix_key, 1);
        assert_eq!(config.sidebar_width, 40);
        assert_eq!(config.root_command, "/usr/bin/fish");
        assert_eq!(config.max_sessions, 10);
    }

    #[test]
    fn test_config_partial_toml() {
        let toml_str = r#"
sidebar_width = 25
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.sidebar_width, 25);
        // defaults for unspecified
        assert_eq!(config.prefix_key, 0x1c);
    }

    #[test]
    fn test_config_load_nonexistent() {
        let result = Config::load("/nonexistent/config.toml");
        assert!(result.is_err());
    }

    #[test]
    fn test_config_load_default_returns_defaults() {
        // In test environment, no config files should exist at the checked paths
        let config = Config::load_default();
        assert_eq!(config.prefix_key, 0x1c);
    }

    #[test]
    fn test_config_display_config() {
        let config = Config {
            sidebar_width: 35,
            prefix_key: 0x01,
            ..Default::default()
        };
        let dc = config.display_config();
        assert_eq!(dc.sidebar_width, 35);
        assert_eq!(dc.prefix_key, 0x01);
        assert!(dc.status_line);
    }

    #[test]
    fn test_secure_env_override_ignores_unrecognized() {
        // Unrecognized values must not downgrade secure=true from the config.
        let mut config = Config::default();
        config.secure = true;
        std::env::set_var("TTTT_SECURE", "yes");
        config.apply_env_overrides();
        assert!(config.secure);
        std::env::set_var("TTTT_SECURE", "0");
        config.apply_env_overrides();
        assert!(!config.secure);
        std::env::set_var("TTTT_SECURE", "true");
        config.apply_env_overrides();
        assert!(config.secure);
        std::env::remove_var("TTTT_SECURE");
    }

    #[test]
    fn test_config_serialization_roundtrip() {
        let config = Config::default();
        let toml_str = toml::to_string(&config).unwrap();
        let parsed: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.prefix_key, config.prefix_key);
        assert_eq!(parsed.sidebar_width, config.sidebar_width);
        assert_eq!(parsed.max_sessions, config.max_sessions);
    }

    #[test]
    fn test_compact_warn_percent_is_off_unless_configured() {
        assert_eq!(Config::default().compact_warn_percent, None);
        let parsed: Config = toml::from_str("prefix_key = 0x1c\n").unwrap();
        assert_eq!(parsed.compact_warn_percent, None);
        let parsed: Config = toml::from_str("compact_warn_percent = 3\n").unwrap();
        assert_eq!(parsed.compact_warn_percent, Some(3));
    }

    #[test]
    fn test_mcp_inject_style_defaults_to_detection() {
        // Unset means "detect from the root command basename", exactly as before.
        assert_eq!(Config::default().mcp_inject_style, None);
    }

    #[test]
    fn test_mcp_inject_style_toml_roundtrip() {
        let mut config = Config::default();
        config.mcp_inject_style = Some(McpInjectStyle::Claude);
        let toml_str = toml::to_string(&config).unwrap();
        let parsed: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.mcp_inject_style, Some(McpInjectStyle::Claude));

        // A config file without the key still parses as None (serde default).
        let parsed: Config = toml::from_str("prefix_key = 0x1c\n").unwrap();
        assert_eq!(parsed.mcp_inject_style, None);
    }

    #[test]
    fn test_mcp_inject_style_toml_parses_lowercase_names() {
        for (name, expected) in [
            ("claude", McpInjectStyle::Claude),
            ("codex", McpInjectStyle::Codex),
            ("opencode", McpInjectStyle::Opencode),
            ("agy", McpInjectStyle::Agy),
            ("none", McpInjectStyle::None),
        ] {
            let parsed: Config =
                toml::from_str(&format!("mcp_inject_style = \"{}\"\n", name)).unwrap();
            assert_eq!(parsed.mcp_inject_style, Some(expected), "name {}", name);
        }

        // A typo must be a load error, never a silent fallback to detection.
        let err = toml::from_str::<Config>("mcp_inject_style = \"bogus\"\n").unwrap_err();
        assert!(
            err.to_string().contains("unknown variant"),
            "unexpected error: {}",
            err
        );
    }

    #[cfg(feature = "peer")]
    #[test]
    fn test_peer_config_defaults_off_and_parses_toml() {
        assert!(!Config::default().peer_enabled());

        let toml_str = r#"
peer_name = "orchestrator"
peer_host = "0.0.0.0"
peer_port = 7443
peer_secret_key = "/etc/tttt/peer.key"
peer_relay = "disabled"
peer_ca = "/etc/tttt/ca.pem"
peer_cert = "/etc/tttt/orchestrator.pem"
peer_key = "/etc/tttt/orchestrator.key.pem"

[[peers]]
name = "worker-1"
address = "tttt-peer:example"
auth = "mtls"
server_name = "worker-1"

[[peers]]
name = "worker-2"
address = "tttt-peer:example2"
auth = "psk"
psk_file = "/etc/tttt/worker2.psk"
"#;
        let parsed: Config = toml::from_str(toml_str).unwrap();
        assert!(parsed.peer_enabled());
        assert_eq!(parsed.peer_name.as_deref(), Some("orchestrator"));
        assert_eq!(parsed.peer_port, Some(7443));
        assert_eq!(parsed.peer_secret_key, Some(PathBuf::from("/etc/tttt/peer.key")));
        assert_eq!(parsed.peer_relay.as_deref(), Some("disabled"));
        assert_eq!(parsed.peers.len(), 2);
        assert_eq!(parsed.peers[0].auth, Some(PeerAuthMode::Mtls));
        assert_eq!(parsed.peers[1].auth, Some(PeerAuthMode::Psk));
    }
}
