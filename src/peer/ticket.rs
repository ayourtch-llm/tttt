//! Iroh peer addressing (EndpointId / ticket) and persistent SecretKey helpers.
//!
//! Peers can be addressed either by:
//! - a raw `iroh::EndpointId` (64-char hex Ed25519 public key, discovered via
//!   iroh's address lookup / n0 relays), or
//! - a `tttt-peer:<base64url>` ticket encoding a full `iroh::EndpointAddr`
//!   (EndpointId + direct IP/UDP socket addresses + optional relay URL), which
//!   also works in LAN-only / `RelayMode::Disabled` environments.

use base64::Engine;
use iroh::{EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey};
use std::path::Path;
use std::str::FromStr;

pub const TICKET_PREFIX: &str = "tttt-peer:";

/// Encode an `iroh::EndpointAddr` into a copy-pasteable `tttt-peer:<base64url>` ticket.
pub fn encode_ticket(addr: &EndpointAddr) -> Result<String, String> {
    let json = serde_json::to_vec(addr).map_err(|e| format!("serialize EndpointAddr: {e}"))?;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
    Ok(format!("{TICKET_PREFIX}{b64}"))
}

/// Parse either a `tttt-peer:<base64url>` ticket or a raw `iroh::EndpointId`
/// string into an `iroh::EndpointAddr`.
pub fn parse_peer_addr(input: &str) -> Result<EndpointAddr, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("peer address must not be empty".into());
    }
    if let Some(b64) = trimmed.strip_prefix(TICKET_PREFIX) {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(b64)
            .map_err(|e| format!("invalid base64 in peer ticket: {e}"))?;
        let addr: EndpointAddr =
            serde_json::from_slice(&bytes).map_err(|e| format!("invalid peer ticket JSON: {e}"))?;
        return Ok(addr);
    }
    let id = EndpointId::from_str(trimmed).map_err(|e| {
        format!("peer address must be an iroh EndpointId or '{TICKET_PREFIX}<ticket>': {e}")
    })?;
    Ok(EndpointAddr::from(id))
}

/// Load a persistent `iroh::SecretKey` from `path`, or generate and save a new
/// one (mode `0600`) if the file does not exist yet.
pub fn load_or_create_secret_key(path: &Path) -> Result<SecretKey, String> {
    if path.exists() {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read iroh secret key {}: {e}", path.display()))?;
        let trimmed = raw.trim();
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(trimmed)
            .map_err(|e| format!("invalid base64 in secret key {}: {e}", path.display()))?;
        let arr: [u8; 32] = bytes.try_into().map_err(|_| {
            format!("secret key {} must decode to exactly 32 bytes", path.display())
        })?;
        return Ok(SecretKey::from_bytes(&arr));
    }
    let key = SecretKey::generate();
    save_secret_key(path, &key)?;
    Ok(key)
}

/// Save an `iroh::SecretKey` to `path` with mode `0600`.
pub fn save_secret_key(path: &Path, key: &SecretKey) -> Result<(), String> {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.to_bytes());
    crate::peer::certs::write_secret_file(path, &format!("{b64}\n"))
        .map_err(|e| format!("failed to write secret key {}: {e}", path.display()))
}

/// Parse `--peer-relay` / `peer_relay` setting (`default`, `disabled`/`none`,
/// or a custom relay `https://...` URL).
pub fn parse_relay_mode(spec: Option<&str>) -> Result<RelayMode, String> {
    match spec.map(str::trim) {
        None | Some("") | Some("default") => Ok(RelayMode::Default),
        Some("disabled") | Some("none") => Ok(RelayMode::Disabled),
        Some(url_str) => {
            let url = RelayUrl::from_str(url_str)
                .map_err(|e| format!("invalid --peer-relay URL {url_str:?}: {e}"))?;
            Ok(RelayMode::Custom(RelayMap::from(url)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[test]
    fn ticket_roundtrip_preserves_id_ip_and_relay() {
        let key = SecretKey::generate();
        let sock: SocketAddr = "127.0.0.1:45678".parse().unwrap();
        let relay: iroh::RelayUrl = "https://relay.example.com/".parse().unwrap();
        let addr = EndpointAddr::new(key.public())
            .with_ip_addr(sock)
            .with_relay_url(relay.clone());

        let ticket = encode_ticket(&addr).unwrap();
        assert!(ticket.starts_with(TICKET_PREFIX), "ticket: {ticket}");

        let decoded = parse_peer_addr(&ticket).unwrap();
        assert_eq!(decoded.id, key.public());
        assert!(decoded.ip_addrs().any(|a| *a == sock));
        assert!(decoded.relay_urls().any(|r| *r == relay));
    }

    #[test]
    fn parse_peer_addr_accepts_raw_endpoint_id() {
        let key = SecretKey::generate();
        let id_str = key.public().to_string();
        let parsed = parse_peer_addr(&id_str).unwrap();
        assert_eq!(parsed.id, key.public());
    }

    #[test]
    fn parse_peer_addr_rejects_garbage_and_empty() {
        assert!(parse_peer_addr("").is_err());
        assert!(parse_peer_addr("not-an-endpoint-id").is_err());
        assert!(parse_peer_addr("tttt-peer:!!!not-base64!!!").is_err());
        assert!(parse_peer_addr("127.0.0.1:7443").is_err());
    }

    #[test]
    fn load_or_create_secret_key_persists_stable_identity_with_0600() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("nested/peer.key");

        let k1 = load_or_create_secret_key(&key_path).unwrap();
        assert!(key_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "secret key must be mode 0600");
        }

        let k2 = load_or_create_secret_key(&key_path).unwrap();
        assert_eq!(k1.public(), k2.public(), "reloaded key must keep same EndpointId");
    }

    #[test]
    fn parse_relay_mode_handles_default_disabled_custom_and_invalid() {
        assert!(matches!(parse_relay_mode(None).unwrap(), RelayMode::Default));
        assert!(matches!(
            parse_relay_mode(Some("default")).unwrap(),
            RelayMode::Default
        ));
        assert!(matches!(
            parse_relay_mode(Some("disabled")).unwrap(),
            RelayMode::Disabled
        ));
        assert!(matches!(
            parse_relay_mode(Some("none")).unwrap(),
            RelayMode::Disabled
        ));
        assert!(matches!(
            parse_relay_mode(Some("https://relay.example.com/")).unwrap(),
            RelayMode::Custom(_)
        ));
        assert!(parse_relay_mode(Some("not a url")).is_err());
    }
}
