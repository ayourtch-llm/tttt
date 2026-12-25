//! Opt-in peer-to-peer communication between multiple `tttt` instances over `iroh`.
//!
//! Transport & Security model:
//! - Disabled by default; enabled only when peer config/flags are supplied.
//! - Uses `iroh::Endpoint` (QUIC + NAT traversal + relay fallback, or LAN-only
//!   with `--peer-relay disabled`), ALPN `tttt/peer/1`.
//! - Refuses to accept inbound connections without authentication: requires
//!   mutual X.509 certificate auth (`--peer-ca`/`--peer-cert`/`--peer-key`),
//!   a pre-shared key (`--peer-psk`/`--peer-psk-file`), or both.
//! - Both auth modes cryptographically bind proofs to the active iroh QUIC
//!   connection's `export_keying_material` + both peers' `EndpointId`s.
//! - Peers can be pre-configured in `tttt.toml` / CLI flags and added or
//!   removed at runtime via MCP tools (`tttt_peer_add`, `tttt_peer_remove`).
//! - Incoming messages are pushed into `SharedPeerIncomingQueue` and auto-injected
//!   into the root session by the `App` event loop.

pub mod auth;
pub mod certs;
pub mod mcp;
pub mod protocol;
pub mod ticket;

use crate::config::{Config, PeerAuthMode, PeerEntry};
use clap::Subcommand;
use protocol::{
    read_frame, write_frame, PeerRequest, PeerResponse, PeerSessionInfo, PEER_ALPN,
    PEER_PROTOCOL_VERSION,
};
use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tttt_pty::{AnyPty, SessionManager, SessionStatus};

/// Timeout for a single peer RPC (iroh connect + auth + request/response).
pub const PEER_RPC_TIMEOUT: Duration = Duration::from_secs(20);

/// CLI subcommands under `tttt peer ...` for certificate, key, and PSK provisioning.
#[derive(Subcommand)]
pub enum PeerCommand {
    /// Generate a self-signed root CA (`ca.pem` + `ca.key.pem`) for mutual cert auth
    InitCa {
        /// Output directory for `ca.pem` and `ca.key.pem`
        #[arg(short, long, default_value = ".")]
        out_dir: PathBuf,

        /// Common Name (CN) for the CA certificate
        #[arg(long, default_value = certs::DEFAULT_CA_CN)]
        cn: String,

        /// Organization (O) for the CA certificate
        #[arg(long, default_value = certs::DEFAULT_CA_ORG)]
        org: String,

        /// Overwrite existing CA files
        #[arg(long)]
        force: bool,
    },

    /// Generate a peer certificate (`<name>.pem` + `<name>.key.pem`) signed by the CA
    GenCert {
        /// Logical peer name (used as CN, SAN, and output filename stem)
        name: String,

        /// Path to the CA certificate PEM
        #[arg(long, default_value = "ca.pem")]
        ca_cert: PathBuf,

        /// Path to the CA private key PEM
        #[arg(long, default_value = "ca.key.pem")]
        ca_key: PathBuf,

        /// Output directory for `<name>.pem` and `<name>.key.pem`
        #[arg(short, long, default_value = ".")]
        out_dir: PathBuf,

        /// Additional Subject Alternative Names (DNS hostnames or IP addresses, repeatable)
        #[arg(long = "san")]
        sans: Vec<String>,

        /// CA Common Name (must match what was passed to `init-ca`)
        #[arg(long, default_value = certs::DEFAULT_CA_CN)]
        ca_cn: String,

        /// CA Organization (must match what was passed to `init-ca`)
        #[arg(long, default_value = certs::DEFAULT_CA_ORG)]
        ca_org: String,

        /// Overwrite existing certificate files
        #[arg(long)]
        force: bool,
    },

    /// Generate a random 256-bit pre-shared key (PSK)
    GenPsk {
        /// Write the PSK to a file (mode 0600) instead of printing to stdout
        #[arg(short, long)]
        out: Option<PathBuf>,
    },

    /// Generate a persistent iroh Ed25519 secret key (prints its EndpointId)
    GenKey {
        /// Output file path for the secret key (mode 0600)
        #[arg(short, long, default_value = "peer.key")]
        out: PathBuf,

        /// Overwrite existing key file
        #[arg(long)]
        force: bool,
    },
}

/// Execute `tttt peer <subcommand>`.
pub fn run_command(cmd: PeerCommand) {
    match cmd {
        PeerCommand::InitCa {
            out_dir,
            cn,
            org,
            force,
        } => match certs::init_ca(&out_dir, &cn, &org, force) {
            Ok((cert, key)) => {
                println!("Generated CA certificate: {}", cert.display());
                println!("Generated CA private key: {} (mode 0600)", key.display());
            }
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        },
        PeerCommand::GenCert {
            name,
            ca_cert,
            ca_key,
            out_dir,
            sans,
            ca_cn,
            ca_org,
            force,
        } => match certs::gen_cert(
            &name, &ca_cert, &ca_key, &out_dir, &sans, &ca_cn, &ca_org, force,
        ) {
            Ok((cert, key)) => {
                println!("Generated peer certificate: {}", cert.display());
                println!("Generated peer private key: {} (mode 0600)", key.display());
            }
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        },
        PeerCommand::GenPsk { out } => {
            let psk = certs::generate_psk();
            if let Some(path) = out {
                if let Err(e) = certs::write_secret_file(&path, &format!("{psk}\n")) {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
                println!("Generated PSK: {} (mode 0600)", path.display());
            } else {
                println!("{psk}");
            }
        }
        PeerCommand::GenKey { out, force } => {
            if !force && out.exists() {
                eprintln!(
                    "Error: key file {} already exists (pass --force to overwrite)",
                    out.display()
                );
                std::process::exit(1);
            }
            let key = iroh::SecretKey::generate();
            if let Err(e) = ticket::save_secret_key(&out, &key) {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
            println!("Generated iroh secret key: {} (mode 0600)", out.display());
            println!("EndpointId: {}", key.public());
        }
    }
}

/// Parse a CLI `--peer NAME=<ENDPOINT_ID_OR_TICKET>` argument into a `PeerEntry`.
pub fn parse_cli_peer(spec: &str) -> Result<PeerEntry, String> {
    let (name, address) = spec.split_once('=').ok_or_else(|| {
        format!("peer must be formatted as NAME=<ENDPOINT_ID_OR_TICKET>, got {spec:?}")
    })?;
    let name = name.trim();
    let address = address.trim();
    if name.is_empty() {
        return Err(format!("peer name must not be empty in {spec:?}"));
    }
    ticket::parse_peer_addr(address)?;
    Ok(PeerEntry {
        name: name.to_string(),
        address: address.to_string(),
        auth: None,
        psk: None,
        psk_file: None,
        ca_cert: None,
        server_name: None,
    })
}

/// Incoming message received from an authenticated remote peer, queued for
/// auto-injection into the local root session by the `App` event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingPeerMessage {
    pub from: String,
    pub message: String,
}

pub type SharedPeerIncomingQueue = Arc<Mutex<VecDeque<IncomingPeerMessage>>>;

/// Runtime registry of known remote peers (mutable via MCP tools, preserved
/// across live reloads).
#[derive(Debug, Default, Clone)]
pub struct PeerRegistry {
    peers: BTreeMap<String, PeerEntry>,
}

pub type SharedPeerRegistry = Arc<Mutex<PeerRegistry>>;

impl PeerRegistry {
    pub fn new(entries: Vec<PeerEntry>) -> Self {
        let mut peers = BTreeMap::new();
        for entry in entries {
            if !entry.name.trim().is_empty() {
                peers.insert(entry.name.clone(), entry);
            }
        }
        Self { peers }
    }

    pub fn upsert(&mut self, entry: PeerEntry) -> Result<(), String> {
        let name = entry.name.trim().to_string();
        if name.is_empty() {
            return Err("peer name must not be empty".into());
        }
        ticket::parse_peer_addr(&entry.address)?;
        let mut normalized = entry;
        normalized.name = name;
        normalized.address = normalized.address.trim().to_string();
        self.peers.insert(normalized.name.clone(), normalized);
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> bool {
        self.peers.remove(name).is_some()
    }

    pub fn get(&self, name: &str) -> Option<PeerEntry> {
        self.peers.get(name).cloned()
    }

    pub fn entries(&self) -> Vec<PeerEntry> {
        self.peers.values().cloned().collect()
    }

    /// Collect all accepted PSKs for inbound server authentication: the local
    /// default PSK plus any per-peer PSKs configured on registered peers.
    pub fn accepted_psks(&self, default_psk: Option<&str>) -> Vec<String> {
        let mut psks = Vec::new();
        if let Some(p) = default_psk {
            if !p.is_empty() {
                psks.push(p.to_string());
            }
        }
        for entry in self.peers.values() {
            if let Ok(Some(p)) =
                auth::resolve_psk(entry.psk.as_deref(), entry.psk_file.as_deref())
            {
                if !psks.contains(&p) {
                    psks.push(p);
                }
            }
        }
        psks
    }
}

/// Resolved local peer identity and credentials.
#[derive(Debug, Clone)]
pub struct PeerLocalConfig {
    pub instance_name: String,
    pub bind_host: Option<String>,
    pub bind_port: Option<u16>,
    pub secret_key_path: Option<PathBuf>,
    pub relay_spec: Option<String>,
    pub ca_cert: Option<PathBuf>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    pub default_psk: Option<String>,
}

/// Active inbound authentication policy on the iroh endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerAuthPolicy {
    Mtls,
    Psk,
    MtlsAndPsk,
}

/// Resolved outbound authentication credentials for dialing a peer over iroh.
#[derive(Debug, Clone)]
pub enum ClientAuth {
    Mtls {
        ca_cert: PathBuf,
        cert: PathBuf,
        key: PathBuf,
        server_name: Option<String>,
    },
    Psk {
        psk: String,
    },
    MtlsAndPsk {
        ca_cert: PathBuf,
        cert: PathBuf,
        key: PathBuf,
        server_name: Option<String>,
        psk: String,
    },
}

fn default_instance_name() -> String {
    if let Ok(h) = std::env::var("HOSTNAME") {
        let trimmed = h.trim();
        if !trimmed.is_empty() {
            return auth::sanitize_peer_name(trimmed);
        }
    }
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..end]) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return auth::sanitize_peer_name(trimmed);
            }
        }
    }
    format!("tttt-{}", std::process::id())
}

impl PeerLocalConfig {
    pub fn from_config(config: &Config) -> Result<Self, String> {
        let default_psk =
            auth::resolve_psk(config.peer_psk.as_deref(), config.peer_psk_file.as_deref())?;
        let instance_name = config
            .peer_name
            .as_deref()
            .map(auth::sanitize_peer_name)
            .unwrap_or_else(default_instance_name);
        Ok(Self {
            instance_name,
            bind_host: config.peer_host.clone(),
            bind_port: config.peer_port,
            secret_key_path: config.peer_secret_key.clone(),
            relay_spec: config.peer_relay.clone(),
            ca_cert: config.peer_ca.clone(),
            cert: config.peer_cert.clone(),
            key: config.peer_key.clone(),
            default_psk,
        })
    }

    pub fn has_complete_mtls(&self) -> bool {
        self.ca_cert.is_some() && self.cert.is_some() && self.key.is_some()
    }

    pub fn has_partial_mtls(&self) -> bool {
        let count = usize::from(self.ca_cert.is_some())
            + usize::from(self.cert.is_some())
            + usize::from(self.key.is_some());
        count > 0 && count < 3
    }

    /// Determine the required inbound authentication policy. Refuses to allow
    /// an unauthenticated peer endpoint.
    pub fn server_auth_policy(&self, registry: &PeerRegistry) -> Result<ServerAuthPolicy, String> {
        if self.has_partial_mtls() {
            return Err(
                "incomplete mTLS configuration: --peer-ca, --peer-cert, and --peer-key must all be set"
                    .into(),
            );
        }
        let has_mtls = self.has_complete_mtls();
        let has_psk = !registry.accepted_psks(self.default_psk.as_deref()).is_empty();
        match (has_mtls, has_psk) {
            (true, true) => Ok(ServerAuthPolicy::MtlsAndPsk),
            (true, false) => Ok(ServerAuthPolicy::Mtls),
            (false, true) => Ok(ServerAuthPolicy::Psk),
            (false, false) => Err(
                "peer endpoint requires authentication: configure mTLS (--peer-ca/--peer-cert/--peer-key) or PSK (--peer-psk/--peer-psk-file)"
                    .into(),
            ),
        }
    }

    /// Resolve the outbound authentication credentials for a specific peer entry.
    pub fn resolve_client_auth(&self, peer: &PeerEntry) -> Result<ClientAuth, String> {
        let peer_psk = auth::resolve_psk(peer.psk.as_deref(), peer.psk_file.as_deref())?;
        let effective_psk = peer_psk.clone().or_else(|| self.default_psk.clone());
        let effective_ca = peer.ca_cert.clone().or_else(|| self.ca_cert.clone());

        let build_mtls = || -> Result<(PathBuf, PathBuf, PathBuf), String> {
            let ca = effective_ca.clone().ok_or_else(|| {
                format!(
                    "mTLS for peer '{}' requires a CA cert (--peer-ca or ca_cert)",
                    peer.name
                )
            })?;
            let cert = self
                .cert
                .clone()
                .ok_or_else(|| format!("mTLS for peer '{}' requires --peer-cert", peer.name))?;
            let key = self
                .key
                .clone()
                .ok_or_else(|| format!("mTLS for peer '{}' requires --peer-key", peer.name))?;
            Ok((ca, cert, key))
        };

        match peer.auth {
            Some(PeerAuthMode::Mtls) => {
                let (ca_cert, cert, key) = build_mtls()?;
                Ok(ClientAuth::Mtls {
                    ca_cert,
                    cert,
                    key,
                    server_name: peer.server_name.clone(),
                })
            }
            Some(PeerAuthMode::Psk) => {
                let psk = effective_psk.ok_or_else(|| {
                    format!(
                        "PSK auth for peer '{}' requires a PSK (peer psk/psk_file or --peer-psk/--peer-psk-file)",
                        peer.name
                    )
                })?;
                Ok(ClientAuth::Psk { psk })
            }
            None => {
                if peer_psk.is_some() && peer.ca_cert.is_none() {
                    return Ok(ClientAuth::Psk {
                        psk: peer_psk.unwrap(),
                    });
                }
                let can_mtls =
                    effective_ca.is_some() && self.cert.is_some() && self.key.is_some();
                match (can_mtls, effective_psk) {
                    (true, Some(psk)) => {
                        let (ca_cert, cert, key) = build_mtls()?;
                        Ok(ClientAuth::MtlsAndPsk {
                            ca_cert,
                            cert,
                            key,
                            server_name: peer.server_name.clone(),
                            psk,
                        })
                    }
                    (true, None) => {
                        let (ca_cert, cert, key) = build_mtls()?;
                        Ok(ClientAuth::Mtls {
                            ca_cert,
                            cert,
                            key,
                            server_name: peer.server_name.clone(),
                        })
                    }
                    (false, Some(psk)) => Ok(ClientAuth::Psk { psk }),
                    (false, None) => Err(format!(
                        "no authentication credentials configured for peer '{}': configure mTLS or PSK",
                        peer.name
                    )),
                }
            }
        }
    }
}

/// Shared handle to a live `iroh::Endpoint` running on its background tokio runtime.
/// Used by both the inbound accept loop and outbound MCP tool calls.
#[derive(Clone)]
pub struct PeerNode {
    pub endpoint: iroh::Endpoint,
    pub runtime: tokio::runtime::Handle,
    pub auth_policy: Option<ServerAuthPolicy>,
}

impl PeerNode {
    pub fn endpoint_id(&self) -> iroh::EndpointId {
        self.endpoint.id()
    }

    pub fn ticket(&self) -> Result<String, String> {
        let addr = self.endpoint.addr();
        ticket::encode_ticket(&addr)
    }

    /// Perform a single authenticated RPC call against a peer (blocking wrapper
    /// for synchronous MCP tool handlers).
    pub fn call_peer_blocking(
        &self,
        local_cfg: &PeerLocalConfig,
        peer: &PeerEntry,
        req: PeerRequest,
    ) -> Result<(PeerResponse, Duration), String> {
        let endpoint = self.endpoint.clone();
        let local_cfg = local_cfg.clone();
        let peer = peer.clone();
        self.runtime
            .block_on(call_peer_async(&endpoint, &local_cfg, &peer, req))
    }
}

/// Handle owning the background iroh peer node; call `shutdown()` on App drop.
pub struct PeerHandle {
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    pub node: PeerNode,
}

impl PeerHandle {
    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Start an `iroh::Endpoint` on a dedicated background thread.
///
/// If inbound auth is configured (`server_auth_policy` is `Ok`), the endpoint
/// accepts incoming connections on `PEER_ALPN`. If no inbound auth is configured
/// and `require_inbound_auth` is false (outbound-only mode where peers carry
/// per-peer PSKs added at runtime), the endpoint starts without inbound ALPNs.
pub fn start_peer_node(
    local_cfg: PeerLocalConfig,
    registry: SharedPeerRegistry,
    sessions: Arc<Mutex<SessionManager<AnyPty>>>,
    incoming_queue: SharedPeerIncomingQueue,
    require_inbound_auth: bool,
) -> Result<PeerHandle, String> {
    let policy_res = {
        let reg = registry.lock().unwrap();
        local_cfg.server_auth_policy(&reg)
    };
    let auth_policy = match policy_res {
        Ok(p) => Some(p),
        Err(e) if require_inbound_auth || local_cfg.has_partial_mtls() => return Err(e),
        Err(_) => None,
    };

    // Pre-load mTLS credentials up front so missing/corrupt cert files fail fast.
    let server_certs = match auth_policy {
        Some(ServerAuthPolicy::Mtls | ServerAuthPolicy::MtlsAndPsk) => {
            let creds = auth::CertCredentials::load(
                local_cfg.ca_cert.as_ref().unwrap(),
                local_cfg.cert.as_ref().unwrap(),
                local_cfg.key.as_ref().unwrap(),
            )?;
            Some(Arc::new(creds))
        }
        _ => None,
    };

    let relay_mode = ticket::parse_relay_mode(local_cfg.relay_spec.as_deref())?;
    let secret_key = match &local_cfg.secret_key_path {
        Some(path) => ticket::load_or_create_secret_key(path)?,
        None => iroh::SecretKey::generate(),
    };
    let bind_sock: Option<SocketAddr> = match (&local_cfg.bind_host, local_cfg.bind_port) {
        (Some(host), port) => {
            let ip: IpAddr = host
                .parse()
                .map_err(|e| format!("invalid --peer-host IP {host:?}: {e}"))?;
            Some(SocketAddr::new(ip, port.unwrap_or(0)))
        }
        (None, Some(port)) => Some(SocketAddr::from(([0, 0, 0, 0], port))),
        (None, None) => None,
    };

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<PeerNode, String>>(1);
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    std::thread::Builder::new()
        .name("tttt-peer-iroh".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("failed to create iroh peer runtime: {e}")));
                    return;
                }
            };
            let rt_handle = rt.handle().clone();

            rt.block_on(async move {
                let mut builder = match &relay_mode {
                    iroh::RelayMode::Disabled => {
                        iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                    }
                    _ => iroh::Endpoint::builder(iroh::endpoint::presets::N0)
                        .relay_mode(relay_mode.clone()),
                }
                .secret_key(secret_key);

                if auth_policy.is_some() {
                    builder = builder.alpns(vec![PEER_ALPN.to_vec()]);
                }
                if let Some(addr) = bind_sock {
                    builder = builder.clear_ip_transports();
                    match builder.bind_addr(addr) {
                        Ok(b) => builder = b,
                        Err(e) => {
                            let _ = ready_tx.send(Err(format!("invalid bind addr {addr}: {e}")));
                            return;
                        }
                    }
                }

                let endpoint = match builder.bind().await {
                    Ok(ep) => ep,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("failed to bind iroh endpoint: {e}")));
                        return;
                    }
                };

                let node = PeerNode {
                    endpoint: endpoint.clone(),
                    runtime: rt_handle,
                    auth_policy,
                };
                let _ = ready_tx.send(Ok(node));

                loop {
                    tokio::select! {
                        _ = &mut shutdown_rx => {
                            break;
                        }
                        incoming_opt = endpoint.accept(), if auth_policy.is_some() => {
                            let Some(incoming) = incoming_opt else {
                                break;
                            };
                            let policy = auth_policy.unwrap();
                            let local_id = endpoint.id();
                            let local_cfg = local_cfg.clone();
                            let server_certs = server_certs.clone();
                            let registry = registry.clone();
                            let sessions = sessions.clone();
                            let incoming_queue = incoming_queue.clone();
                            tokio::spawn(async move {
                                let _ = tokio::time::timeout(
                                    PEER_RPC_TIMEOUT,
                                    handle_iroh_connection(
                                        incoming,
                                        local_id,
                                        policy,
                                        local_cfg,
                                        server_certs,
                                        registry,
                                        sessions,
                                        incoming_queue,
                                    ),
                                )
                                .await;
                            });
                        }
                    }
                }

                endpoint.close().await;
            });
        })
        .map_err(|e| format!("failed to spawn iroh peer thread: {e}"))?;

    let node = ready_rx
        .recv()
        .map_err(|_| "iroh peer thread exited before binding".to_string())??;

    Ok(PeerHandle {
        shutdown_tx: Some(shutdown_tx),
        node,
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_iroh_connection(
    incoming: iroh::endpoint::Incoming,
    local_id: iroh::EndpointId,
    policy: ServerAuthPolicy,
    local_cfg: PeerLocalConfig,
    server_certs: Option<Arc<auth::CertCredentials>>,
    registry: SharedPeerRegistry,
    sessions: Arc<Mutex<SessionManager<AnyPty>>>,
    incoming_queue: SharedPeerIncomingQueue,
) -> Result<(), String> {
    let conn = incoming
        .await
        .map_err(|e| format!("iroh incoming connection failed: {e}"))?;
    let (mut send, mut recv) = conn
        .accept_bi()
        .await
        .map_err(|e| format!("iroh accept_bi failed: {e}"))?;

    let binding = auth::channel_binding_from_iroh(&conn, local_id, false)?;
    let mut authed_name: Option<String> = None;

    if matches!(policy, ServerAuthPolicy::Mtls | ServerAuthPolicy::MtlsAndPsk) {
        let creds = server_certs
            .as_ref()
            .ok_or_else(|| "server mTLS credentials missing".to_string())?;
        let name = auth::cert_server_handshake(
            &mut send,
            &mut recv,
            creds,
            &binding,
            &local_cfg.instance_name,
        )
        .await?;
        authed_name = Some(name);
    }

    if matches!(policy, ServerAuthPolicy::Psk | ServerAuthPolicy::MtlsAndPsk) {
        let accepted = {
            let reg = registry.lock().unwrap();
            reg.accepted_psks(local_cfg.default_psk.as_deref())
        };
        let name = auth::psk_server_handshake(
            &mut send,
            &mut recv,
            &accepted,
            &binding,
            &local_cfg.instance_name,
        )
        .await?;
        if authed_name.is_none() {
            authed_name = Some(name);
        }
    }

    let req: PeerRequest = read_frame(&mut recv).await?;
    let resp = dispatch_peer_request(
        req,
        &local_cfg.instance_name,
        authed_name.as_deref(),
        &sessions,
        &incoming_queue,
    );
    write_frame(&mut send, &resp).await?;
    let _ = send.finish();
    // Wait briefly for the client to finish reading and close the connection.
    let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
    Ok(())
}

/// Perform a single authenticated RPC call over an iroh QUIC connection.
pub async fn call_peer_async(
    endpoint: &iroh::Endpoint,
    local_cfg: &PeerLocalConfig,
    peer: &PeerEntry,
    req: PeerRequest,
) -> Result<(PeerResponse, Duration), String> {
    let addr = ticket::parse_peer_addr(&peer.address)?;
    let client_auth = local_cfg.resolve_client_auth(peer)?;
    let started = Instant::now();

    let fut = async {
        let conn = endpoint
            .connect(addr, PEER_ALPN)
            .await
            .map_err(|e| format!("iroh connect to peer '{}' failed: {e}", peer.name))?;
        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .map_err(|e| format!("iroh open_bi to peer '{}' failed: {e}", peer.name))?;

        let binding = auth::channel_binding_from_iroh(&conn, endpoint.id(), true)?;

        match client_auth {
            ClientAuth::Mtls {
                ca_cert,
                cert,
                key,
                server_name,
            } => {
                let creds = auth::CertCredentials::load(&ca_cert, &cert, &key)?;
                auth::cert_client_handshake(
                    &mut send,
                    &mut recv,
                    &creds,
                    &binding,
                    &local_cfg.instance_name,
                    server_name.as_deref(),
                )
                .await?;
            }
            ClientAuth::Psk { psk } => {
                auth::psk_client_handshake(
                    &mut send,
                    &mut recv,
                    psk.as_bytes(),
                    &binding,
                    &local_cfg.instance_name,
                )
                .await?;
            }
            ClientAuth::MtlsAndPsk {
                ca_cert,
                cert,
                key,
                server_name,
                psk,
            } => {
                let creds = auth::CertCredentials::load(&ca_cert, &cert, &key)?;
                auth::cert_client_handshake(
                    &mut send,
                    &mut recv,
                    &creds,
                    &binding,
                    &local_cfg.instance_name,
                    server_name.as_deref(),
                )
                .await?;
                auth::psk_client_handshake(
                    &mut send,
                    &mut recv,
                    psk.as_bytes(),
                    &binding,
                    &local_cfg.instance_name,
                )
                .await?;
            }
        }

        write_frame(&mut send, &req).await?;
        let _ = send.finish();
        let resp: PeerResponse = read_frame(&mut recv).await?;
        conn.close(0u32.into(), b"done");
        Ok::<PeerResponse, String>(resp)
    };

    let resp = tokio::time::timeout(PEER_RPC_TIMEOUT, fut)
        .await
        .map_err(|_| format!("timed out communicating with peer '{}'", peer.name))??;
    Ok((resp, started.elapsed()))
}

fn format_session_status(status: &SessionStatus) -> String {
    match status {
        SessionStatus::Running => "running".to_string(),
        SessionStatus::Exited(code) => format!("exited({code})"),
    }
}

pub(crate) fn dispatch_peer_request(
    req: PeerRequest,
    instance_name: &str,
    authed_name: Option<&str>,
    sessions: &Arc<Mutex<SessionManager<AnyPty>>>,
    incoming_queue: &SharedPeerIncomingQueue,
) -> PeerResponse {
    match req {
        PeerRequest::Ping => PeerResponse::Pong {
            name: instance_name.to_string(),
            version: PEER_PROTOCOL_VERSION.to_string(),
        },
        PeerRequest::SendMessage { from, message } => {
            if message.trim().is_empty() {
                return PeerResponse::Error {
                    message: "message must not be empty".to_string(),
                };
            }
            let target_id = {
                let mgr = sessions.lock().unwrap();
                let list = mgr.list();
                list.iter()
                    .find(|m| m.root)
                    .or_else(|| list.first())
                    .map(|m| m.id.clone())
            };
            let Some(delivered_to) = target_id else {
                return PeerResponse::Error {
                    message: "remote instance has no active sessions".to_string(),
                };
            };
            let sender = if !from.trim().is_empty() {
                auth::sanitize_peer_name(&from)
            } else if let Some(n) = authed_name {
                auth::sanitize_peer_name(n)
            } else {
                "peer".to_string()
            };
            incoming_queue
                .lock()
                .unwrap()
                .push_back(IncomingPeerMessage {
                    from: sender,
                    message,
                });
            PeerResponse::MessageDelivered {
                instance_name: instance_name.to_string(),
                delivered_to,
            }
        }
        PeerRequest::ListSessions => {
            let list = {
                let mgr = sessions.lock().unwrap();
                mgr.list()
                    .into_iter()
                    .map(|m| {
                        let idle_seconds =
                            mgr.get(&m.id).map(|s| s.idle_seconds() as u64).unwrap_or(0);
                        PeerSessionInfo {
                            id: m.id,
                            name: m.name,
                            command: m.command,
                            status: format_session_status(&m.status),
                            cols: m.cols,
                            rows: m.rows,
                            root: m.root,
                            idle_seconds,
                            working_dir: m.working_dir,
                        }
                    })
                    .collect()
            };
            PeerResponse::Sessions {
                instance_name: instance_name.to_string(),
                sessions: list,
            }
        }
        PeerRequest::GetScreen { session_id } => {
            let mgr = sessions.lock().unwrap();
            let resolved_id = match session_id {
                Some(id) if !id.trim().is_empty() => id,
                _ => {
                    let list = mgr.list();
                    match list.iter().find(|m| m.root).or_else(|| list.first()) {
                        Some(m) => m.id.clone(),
                        None => {
                            return PeerResponse::Error {
                                message: "remote instance has no active sessions".to_string(),
                            };
                        }
                    }
                }
            };
            match mgr.get(&resolved_id) {
                Ok(session) => {
                    let screen = session.get_screen();
                    let cursor = session.cursor_position();
                    let status = format_session_status(session.status());
                    PeerResponse::Screen {
                        instance_name: instance_name.to_string(),
                        session_id: resolved_id,
                        status,
                        screen,
                        cursor: [cursor.1, cursor.0],
                    }
                }
                Err(e) => PeerResponse::Error {
                    message: format!("session '{resolved_id}': {e}"),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::IntoRawFd;
    use tttt_pty::{PtySession, RestoredPty};

    fn dummy_any_pty() -> AnyPty {
        let pty = nix::pty::openpty(None, None).unwrap();
        let backend = RestoredPty::from_raw_fd(pty.master.into_raw_fd(), None).unwrap();
        AnyPty::Restored(backend)
    }

    fn make_sessions_with_root(screen_text: &str) -> Arc<Mutex<SessionManager<AnyPty>>> {
        let mut mgr = SessionManager::new();
        let mut root = PtySession::new("pty-1".into(), dummy_any_pty(), "claude".into(), 80, 24);
        root.set_root(true);
        root.inject_screen_data(screen_text.as_bytes());
        mgr.add_session(root).unwrap();

        let mut worker = PtySession::new("pty-2".into(), dummy_any_pty(), "codex".into(), 80, 24);
        worker.inject_screen_data(b"worker output line");
        mgr.add_session(worker).unwrap();

        Arc::new(Mutex::new(mgr))
    }

    fn local_offline_cfg(name: &str) -> PeerLocalConfig {
        PeerLocalConfig {
            instance_name: name.into(),
            bind_host: Some("127.0.0.1".into()),
            bind_port: None,
            secret_key_path: None,
            relay_spec: Some("disabled".into()),
            ca_cert: None,
            cert: None,
            key: None,
            default_psk: None,
        }
    }

    #[test]
    fn parse_cli_peer_accepts_endpoint_id_and_rejects_bad_input() {
        let key = iroh::SecretKey::generate();
        let id = key.public().to_string();
        let p = parse_cli_peer(&format!("worker-1={id}")).unwrap();
        assert_eq!(p.name, "worker-1");
        assert_eq!(p.address, id);

        assert!(parse_cli_peer("missing-eq").is_err());
        assert!(parse_cli_peer("=abc").is_err());
        assert!(parse_cli_peer("worker=127.0.0.1:7443").is_err());
    }

    #[test]
    fn server_refuses_unauthenticated_start_when_inbound_required() {
        let cfg = local_offline_cfg("node-a");
        let reg = Arc::new(Mutex::new(PeerRegistry::default()));
        let sessions = make_sessions_with_root("hi");
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let err = match start_peer_node(cfg, reg, sessions, queue, true) {
            Ok(_) => panic!("expected unauthenticated server to fail"),
            Err(e) => e,
        };
        assert!(err.contains("requires authentication"), "{err}");
    }

    #[test]
    fn dispatch_peer_requests_for_ping_send_list_and_screen() {
        let sessions = make_sessions_with_root("hello from root");
        let queue = Arc::new(Mutex::new(VecDeque::new()));

        match dispatch_peer_request(PeerRequest::Ping, "box-b", None, &sessions, &queue) {
            PeerResponse::Pong { name, version } => {
                assert_eq!(name, "box-b");
                assert_eq!(version, PEER_PROTOCOL_VERSION);
            }
            other => panic!("unexpected: {other:?}"),
        }

        match dispatch_peer_request(
            PeerRequest::SendMessage {
                from: "box-a".into(),
                message: "status update".into(),
            },
            "box-b",
            None,
            &sessions,
            &queue,
        ) {
            PeerResponse::MessageDelivered { delivered_to, .. } => {
                assert_eq!(delivered_to, "pty-1");
            }
            other => panic!("unexpected: {other:?}"),
        }
        let queued = queue.lock().unwrap().pop_front().unwrap();
        assert_eq!(queued.from, "box-a");
        assert_eq!(queued.message, "status update");

        match dispatch_peer_request(PeerRequest::ListSessions, "box-b", None, &sessions, &queue) {
            PeerResponse::Sessions { sessions: list, .. } => {
                assert_eq!(list.len(), 2);
                assert!(list.iter().any(|s| s.id == "pty-1" && s.root));
            }
            other => panic!("unexpected: {other:?}"),
        }

        match dispatch_peer_request(
            PeerRequest::GetScreen { session_id: None },
            "box-b",
            None,
            &sessions,
            &queue,
        ) {
            PeerResponse::Screen {
                session_id, screen, ..
            } => {
                assert_eq!(session_id, "pty-1");
                assert!(screen.contains("hello from root"), "{screen:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn e2e_iroh_psk_ping_send_and_get_screen() {
        let psk = certs::generate_psk();
        let mut srv_cfg = local_offline_cfg("node-b");
        srv_cfg.default_psk = Some(psk.clone());
        let srv_reg = Arc::new(Mutex::new(PeerRegistry::default()));
        let srv_sessions = make_sessions_with_root("iroh PSK root screen");
        let srv_queue = Arc::new(Mutex::new(VecDeque::new()));
        let srv_handle =
            start_peer_node(srv_cfg, srv_reg, srv_sessions, srv_queue.clone(), true).unwrap();
        assert_eq!(srv_handle.node.auth_policy, Some(ServerAuthPolicy::Psk));

        let mut cli_cfg = local_offline_cfg("node-a");
        cli_cfg.default_psk = Some(psk);
        let cli_reg = Arc::new(Mutex::new(PeerRegistry::default()));
        let cli_handle = start_peer_node(
            cli_cfg.clone(),
            cli_reg,
            make_sessions_with_root("cli"),
            Arc::new(Mutex::new(VecDeque::new())),
            false,
        )
        .unwrap();

        let srv_ticket = srv_handle.node.ticket().unwrap();
        let peer_entry = PeerEntry {
            name: "node-b".into(),
            address: srv_ticket,
            auth: Some(PeerAuthMode::Psk),
            psk: None,
            psk_file: None,
            ca_cert: None,
            server_name: None,
        };

        let (resp, _) = cli_handle
            .node
            .call_peer_blocking(&cli_cfg, &peer_entry, PeerRequest::Ping)
            .unwrap();
        assert!(matches!(resp, PeerResponse::Pong { ref name, .. } if name == "node-b"));

        let (resp, _) = cli_handle
            .node
            .call_peer_blocking(
                &cli_cfg,
                &peer_entry,
                PeerRequest::SendMessage {
                    from: "node-a".into(),
                    message: "hello over iroh psk".into(),
                },
            )
            .unwrap();
        assert!(matches!(resp, PeerResponse::MessageDelivered { .. }));
        let msg = srv_queue.lock().unwrap().pop_front().unwrap();
        assert_eq!(msg.from, "node-a");
        assert_eq!(msg.message, "hello over iroh psk");

        let (resp, _) = cli_handle
            .node
            .call_peer_blocking(
                &cli_cfg,
                &peer_entry,
                PeerRequest::GetScreen { session_id: None },
            )
            .unwrap();
        match resp {
            PeerResponse::Screen { screen, .. } => {
                assert!(screen.contains("iroh PSK root screen"), "{screen:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Wrong PSK must be rejected.
        let bad_peer = PeerEntry {
            psk: Some("definitely-wrong-psk".into()),
            ..peer_entry
        };
        assert!(cli_handle
            .node
            .call_peer_blocking(&cli_cfg, &bad_peer, PeerRequest::Ping)
            .is_err());

        cli_handle.shutdown();
        srv_handle.shutdown();
    }

    #[test]
    fn e2e_iroh_mtls_ping_send_and_get_screen() {
        let dir = tempfile::tempdir().unwrap();
        let (ca_cert, ca_key) =
            certs::init_ca(dir.path(), certs::DEFAULT_CA_CN, certs::DEFAULT_CA_ORG, false).unwrap();
        let (srv_cert, srv_key) = certs::gen_cert(
            "node-b", &ca_cert, &ca_key, dir.path(), &[], certs::DEFAULT_CA_CN, certs::DEFAULT_CA_ORG, false,
        ).unwrap();
        let (cli_cert, cli_key) = certs::gen_cert(
            "node-a", &ca_cert, &ca_key, dir.path(), &[], certs::DEFAULT_CA_CN, certs::DEFAULT_CA_ORG, false,
        ).unwrap();

        let rogue_dir = dir.path().join("rogue");
        let (rogue_ca, rogue_ca_key) =
            certs::init_ca(&rogue_dir, "rogue CA", "evil", false).unwrap();
        let (rogue_cert, rogue_key) = certs::gen_cert(
            "rogue", &rogue_ca, &rogue_ca_key, &rogue_dir, &[], "rogue CA", "evil", false,
        ).unwrap();

        let mut srv_cfg = local_offline_cfg("node-b");
        srv_cfg.ca_cert = Some(ca_cert.clone());
        srv_cfg.cert = Some(srv_cert);
        srv_cfg.key = Some(srv_key);
        let srv_handle = start_peer_node(
            srv_cfg,
            Arc::new(Mutex::new(PeerRegistry::default())),
            make_sessions_with_root("iroh mTLS root screen"),
            Arc::new(Mutex::new(VecDeque::new())),
            true,
        )
        .unwrap();
        assert_eq!(srv_handle.node.auth_policy, Some(ServerAuthPolicy::Mtls));

        let mut cli_cfg = local_offline_cfg("node-a");
        cli_cfg.ca_cert = Some(ca_cert.clone());
        cli_cfg.cert = Some(cli_cert);
        cli_cfg.key = Some(cli_key);
        let cli_handle = start_peer_node(
            cli_cfg.clone(),
            Arc::new(Mutex::new(PeerRegistry::default())),
            make_sessions_with_root("cli"),
            Arc::new(Mutex::new(VecDeque::new())),
            false,
        )
        .unwrap();

        let peer_entry = PeerEntry {
            name: "node-b".into(),
            address: srv_handle.node.ticket().unwrap(),
            auth: Some(PeerAuthMode::Mtls),
            psk: None,
            psk_file: None,
            ca_cert: None,
            server_name: Some("node-b".into()),
        };

        let (resp, _) = cli_handle
            .node
            .call_peer_blocking(&cli_cfg, &peer_entry, PeerRequest::Ping)
            .unwrap();
        assert!(matches!(resp, PeerResponse::Pong { ref name, .. } if name == "node-b"));

        let (resp, _) = cli_handle
            .node
            .call_peer_blocking(
                &cli_cfg,
                &peer_entry,
                PeerRequest::GetScreen { session_id: None },
            )
            .unwrap();
        match resp {
            PeerResponse::Screen { screen, .. } => {
                assert!(screen.contains("iroh mTLS root screen"), "{screen:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Rogue client presenting a cert from an untrusted CA must fail.
        let mut rogue_cfg = local_offline_cfg("rogue");
        rogue_cfg.ca_cert = Some(ca_cert);
        rogue_cfg.cert = Some(rogue_cert);
        rogue_cfg.key = Some(rogue_key);
        assert!(cli_handle
            .node
            .call_peer_blocking(&rogue_cfg, &peer_entry, PeerRequest::Ping)
            .is_err());

        cli_handle.shutdown();
        srv_handle.shutdown();
    }

    #[test]
    fn e2e_iroh_mcp_runtime_peer_add_send_and_read_screen() {
        use tttt_mcp::ToolHandler;

        let psk = certs::generate_psk();
        let mut srv_cfg = local_offline_cfg("remote-gpu");
        srv_cfg.default_psk = Some(psk.clone());
        let srv_queue = Arc::new(Mutex::new(VecDeque::new()));
        let srv_handle = start_peer_node(
            srv_cfg,
            Arc::new(Mutex::new(PeerRegistry::default())),
            make_sessions_with_root("GPU epoch 10/10 loss=0.042"),
            srv_queue.clone(),
            true,
        )
        .unwrap();

        let cli_cfg = local_offline_cfg("laptop");
        let cli_reg = Arc::new(Mutex::new(PeerRegistry::default()));
        let cli_handle = start_peer_node(
            cli_cfg.clone(),
            cli_reg.clone(),
            make_sessions_with_root("laptop"),
            Arc::new(Mutex::new(VecDeque::new())),
            false,
        )
        .unwrap();

        let mut handler = mcp::PeerToolHandler::new(cli_cfg, cli_reg, Some(cli_handle.node.clone()));
        handler
            .handle_tool_call(
                "tttt_peer_add",
                &serde_json::json!({
                    "name": "gpu",
                    "address": srv_handle.node.ticket().unwrap(),
                    "auth": "psk",
                    "psk": psk,
                }),
            )
            .unwrap();

        let pong = handler
            .handle_tool_call("tttt_peer_ping", &serde_json::json!({ "peer": "gpu" }))
            .unwrap();
        assert_eq!(pong["remote_name"], "remote-gpu");

        let sent = handler
            .handle_tool_call(
                "tttt_peer_send",
                &serde_json::json!({ "peer": "gpu", "message": "report metrics" }),
            )
            .unwrap();
        assert_eq!(sent["status"], "delivered");
        let incoming = srv_queue.lock().unwrap().pop_front().unwrap();
        assert_eq!(incoming.from, "laptop");
        assert_eq!(incoming.message, "report metrics");

        let listed = handler
            .handle_tool_call("tttt_peer_list_sessions", &serde_json::json!({ "peer": "gpu" }))
            .unwrap();
        assert_eq!(listed["sessions"].as_array().unwrap().len(), 2);

        let screen = handler
            .handle_tool_call("tttt_peer_get_screen", &serde_json::json!({ "peer": "gpu" }))
            .unwrap();
        assert!(screen["screen"]
            .as_str()
            .unwrap()
            .contains("GPU epoch 10/10 loss=0.042"));

        cli_handle.shutdown();
        srv_handle.shutdown();
    }

    #[test]
    fn e2e_iroh_mtls_and_psk_combined_defense_in_depth() {
        let dir = tempfile::tempdir().unwrap();
        let (ca_cert, ca_key) =
            certs::init_ca(dir.path(), certs::DEFAULT_CA_CN, certs::DEFAULT_CA_ORG, false).unwrap();
        let (srv_cert, srv_key) = certs::gen_cert(
            "node-b", &ca_cert, &ca_key, dir.path(), &[], certs::DEFAULT_CA_CN, certs::DEFAULT_CA_ORG, false,
        ).unwrap();
        let (cli_cert, cli_key) = certs::gen_cert(
            "node-a", &ca_cert, &ca_key, dir.path(), &[], certs::DEFAULT_CA_CN, certs::DEFAULT_CA_ORG, false,
        ).unwrap();
        let psk = certs::generate_psk();

        let mut srv_cfg = local_offline_cfg("node-b");
        srv_cfg.ca_cert = Some(ca_cert.clone());
        srv_cfg.cert = Some(srv_cert);
        srv_cfg.key = Some(srv_key);
        srv_cfg.default_psk = Some(psk.clone());
        let srv_handle = start_peer_node(
            srv_cfg,
            Arc::new(Mutex::new(PeerRegistry::default())),
            make_sessions_with_root("combined defense-in-depth screen"),
            Arc::new(Mutex::new(VecDeque::new())),
            true,
        )
        .unwrap();
        assert_eq!(
            srv_handle.node.auth_policy,
            Some(ServerAuthPolicy::MtlsAndPsk)
        );

        let mut cli_cfg = local_offline_cfg("node-a");
        cli_cfg.ca_cert = Some(ca_cert);
        cli_cfg.cert = Some(cli_cert);
        cli_cfg.key = Some(cli_key);
        cli_cfg.default_psk = Some(psk);
        let cli_handle = start_peer_node(
            cli_cfg.clone(),
            Arc::new(Mutex::new(PeerRegistry::default())),
            make_sessions_with_root("cli"),
            Arc::new(Mutex::new(VecDeque::new())),
            false,
        )
        .unwrap();

        let peer_entry = PeerEntry {
            name: "node-b".into(),
            address: srv_handle.node.ticket().unwrap(),
            auth: None,
            psk: None,
            psk_file: None,
            ca_cert: None,
            server_name: Some("node-b".into()),
        };

        let (resp, _) = cli_handle
            .node
            .call_peer_blocking(&cli_cfg, &peer_entry, PeerRequest::Ping)
            .unwrap();
        assert!(matches!(resp, PeerResponse::Pong { ref name, .. } if name == "node-b"));

        // Valid mTLS cert but wrong PSK must fail!
        let mut wrong_psk_cfg = cli_cfg.clone();
        wrong_psk_cfg.default_psk = Some("wrong-psk".into());
        assert!(cli_handle
            .node
            .call_peer_blocking(&wrong_psk_cfg, &peer_entry, PeerRequest::Ping)
            .is_err());

        cli_handle.shutdown();
        srv_handle.shutdown();
    }
}
