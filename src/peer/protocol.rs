//! Wire protocol for peer-to-peer communication between `tttt` instances over iroh QUIC streams.
//!
//! Uses 4-byte big-endian length-prefixed UTF-8 JSON frames.
//! Frame size is strictly bounded (`MAX_FRAME_LEN`) before allocation so an
//! unauthenticated or misbehaving peer cannot trigger excessive memory use.

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// ALPN identifier negotiated on iroh QUIC connections for `tttt` peer traffic.
pub const PEER_ALPN: &[u8] = b"tttt/peer/1";

/// Maximum allowed wire frame payload size (4 MiB).
pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;

/// Protocol version advertised in `Pong` responses.
pub const PEER_PROTOCOL_VERSION: &str = "1";

/// Handshake frame sent by the client during PSK authentication.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthClientMsg {
    pub name: String,
    /// Base64-encoded 32-byte random nonce.
    pub nonce: String,
    /// Base64-encoded HMAC-SHA256 proof bound to the iroh QUIC exporter,
    /// endpoint IDs, and nonce.
    pub mac: String,
}

/// Handshake frame sent by the server during PSK authentication.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthServerMsg {
    pub name: String,
    /// Base64-encoded HMAC-SHA256 proof bound to the iroh QUIC exporter,
    /// endpoint IDs, and client nonce.
    pub mac: String,
}

/// Handshake frame sent by the client during mutual X.509 certificate auth.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CertAuthClientMsg {
    pub name: String,
    /// Base64-encoded 32-byte random client nonce.
    pub nonce: String,
    /// Base64-encoded DER X.509 certificate chain (leaf first).
    pub cert_chain: Vec<String>,
    /// Signature algorithm identifier (`"ecdsa-p256-sha256"`, `"ecdsa-p384-sha384"`, `"ed25519"`).
    pub alg: String,
    /// Base64-encoded signature over the channel-bound client transcript.
    pub signature: String,
}

/// Handshake frame sent by the server during mutual X.509 certificate auth.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CertAuthServerMsg {
    pub name: String,
    /// Base64-encoded 32-byte random server nonce.
    pub nonce: String,
    /// Base64-encoded DER X.509 certificate chain (leaf first).
    pub cert_chain: Vec<String>,
    /// Signature algorithm identifier.
    pub alg: String,
    /// Base64-encoded signature over the channel-bound server transcript.
    pub signature: String,
}

/// Request sent from one authenticated `tttt` instance to another.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PeerRequest {
    /// Connectivity and authentication check.
    Ping,
    /// Deliver a message to be auto-injected into the peer's root session.
    SendMessage { from: String, message: String },
    /// List active sessions on the peer instance.
    ListSessions,
    /// Read the screen of a session on the peer (root session when `session_id` is None).
    GetScreen {
        #[serde(default)]
        session_id: Option<String>,
    },
}

/// Summary of a single PTY session on a remote peer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSessionInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub command: String,
    pub status: String,
    pub cols: u16,
    pub rows: u16,
    pub root: bool,
    pub idle_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
}

/// Response sent back by a remote `tttt` instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PeerResponse {
    Pong {
        name: String,
        version: String,
    },
    MessageDelivered {
        instance_name: String,
        delivered_to: String,
    },
    Sessions {
        instance_name: String,
        sessions: Vec<PeerSessionInfo>,
    },
    Screen {
        instance_name: String,
        session_id: String,
        status: String,
        screen: String,
        cursor: [u16; 2],
    },
    Error {
        message: String,
    },
}

/// Write a single length-prefixed JSON frame.
pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(msg).map_err(|e| format!("serialize frame: {e}"))?;
    if payload.len() > MAX_FRAME_LEN {
        return Err(format!(
            "outbound frame too large ({} bytes > max {})",
            payload.len(),
            MAX_FRAME_LEN
        ));
    }
    let len = (payload.len() as u32).to_be_bytes();
    writer
        .write_all(&len)
        .await
        .map_err(|e| format!("write frame length: {e}"))?;
    writer
        .write_all(&payload)
        .await
        .map_err(|e| format!("write frame payload: {e}"))?;
    writer
        .flush()
        .await
        .map_err(|e| format!("flush frame: {e}"))?;
    Ok(())
}

/// Read a single length-prefixed JSON frame.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<T, String>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| format!("read frame length: {e}"))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_LEN {
        return Err(format!("invalid frame length: {len}"));
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .map_err(|e| format!("read frame payload: {e}"))?;
    serde_json::from_slice(&buf).map_err(|e| format!("decode frame: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_roundtrip_works() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        let req = PeerRequest::SendMessage {
            from: "box-a".into(),
            message: "hello\nworld".into(),
        };
        write_frame(&mut a, &req).await.unwrap();
        let decoded: PeerRequest = read_frame(&mut b).await.unwrap();
        match decoded {
            PeerRequest::SendMessage { from, message } => {
                assert_eq!(from, "box-a");
                assert_eq!(message, "hello\nworld");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn oversize_frame_is_rejected() {
        let (mut a, mut b) = tokio::io::duplex(64);
        let huge_len = ((MAX_FRAME_LEN + 1) as u32).to_be_bytes();
        a.write_all(&huge_len).await.unwrap();
        let err = read_frame::<_, PeerRequest>(&mut b).await.unwrap_err();
        assert!(err.contains("invalid frame length"), "{err}");
    }
}
