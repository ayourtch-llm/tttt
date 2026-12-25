//! MCP tool handler for peer-to-peer `tttt` communication over `iroh`.
//!
//! Exposed only when peer mode is opted into (via config or CLI flags).
//! Allows the agent to inspect its own iroh EndpointId/ticket, manage known
//! peers at runtime (`tttt_peer_add`, `tttt_peer_remove`, `tttt_peer_list`),
//! verify connectivity (`tttt_peer_ping`), send messages auto-injected into a
//! peer's root session (`tttt_peer_send`), and read a peer's sessions and
//! screens (`tttt_peer_list_sessions`, `tttt_peer_get_screen`).

use crate::config::{PeerAuthMode, PeerEntry};
use crate::peer::protocol::{PeerRequest, PeerResponse};
use crate::peer::{PeerLocalConfig, PeerNode, SharedPeerRegistry};
use serde_json::{json, Value};
use std::path::PathBuf;
use tttt_mcp::{McpError, Result, ToolHandler};

pub struct PeerToolHandler {
    local_cfg: PeerLocalConfig,
    registry: SharedPeerRegistry,
    node: Option<PeerNode>,
}

impl PeerToolHandler {
    pub fn new(
        local_cfg: PeerLocalConfig,
        registry: SharedPeerRegistry,
        node: Option<PeerNode>,
    ) -> Self {
        Self {
            local_cfg,
            registry,
            node,
        }
    }

    fn require_node(&self) -> Result<&PeerNode> {
        self.node
            .as_ref()
            .ok_or_else(|| McpError::Protocol("iroh peer endpoint is not running".into()))
    }

    fn lookup_peer(&self, name: &str) -> Result<PeerEntry> {
        let reg = self
            .registry
            .lock()
            .map_err(|e| McpError::Protocol(e.to_string()))?;
        reg.get(name).ok_or_else(|| {
            McpError::InvalidParams(format!(
                "unknown peer '{name}' (use tttt_peer_list or tttt_peer_add)"
            ))
        })
    }

    fn handle_list(&self) -> Result<Value> {
        let reg = self
            .registry
            .lock()
            .map_err(|e| McpError::Protocol(e.to_string()))?;
        let peers: Vec<Value> = reg
            .entries()
            .into_iter()
            .map(|p| {
                json!({
                    "name": p.name,
                    "address": p.address,
                    "auth": p.auth.map(|a| match a {
                        PeerAuthMode::Mtls => "mtls",
                        PeerAuthMode::Psk => "psk",
                    }),
                    "has_custom_psk": p.psk.is_some() || p.psk_file.is_some(),
                    "ca_cert": p.ca_cert.map(|c| c.display().to_string()),
                    "server_name": p.server_name,
                })
            })
            .collect();
        let (endpoint_id, ticket, accepting_inbound) = match &self.node {
            Some(n) => (
                Some(n.endpoint_id().to_string()),
                n.ticket().ok(),
                n.auth_policy.is_some(),
            ),
            None => (None, None, false),
        };
        Ok(json!({
            "instance_name": self.local_cfg.instance_name,
            "endpoint_id": endpoint_id,
            "ticket": ticket,
            "accepting_inbound": accepting_inbound,
            "default_auth": {
                "mtls": self.local_cfg.has_complete_mtls(),
                "psk": self.local_cfg.default_psk.is_some(),
            },
            "peers": peers,
        }))
    }

    fn handle_add(&self, args: &Value) -> Result<Value> {
        let name = args["name"]
            .as_str()
            .ok_or_else(|| McpError::InvalidParams("name required".into()))?
            .trim();
        let address = args["address"]
            .as_str()
            .ok_or_else(|| {
                McpError::InvalidParams("address required (iroh EndpointId or tttt-peer:<ticket>)".into())
            })?
            .trim();
        let auth = match args["auth"].as_str() {
            None => None,
            Some("mtls") => Some(PeerAuthMode::Mtls),
            Some("psk") => Some(PeerAuthMode::Psk),
            Some(other) => {
                return Err(McpError::InvalidParams(format!(
                    "invalid auth mode {other:?}: expected \"mtls\" or \"psk\""
                )));
            }
        };
        let psk = args["psk"].as_str().map(String::from);
        let psk_file = args["psk_file"].as_str().map(PathBuf::from);
        let ca_cert = args["ca_cert"].as_str().map(PathBuf::from);
        let server_name = args["server_name"].as_str().map(String::from);

        let entry = PeerEntry {
            name: name.to_string(),
            address: address.to_string(),
            auth,
            psk,
            psk_file,
            ca_cert,
            server_name,
        };
        let mut reg = self
            .registry
            .lock()
            .map_err(|e| McpError::Protocol(e.to_string()))?;
        reg.upsert(entry).map_err(McpError::InvalidParams)?;
        Ok(json!({
            "status": "ok",
            "name": name,
            "address": address,
        }))
    }

    fn handle_remove(&self, args: &Value) -> Result<Value> {
        let name = args["name"]
            .as_str()
            .ok_or_else(|| McpError::InvalidParams("name required".into()))?;
        let mut reg = self
            .registry
            .lock()
            .map_err(|e| McpError::Protocol(e.to_string()))?;
        let removed = reg.remove(name);
        Ok(json!({
            "status": if removed { "removed" } else { "not_found" },
            "name": name,
        }))
    }

    fn handle_ping(&self, args: &Value) -> Result<Value> {
        let peer_name = args["peer"]
            .as_str()
            .ok_or_else(|| McpError::InvalidParams("peer required".into()))?;
        let peer = self.lookup_peer(peer_name)?;
        let node = self.require_node()?;
        let (resp, elapsed) = node
            .call_peer_blocking(&self.local_cfg, &peer, PeerRequest::Ping)
            .map_err(McpError::Protocol)?;
        match resp {
            PeerResponse::Pong { name, version } => Ok(json!({
                "status": "ok",
                "peer": peer_name,
                "remote_name": name,
                "protocol_version": version,
                "latency_ms": elapsed.as_millis() as u64,
            })),
            PeerResponse::Error { message } => Err(McpError::Protocol(message)),
            other => Err(McpError::Protocol(format!(
                "unexpected peer response: {other:?}"
            ))),
        }
    }

    fn handle_send(&self, args: &Value) -> Result<Value> {
        let peer_name = args["peer"]
            .as_str()
            .ok_or_else(|| McpError::InvalidParams("peer required".into()))?;
        let message = args["message"]
            .as_str()
            .ok_or_else(|| McpError::InvalidParams("message required".into()))?;
        if message.trim().is_empty() {
            return Err(McpError::InvalidParams("message must not be empty".into()));
        }
        let peer = self.lookup_peer(peer_name)?;
        let node = self.require_node()?;
        let req = PeerRequest::SendMessage {
            from: self.local_cfg.instance_name.clone(),
            message: message.to_string(),
        };
        let (resp, _) = node
            .call_peer_blocking(&self.local_cfg, &peer, req)
            .map_err(McpError::Protocol)?;
        match resp {
            PeerResponse::MessageDelivered {
                instance_name,
                delivered_to,
            } => Ok(json!({
                "status": "delivered",
                "peer": peer_name,
                "remote_name": instance_name,
                "delivered_to": delivered_to,
            })),
            PeerResponse::Error { message } => Err(McpError::Protocol(message)),
            other => Err(McpError::Protocol(format!(
                "unexpected peer response: {other:?}"
            ))),
        }
    }

    fn handle_list_sessions(&self, args: &Value) -> Result<Value> {
        let peer_name = args["peer"]
            .as_str()
            .ok_or_else(|| McpError::InvalidParams("peer required".into()))?;
        let peer = self.lookup_peer(peer_name)?;
        let node = self.require_node()?;
        let (resp, _) = node
            .call_peer_blocking(&self.local_cfg, &peer, PeerRequest::ListSessions)
            .map_err(McpError::Protocol)?;
        match resp {
            PeerResponse::Sessions {
                instance_name,
                sessions,
            } => Ok(json!({
                "peer": peer_name,
                "remote_name": instance_name,
                "sessions": sessions,
            })),
            PeerResponse::Error { message } => Err(McpError::Protocol(message)),
            other => Err(McpError::Protocol(format!(
                "unexpected peer response: {other:?}"
            ))),
        }
    }

    fn handle_get_screen(&self, args: &Value) -> Result<Value> {
        let peer_name = args["peer"]
            .as_str()
            .ok_or_else(|| McpError::InvalidParams("peer required".into()))?;
        let session_id = args["session_id"].as_str().map(String::from);
        let peer = self.lookup_peer(peer_name)?;
        let node = self.require_node()?;
        let (resp, _) = node
            .call_peer_blocking(
                &self.local_cfg,
                &peer,
                PeerRequest::GetScreen { session_id },
            )
            .map_err(McpError::Protocol)?;
        match resp {
            PeerResponse::Screen {
                instance_name,
                session_id,
                status,
                screen,
                cursor,
            } => Ok(json!({
                "peer": peer_name,
                "remote_name": instance_name,
                "session_id": session_id,
                "status": status,
                "screen": screen,
                "cursor": cursor,
            })),
            PeerResponse::Error { message } => Err(McpError::Protocol(message)),
            other => Err(McpError::Protocol(format!(
                "unexpected peer response: {other:?}"
            ))),
        }
    }
}

pub fn peer_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "tttt_peer_list",
            "description": "List this instance's iroh EndpointId, shareable ticket, inbound status, and all configured remote tttt peers.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "tttt_peer_add",
            "description": "Add or update a remote tttt peer at runtime (by iroh EndpointId or tttt-peer:<ticket>). Survives live reloads (SIGUSR1/SIGUSR2).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Unique name for this peer (e.g. 'gpu-box')" },
                    "address": { "type": "string", "description": "Remote peer's iroh EndpointId (64-char hex) or tttt-peer:<ticket>" },
                    "auth": { "type": "string", "enum": ["mtls", "psk"], "description": "Optional auth mode override; defaults to this instance's configured peer auth" },
                    "psk": { "type": "string", "description": "Optional per-peer pre-shared key" },
                    "psk_file": { "type": "string", "description": "Optional path to a file containing a per-peer pre-shared key" },
                    "ca_cert": { "type": "string", "description": "Optional CA certificate PEM path override for mTLS" },
                    "server_name": { "type": "string", "description": "Optional expected X.509 subject/SAN name for certificate verification" }
                },
                "required": ["name", "address"]
            }
        }),
        json!({
            "name": "tttt_peer_remove",
            "description": "Remove a remote tttt peer by name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Name of the peer to remove" }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "tttt_peer_ping",
            "description": "Ping a remote tttt peer over iroh to verify connectivity and mutual authentication.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "peer": { "type": "string", "description": "Name of the peer to ping" }
                },
                "required": ["peer"]
            }
        }),
        json!({
            "name": "tttt_peer_send",
            "description": "Send a message to a remote tttt peer over iroh. The message is automatically injected into the peer's root agent session prefixed with [PEER:<your-instance-name>].",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "peer": { "type": "string", "description": "Name of the target peer" },
                    "message": { "type": "string", "description": "Message text to deliver to the remote root agent" }
                },
                "required": ["peer", "message"]
            }
        }),
        json!({
            "name": "tttt_peer_list_sessions",
            "description": "List active terminal sessions on a remote tttt peer.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "peer": { "type": "string", "description": "Name of the target peer" }
                },
                "required": ["peer"]
            }
        }),
        json!({
            "name": "tttt_peer_get_screen",
            "description": "Read the current terminal screen of a session on a remote tttt peer (defaults to the peer's root session if session_id is omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "peer": { "type": "string", "description": "Name of the target peer" },
                    "session_id": { "type": "string", "description": "Optional remote session ID (defaults to the remote root session)" }
                },
                "required": ["peer"]
            }
        }),
    ]
}

impl ToolHandler for PeerToolHandler {
    fn handle_tool_call(&mut self, name: &str, args: &Value) -> Result<Value> {
        match name {
            "tttt_peer_list" => self.handle_list(),
            "tttt_peer_add" => self.handle_add(args),
            "tttt_peer_remove" => self.handle_remove(args),
            "tttt_peer_ping" => self.handle_ping(args),
            "tttt_peer_send" => self.handle_send(args),
            "tttt_peer_list_sessions" => self.handle_list_sessions(args),
            "tttt_peer_get_screen" => self.handle_get_screen(args),
            _ => Err(McpError::ToolNotFound(name.to_string())),
        }
    }

    fn tool_definitions(&self) -> Vec<Value> {
        peer_tool_definitions()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::PeerRegistry;
    use std::sync::{Arc, Mutex};

    fn test_handler() -> PeerToolHandler {
        let cfg = PeerLocalConfig {
            instance_name: "local-box".into(),
            bind_host: None,
            bind_port: None,
            secret_key_path: None,
            relay_spec: Some("disabled".into()),
            ca_cert: None,
            cert: None,
            key: None,
            default_psk: Some("secret-key".into()),
        };
        let reg = Arc::new(Mutex::new(PeerRegistry::default()));
        PeerToolHandler::new(cfg, reg, None)
    }

    #[test]
    fn peer_add_list_remove_never_leaks_psk() {
        let mut h = test_handler();
        assert_eq!(h.tool_definitions().len(), 7);
        let remote_id = iroh::SecretKey::generate().public().to_string();

        let res = h
            .handle_tool_call(
                "tttt_peer_add",
                &json!({
                    "name": "worker-1",
                    "address": remote_id,
                    "auth": "psk",
                    "psk": "super-secret-value"
                }),
            )
            .unwrap();
        assert_eq!(res["status"], "ok");

        let listed = h.handle_tool_call("tttt_peer_list", &json!({})).unwrap();
        let serialized = listed.to_string();
        assert!(
            !serialized.contains("super-secret-value") && !serialized.contains("secret-key"),
            "PSK must never leak in tttt_peer_list output: {serialized}"
        );
        assert_eq!(listed["peers"].as_array().unwrap().len(), 1);
        assert_eq!(listed["peers"][0]["name"], "worker-1");
        assert_eq!(listed["peers"][0]["has_custom_psk"], true);

        let removed = h
            .handle_tool_call("tttt_peer_remove", &json!({ "name": "worker-1" }))
            .unwrap();
        assert_eq!(removed["status"], "removed");

        let listed2 = h.handle_tool_call("tttt_peer_list", &json!({})).unwrap();
        assert!(listed2["peers"].as_array().unwrap().is_empty());
    }

    #[test]
    fn peer_add_rejects_bad_address_and_auth() {
        let mut h = test_handler();
        let remote_id = iroh::SecretKey::generate().public().to_string();
        assert!(h
            .handle_tool_call(
                "tttt_peer_add",
                &json!({ "name": "x", "address": "127.0.0.1:7443" }),
            )
            .is_err());
        assert!(h
            .handle_tool_call(
                "tttt_peer_add",
                &json!({ "name": "x", "address": remote_id, "auth": "bogus" }),
            )
            .is_err());
    }
}
