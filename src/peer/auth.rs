//! Mutual authentication over iroh QUIC channels (PSK and X.509 certificates).
//!
//! Both authentication modes bind every proof to:
//! 1. A 32-byte channel-binding value exported from the active iroh QUIC TLS 1.3
//!    connection via `Connection::export_keying_material`, AND
//! 2. Both endpoints' cryptographic `iroh::EndpointId`s (`client_id`, `server_id`).
//!
//! This makes MITM, relay tampering, and replay attacks cryptographically
//! impossible even when traffic traverses untrusted iroh relays.

use crate::peer::protocol::{
    read_frame, write_frame, AuthClientMsg, AuthServerMsg, CertAuthClientMsg, CertAuthServerMsg,
};
use base64::Engine;
use rand::RngCore;
use ring::hmac;
use std::path::Path;
use tokio::io::{AsyncRead, AsyncWrite};

const EXPORTER_LABEL: &[u8] = b"EXPORTER-tttt-peer-v1";
const DOMAIN_PSK_C2S: &[u8] = b"tttt-peer-psk-c2s-v1";
const DOMAIN_PSK_S2C: &[u8] = b"tttt-peer-psk-s2c-v1";
const DOMAIN_CERT_C2S: &[u8] = b"tttt-peer-cert-c2s-v1";
const DOMAIN_CERT_S2C: &[u8] = b"tttt-peer-cert-s2c-v1";

/// Channel context shared identically by both ends of an iroh QUIC connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelBinding {
    pub ekm: [u8; 32],
    pub client_id: [u8; 32],
    pub server_id: [u8; 32],
}

/// Derive the `ChannelBinding` from an established `iroh::endpoint::Connection`.
pub fn channel_binding_from_iroh(
    conn: &iroh::endpoint::Connection,
    local_id: iroh::EndpointId,
    is_client: bool,
) -> Result<ChannelBinding, String> {
    let mut ekm = [0u8; 32];
    conn.export_keying_material(&mut ekm, EXPORTER_LABEL, b"")
        .map_err(|e| format!("iroh QUIC exporter channel binding failed: {e:?}"))?;
    let remote_id = conn.remote_id();
    let (client_id, server_id) = if is_client {
        (*local_id.as_bytes(), *remote_id.as_bytes())
    } else {
        (*remote_id.as_bytes(), *local_id.as_bytes())
    };
    Ok(ChannelBinding {
        ekm,
        client_id,
        server_id,
    })
}

fn psk_transcript(
    domain: &[u8],
    binding: &ChannelBinding,
    nonce: &[u8; 32],
    name: &str,
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(domain.len() + 1 + 32 * 4 + 4 + name.len());
    msg.extend_from_slice(domain);
    msg.push(0u8);
    msg.extend_from_slice(&binding.ekm);
    msg.extend_from_slice(&binding.client_id);
    msg.extend_from_slice(&binding.server_id);
    msg.extend_from_slice(nonce);
    msg.extend_from_slice(&(name.len() as u32).to_be_bytes());
    msg.extend_from_slice(name.as_bytes());
    msg
}

fn compute_mac(
    psk: &[u8],
    domain: &[u8],
    binding: &ChannelBinding,
    nonce: &[u8; 32],
    name: &str,
) -> Vec<u8> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, psk);
    let msg = psk_transcript(domain, binding, nonce, name);
    hmac::sign(&key, &msg).as_ref().to_vec()
}

fn verify_mac(
    psk: &[u8],
    domain: &[u8],
    binding: &ChannelBinding,
    nonce: &[u8; 32],
    name: &str,
    tag: &[u8],
) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, psk);
    let msg = psk_transcript(domain, binding, nonce, name);
    hmac::verify(&key, &msg, tag).is_ok()
}

/// Client side of the mutual PSK handshake over an iroh QUIC bi-stream.
pub async fn psk_client_handshake<W, R>(
    send: &mut W,
    recv: &mut R,
    psk: &[u8],
    binding: &ChannelBinding,
    client_name: &str,
) -> Result<String, String>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    if psk.is_empty() {
        return Err("PSK must not be empty".into());
    }
    let mut nonce = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut nonce);
    let mac = compute_mac(psk, DOMAIN_PSK_C2S, binding, &nonce, client_name);

    let msg = AuthClientMsg {
        name: client_name.to_string(),
        nonce: base64::engine::general_purpose::STANDARD.encode(nonce),
        mac: base64::engine::general_purpose::STANDARD.encode(mac),
    };
    write_frame(send, &msg).await?;

    let resp: AuthServerMsg = read_frame(recv)
        .await
        .map_err(|e| format!("PSK server auth failed: {e}"))?;
    let server_mac = base64::engine::general_purpose::STANDARD
        .decode(resp.mac.trim())
        .map_err(|_| "invalid base64 in server auth MAC".to_string())?;
    if !verify_mac(psk, DOMAIN_PSK_S2C, binding, &nonce, &resp.name, &server_mac) {
        return Err("PSK mutual authentication failed: server proof mismatch".into());
    }
    Ok(resp.name)
}

/// Server side of the mutual PSK handshake over an iroh QUIC bi-stream.
pub async fn psk_server_handshake<W, R>(
    send: &mut W,
    recv: &mut R,
    accepted_psks: &[String],
    binding: &ChannelBinding,
    server_name: &str,
) -> Result<String, String>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    if accepted_psks.is_empty() {
        return Err("server has no PSKs configured".into());
    }
    let req: AuthClientMsg = read_frame(recv)
        .await
        .map_err(|e| format!("failed to read PSK client auth: {e}"))?;
    let nonce_vec = base64::engine::general_purpose::STANDARD
        .decode(req.nonce.trim())
        .map_err(|_| "invalid base64 in client nonce".to_string())?;
    let nonce: [u8; 32] = nonce_vec
        .try_into()
        .map_err(|_| "client nonce must be 32 bytes".to_string())?;
    let client_mac = base64::engine::general_purpose::STANDARD
        .decode(req.mac.trim())
        .map_err(|_| "invalid base64 in client MAC".to_string())?;

    let matched_psk = accepted_psks
        .iter()
        .find(|candidate| {
            !candidate.is_empty()
                && verify_mac(
                    candidate.as_bytes(),
                    DOMAIN_PSK_C2S,
                    binding,
                    &nonce,
                    &req.name,
                    &client_mac,
                )
        })
        .ok_or_else(|| "PSK authentication rejected: invalid credentials".to_string())?;

    let server_mac = compute_mac(
        matched_psk.as_bytes(),
        DOMAIN_PSK_S2C,
        binding,
        &nonce,
        server_name,
    );
    let resp = AuthServerMsg {
        name: server_name.to_string(),
        mac: base64::engine::general_purpose::STANDARD.encode(server_mac),
    };
    write_frame(send, &resp).await?;
    Ok(req.name)
}

/// Local X.509 credentials used for mutual certificate authentication over iroh.
pub struct CertCredentials {
    pub ca_certs: Vec<rustls::pki_types::CertificateDer<'static>>,
    pub cert_chain: Vec<rustls::pki_types::CertificateDer<'static>>,
    pub private_key: rustls::pki_types::PrivateKeyDer<'static>,
}

impl CertCredentials {
    pub fn load(ca_path: &Path, cert_path: &Path, key_path: &Path) -> Result<Self, String> {
        Ok(Self {
            ca_certs: crate::peer::certs::load_certs_pem(ca_path)?,
            cert_chain: crate::peer::certs::load_certs_pem(cert_path)?,
            private_key: crate::peer::certs::load_private_key_pem(key_path)?,
        })
    }
}

fn encode_cert_chain(chain: &[rustls::pki_types::CertificateDer<'_>]) -> Vec<String> {
    chain
        .iter()
        .map(|c| base64::engine::general_purpose::STANDARD.encode(c.as_ref()))
        .collect()
}

fn decode_cert_chain(
    b64_chain: &[String],
) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>, String> {
    if b64_chain.is_empty() {
        return Err("empty certificate chain".into());
    }
    b64_chain
        .iter()
        .map(|s| {
            base64::engine::general_purpose::STANDARD
                .decode(s.trim())
                .map(rustls::pki_types::CertificateDer::from)
                .map_err(|_| "invalid base64 in peer certificate chain".to_string())
        })
        .collect()
}

fn cert_c2s_transcript(binding: &ChannelBinding, nonce_c: &[u8; 32], client_name: &str) -> Vec<u8> {
    let mut msg = Vec::with_capacity(DOMAIN_CERT_C2S.len() + 1 + 32 * 4 + 4 + client_name.len());
    msg.extend_from_slice(DOMAIN_CERT_C2S);
    msg.push(0u8);
    msg.extend_from_slice(&binding.ekm);
    msg.extend_from_slice(&binding.client_id);
    msg.extend_from_slice(&binding.server_id);
    msg.extend_from_slice(nonce_c);
    msg.extend_from_slice(&(client_name.len() as u32).to_be_bytes());
    msg.extend_from_slice(client_name.as_bytes());
    msg
}

fn cert_s2c_transcript(
    binding: &ChannelBinding,
    nonce_c: &[u8; 32],
    nonce_s: &[u8; 32],
    server_name: &str,
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(DOMAIN_CERT_S2C.len() + 1 + 32 * 5 + 4 + server_name.len());
    msg.extend_from_slice(DOMAIN_CERT_S2C);
    msg.push(0u8);
    msg.extend_from_slice(&binding.ekm);
    msg.extend_from_slice(&binding.client_id);
    msg.extend_from_slice(&binding.server_id);
    msg.extend_from_slice(nonce_c);
    msg.extend_from_slice(nonce_s);
    msg.extend_from_slice(&(server_name.len() as u32).to_be_bytes());
    msg.extend_from_slice(server_name.as_bytes());
    msg
}

/// Client side of mutual X.509 certificate authentication bound to the iroh QUIC channel.
pub async fn cert_client_handshake<W, R>(
    send: &mut W,
    recv: &mut R,
    creds: &CertCredentials,
    binding: &ChannelBinding,
    client_name: &str,
    expected_server_subject: Option<&str>,
) -> Result<String, String>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let mut nonce_c = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut nonce_c);
    let transcript_c = cert_c2s_transcript(binding, &nonce_c, client_name);
    let (alg, sig_c) = crate::peer::certs::sign_transcript(&creds.private_key, &transcript_c)?;

    let msg = CertAuthClientMsg {
        name: client_name.to_string(),
        nonce: base64::engine::general_purpose::STANDARD.encode(nonce_c),
        cert_chain: encode_cert_chain(&creds.cert_chain),
        alg: alg.to_string(),
        signature: base64::engine::general_purpose::STANDARD.encode(sig_c),
    };
    write_frame(send, &msg).await?;

    let resp: CertAuthServerMsg = read_frame(recv)
        .await
        .map_err(|e| format!("mTLS server auth failed: {e}"))?;
    let nonce_s_vec = base64::engine::general_purpose::STANDARD
        .decode(resp.nonce.trim())
        .map_err(|_| "invalid base64 in server auth nonce".to_string())?;
    let nonce_s: [u8; 32] = nonce_s_vec
        .try_into()
        .map_err(|_| "server auth nonce must be 32 bytes".to_string())?;
    let server_chain = decode_cert_chain(&resp.cert_chain)?;
    let sig_s = base64::engine::general_purpose::STANDARD
        .decode(resp.signature.trim())
        .map_err(|_| "invalid base64 in server auth signature".to_string())?;

    let transcript_s = cert_s2c_transcript(binding, &nonce_c, &nonce_s, &resp.name);
    crate::peer::certs::verify_peer_cert_and_signature(
        &server_chain,
        &creds.ca_certs,
        webpki::KeyUsage::server_auth(),
        expected_server_subject,
        &resp.alg,
        &transcript_s,
        &sig_s,
    )?;
    Ok(resp.name)
}

/// Server side of mutual X.509 certificate authentication bound to the iroh QUIC channel.
pub async fn cert_server_handshake<W, R>(
    send: &mut W,
    recv: &mut R,
    creds: &CertCredentials,
    binding: &ChannelBinding,
    server_name: &str,
) -> Result<String, String>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let req: CertAuthClientMsg = read_frame(recv)
        .await
        .map_err(|e| format!("failed to read mTLS client auth: {e}"))?;
    let nonce_c_vec = base64::engine::general_purpose::STANDARD
        .decode(req.nonce.trim())
        .map_err(|_| "invalid base64 in client auth nonce".to_string())?;
    let nonce_c: [u8; 32] = nonce_c_vec
        .try_into()
        .map_err(|_| "client auth nonce must be 32 bytes".to_string())?;
    let client_chain = decode_cert_chain(&req.cert_chain)?;
    let sig_c = base64::engine::general_purpose::STANDARD
        .decode(req.signature.trim())
        .map_err(|_| "invalid base64 in client auth signature".to_string())?;

    let transcript_c = cert_c2s_transcript(binding, &nonce_c, &req.name);
    crate::peer::certs::verify_peer_cert_and_signature(
        &client_chain,
        &creds.ca_certs,
        webpki::KeyUsage::client_auth(),
        None,
        &req.alg,
        &transcript_c,
        &sig_c,
    )?;

    let mut nonce_s = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut nonce_s);
    let transcript_s = cert_s2c_transcript(binding, &nonce_c, &nonce_s, server_name);
    let (alg, sig_s) = crate::peer::certs::sign_transcript(&creds.private_key, &transcript_s)?;

    let resp = CertAuthServerMsg {
        name: server_name.to_string(),
        nonce: base64::engine::general_purpose::STANDARD.encode(nonce_s),
        cert_chain: encode_cert_chain(&creds.cert_chain),
        alg: alg.to_string(),
        signature: base64::engine::general_purpose::STANDARD.encode(sig_s),
    };
    write_frame(send, &resp).await?;
    Ok(req.name)
}

/// Resolve a PSK from an inline value or a file path (trimming trailing
/// whitespace/newlines from file contents).
pub fn resolve_psk(
    inline: Option<&str>,
    file: Option<&Path>,
) -> Result<Option<String>, String> {
    if let Some(s) = inline {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("pre-shared key must not be empty".into());
        }
        return Ok(Some(trimmed.to_string()));
    }
    if let Some(path) = file {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read PSK file {}: {e}", path.display()))?;
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err(format!("PSK file {} is empty", path.display()));
        }
        return Ok(Some(trimmed.to_string()));
    }
    Ok(None)
}

/// Sanitize a peer name before embedding it in `[PEER:<name>]` terminal text.
pub fn sanitize_peer_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control() && *c != '[' && *c != ']')
        .take(64)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "peer".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::certs;

    fn sample_binding(ekm_byte: u8) -> ChannelBinding {
        ChannelBinding {
            ekm: [ekm_byte; 32],
            client_id: [0x01; 32],
            server_id: [0x02; 32],
        }
    }

    #[tokio::test]
    async fn psk_mutual_handshake_succeeds_with_matching_key_and_binding() {
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (mut c_recv, mut c_send) = tokio::io::split(client_io);
        let (mut s_recv, mut s_send) = tokio::io::split(server_io);
        let binding = sample_binding(0x42);
        let psk = "super-secret-shared-key";
        let server_psks = vec!["other-key".to_string(), psk.to_string()];

        let server_task = tokio::spawn(async move {
            psk_server_handshake(&mut s_send, &mut s_recv, &server_psks, &binding, "node-b").await
        });
        let c_res = psk_client_handshake(&mut c_send, &mut c_recv, psk.as_bytes(), &binding, "node-a").await;
        let s_res = server_task.await.unwrap();
        assert_eq!(c_res.unwrap(), "node-b");
        assert_eq!(s_res.unwrap(), "node-a");
    }

    #[tokio::test]
    async fn psk_handshake_rejects_wrong_key() {
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (mut c_recv, mut c_send) = tokio::io::split(client_io);
        let (mut s_recv, mut s_send) = tokio::io::split(server_io);
        let binding = sample_binding(0x11);
        let server_psks = vec!["right-key".to_string()];

        let server_task = tokio::spawn(async move {
            psk_server_handshake(&mut s_send, &mut s_recv, &server_psks, &binding, "node-b").await
        });
        let c_res = psk_client_handshake(&mut c_send, &mut c_recv, b"wrong-key", &binding, "node-a").await;
        let s_res = server_task.await.unwrap();
        assert!(s_res.is_err());
        assert!(c_res.is_err());
    }

    #[tokio::test]
    async fn psk_handshake_rejects_mitm_different_channel_binding() {
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (mut c_recv, mut c_send) = tokio::io::split(client_io);
        let (mut s_recv, mut s_send) = tokio::io::split(server_io);
        let binding_client = sample_binding(0xAA);
        let binding_server = sample_binding(0xBB);
        let psk = "same-shared-key";
        let server_psks = vec![psk.to_string()];

        let server_task = tokio::spawn(async move {
            psk_server_handshake(&mut s_send, &mut s_recv, &server_psks, &binding_server, "node-b").await
        });
        let c_res = psk_client_handshake(&mut c_send, &mut c_recv, psk.as_bytes(), &binding_client, "node-a").await;
        let s_res = server_task.await.unwrap();
        assert!(s_res.is_err());
        assert!(c_res.is_err());
    }

    fn make_test_certs() -> (tempfile::TempDir, CertCredentials, CertCredentials, CertCredentials) {
        let dir = tempfile::tempdir().unwrap();
        let (ca_cert, ca_key) =
            certs::init_ca(dir.path(), certs::DEFAULT_CA_CN, certs::DEFAULT_CA_ORG, false).unwrap();
        let (a_cert, a_key) = certs::gen_cert(
            "node-a", &ca_cert, &ca_key, dir.path(), &[], certs::DEFAULT_CA_CN, certs::DEFAULT_CA_ORG, false,
        ).unwrap();
        let (b_cert, b_key) = certs::gen_cert(
            "node-b", &ca_cert, &ca_key, dir.path(), &[], certs::DEFAULT_CA_CN, certs::DEFAULT_CA_ORG, false,
        ).unwrap();

        let rogue_dir = dir.path().join("rogue");
        let (r_ca, r_ca_key) = certs::init_ca(&rogue_dir, "rogue CA", "evil", false).unwrap();
        let (r_cert, r_key) = certs::gen_cert(
            "rogue", &r_ca, &r_ca_key, &rogue_dir, &[], "rogue CA", "evil", false,
        ).unwrap();

        let creds_a = CertCredentials::load(&ca_cert, &a_cert, &a_key).unwrap();
        let creds_b = CertCredentials::load(&ca_cert, &b_cert, &b_key).unwrap();
        // Rogue trusts real CA, but presents a rogue-CA-signed cert.
        let creds_rogue = CertCredentials::load(&ca_cert, &r_cert, &r_key).unwrap();
        (dir, creds_a, creds_b, creds_rogue)
    }

    #[tokio::test]
    async fn cert_mutual_handshake_succeeds_with_ca_signed_certs() {
        let (_dir, creds_a, creds_b, _rogue) = make_test_certs();
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (mut c_recv, mut c_send) = tokio::io::split(client_io);
        let (mut s_recv, mut s_send) = tokio::io::split(server_io);
        let binding = sample_binding(0x55);

        let server_task = tokio::spawn(async move {
            cert_server_handshake(&mut s_send, &mut s_recv, &creds_b, &binding, "node-b").await
        });
        let c_res = cert_client_handshake(
            &mut c_send, &mut c_recv, &creds_a, &binding, "node-a", Some("node-b"),
        )
        .await;
        let s_res = server_task.await.unwrap();
        assert_eq!(c_res.unwrap(), "node-b");
        assert_eq!(s_res.unwrap(), "node-a");
    }

    #[tokio::test]
    async fn cert_mutual_handshake_rejects_untrusted_ca() {
        let (_dir, _creds_a, creds_b, creds_rogue) = make_test_certs();
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (mut c_recv, mut c_send) = tokio::io::split(client_io);
        let (mut s_recv, mut s_send) = tokio::io::split(server_io);
        let binding = sample_binding(0x66);

        let server_task = tokio::spawn(async move {
            cert_server_handshake(&mut s_send, &mut s_recv, &creds_b, &binding, "node-b").await
        });
        let c_res = cert_client_handshake(
            &mut c_send, &mut c_recv, &creds_rogue, &binding, "rogue", None,
        )
        .await;
        let s_res = server_task.await.unwrap();
        assert!(s_res.is_err(), "server must reject untrusted client cert");
        assert!(c_res.is_err());
    }

    #[tokio::test]
    async fn cert_mutual_handshake_rejects_mitm_channel_binding_mismatch() {
        let (_dir, creds_a, creds_b, _rogue) = make_test_certs();
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (mut c_recv, mut c_send) = tokio::io::split(client_io);
        let (mut s_recv, mut s_send) = tokio::io::split(server_io);
        let binding_c = sample_binding(0x10);
        let binding_s = sample_binding(0x20);

        let server_task = tokio::spawn(async move {
            cert_server_handshake(&mut s_send, &mut s_recv, &creds_b, &binding_s, "node-b").await
        });
        let c_res = cert_client_handshake(
            &mut c_send, &mut c_recv, &creds_a, &binding_c, "node-a", None,
        )
        .await;
        let s_res = server_task.await.unwrap();
        assert!(s_res.is_err(), "MITM different EKM must fail");
        assert!(c_res.is_err());
    }

    #[tokio::test]
    async fn cert_mutual_handshake_enforces_expected_server_subject() {
        let (_dir, creds_a, creds_b, _rogue) = make_test_certs();
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (mut c_recv, mut c_send) = tokio::io::split(client_io);
        let (mut s_recv, mut s_send) = tokio::io::split(server_io);
        let binding = sample_binding(0x77);

        let server_task = tokio::spawn(async move {
            cert_server_handshake(&mut s_send, &mut s_recv, &creds_b, &binding, "node-b").await
        });
        let c_res = cert_client_handshake(
            &mut c_send, &mut c_recv, &creds_a, &binding, "node-a", Some("not-node-b"),
        )
        .await;
        let _ = server_task.await;
        assert!(c_res.is_err(), "wrong expected server_name SAN must fail");
    }

    #[test]
    fn sanitize_peer_name_strips_controls_and_brackets() {
        assert_eq!(sanitize_peer_name("worker-1"), "worker-1");
        assert_eq!(sanitize_peer_name("bad\x1b[31m\nname]"), "bad31mname");
        assert_eq!(sanitize_peer_name("   \n\t  "), "peer");
    }
}
