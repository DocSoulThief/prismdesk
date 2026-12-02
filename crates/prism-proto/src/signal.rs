use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

/// 4-byte framing prefix for non-QUIC PrismDesk control/punch/relay packets.
/// Because the first byte is 0x00 (top two bits = 00), it can never collide
/// with QUIC long headers (bit 7 = 1) or QUIC short headers (bit 6 = 1).
pub const PRISM_MAGIC: [u8; 4] = [0x00, b'P', b'R', b'M'];

/// Packet kind byte right after `PRISM_MAGIC`.
pub const KIND_SIGNAL: u8 = 0x01;
pub const KIND_RELAY_DATA: u8 = 0x02;
pub const KIND_PUNCH: u8 = 0x03;

/// Fixed overhead of a relay frame: 4 (magic) + 1 (kind) + 8 (session_id) = 13 bytes.
pub const RELAY_HEADER_LEN: usize = 13;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransportMode {
    DirectLan,
    P2pHolePunch,
    EncryptedRelay,
}

impl std::fmt::Display for TransportMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransportMode::DirectLan => write!(f, "Direct"),
            TransportMode::P2pHolePunch => write!(f, "P2P Direct"),
            TransportMode::EncryptedRelay => write!(f, "Relay (E2EE)"),
        }
    }
}

/// Signaling messages exchanged between peers and `prism-server` over UDP.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SignalMessage {
    /// Host registers or refreshes its online presence and local LAN candidates.
    RegisterHost {
        peer_id: u64,
        local_addrs: Vec<SocketAddr>,
    },
    /// Server acknowledges host registration and reports observed public address (STUN).
    RegisterAck {
        peer_id: u64,
        observed_addr: SocketAddr,
    },
    /// Client asks server to initiate a session with `target_peer_id`.
    ConnectRequest {
        target_peer_id: u64,
        client_local_addrs: Vec<SocketAddr>,
    },
    /// Server notifies Host that a Client wants to connect, providing punch candidates and relay session ID.
    IncomingPeer {
        session_id: u64,
        peer_public_addr: SocketAddr,
        peer_local_addrs: Vec<SocketAddr>,
    },
    /// Server replies to Client with Host's punch candidates and relay session ID.
    ConnectResponse {
        ok: bool,
        reason: Option<String>,
        session_id: u64,
        peer_public_addr: Option<SocketAddr>,
        peer_local_addrs: Vec<SocketAddr>,
    },
    /// Either peer activates the relay tunnel for `session_id` if direct P2P hole-punch timed out.
    ActivateRelay {
        session_id: u64,
        is_host: bool,
    },
    /// Server confirms relay binding is active.
    RelayActivated {
        session_id: u64,
    },
}

/// Check if raw UDP payload starts with `PRISM_MAGIC`.
#[inline]
pub fn is_prism_packet(buf: &[u8]) -> bool {
    buf.len() >= 5 && buf[0..4] == PRISM_MAGIC
}

pub fn encode_signal(msg: &SignalMessage) -> anyhow::Result<Vec<u8>> {
    let body = bincode::serialize(msg)?;
    let mut out = Vec::with_capacity(5 + body.len());
    out.extend_from_slice(&PRISM_MAGIC);
    out.push(KIND_SIGNAL);
    out.extend_from_slice(&body);
    Ok(out)
}

pub fn decode_signal(buf: &[u8]) -> anyhow::Result<SignalMessage> {
    if !is_prism_packet(buf) || buf[4] != KIND_SIGNAL {
        anyhow::bail!("Not a PrismDesk signal packet");
    }
    Ok(bincode::deserialize(&buf[5..])?)
}

/// Encode a UDP hole-punch probe packet carrying `session_id` and `is_ack` flag.
pub fn encode_punch(session_id: u64, is_ack: bool) -> [u8; 14] {
    let mut out = [0u8; 14];
    out[0..4].copy_from_slice(&PRISM_MAGIC);
    out[4] = KIND_PUNCH;
    out[5..13].copy_from_slice(&session_id.to_be_bytes());
    out[13] = u8::from(is_ack);
    out
}

pub fn decode_punch(buf: &[u8]) -> Option<(u64, bool)> {
    if buf.len() >= 14 && buf[0..4] == PRISM_MAGIC && buf[4] == KIND_PUNCH {
        let mut id_bytes = [0u8; 8];
        id_bytes.copy_from_slice(&buf[5..13]);
        Some((u64::from_be_bytes(id_bytes), buf[13] != 0))
    } else {
        None
    }
}

/// Wrap an encrypted QUIC datagram inside a relay envelope.
pub fn encode_relay_data(session_id: u64, quic_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(RELAY_HEADER_LEN + quic_payload.len());
    out.extend_from_slice(&PRISM_MAGIC);
    out.push(KIND_RELAY_DATA);
    out.extend_from_slice(&session_id.to_be_bytes());
    out.extend_from_slice(quic_payload);
    out
}

/// Unwrap a relay envelope returning `(session_id, quic_payload)`.
pub fn decode_relay_data(buf: &[u8]) -> Option<(u64, &[u8])> {
    if buf.len() > RELAY_HEADER_LEN && buf[0..4] == PRISM_MAGIC && buf[4] == KIND_RELAY_DATA {
        let mut id_bytes = [0u8; 8];
        id_bytes.copy_from_slice(&buf[5..13]);
        Some((u64::from_be_bytes(id_bytes), &buf[RELAY_HEADER_LEN..]))
    } else {
        None
    }
}
