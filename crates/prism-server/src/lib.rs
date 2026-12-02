use anyhow::Context;
use prism_proto::{
    decode_relay_data, decode_signal, encode_signal, is_prism_packet, SignalMessage,
    KIND_RELAY_DATA, KIND_SIGNAL,
};
use rand::Rng;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

const HOST_TTL: Duration = Duration::from_secs(90);
const SESSION_TTL: Duration = Duration::from_secs(120);

struct HostEntry {
    public_addr: SocketAddr,
    local_addrs: Vec<SocketAddr>,
    last_seen: Instant,
}

struct RelaySession {
    host_addr: SocketAddr,
    client_addr: SocketAddr,
    last_activity: Instant,
    relayed_packets: u64,
}

pub struct ServerHandle {
    pub local_addr: SocketAddr,
    pub task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

/// Spawn the signaling + STUN + E2EE relay UDP server on `bind_addr`.
pub async fn spawn_server(bind_addr: SocketAddr) -> anyhow::Result<ServerHandle> {
    let socket = Arc::new(
        UdpSocket::bind(bind_addr)
            .await
            .with_context(|| format!("bind prism-server on {bind_addr}"))?,
    );
    let local_addr = socket.local_addr()?;
    info!(%local_addr, "prism-server listening (Signaling + STUN + E2EE Relay)");

    let task = tokio::spawn(async move { run_loop(socket).await });
    Ok(ServerHandle { local_addr, task })
}

async fn run_loop(socket: Arc<UdpSocket>) -> anyhow::Result<()> {
    let mut hosts: HashMap<u64, HostEntry> = HashMap::new();
    let mut sessions: HashMap<u64, RelaySession> = HashMap::new();
    let mut buf = vec![0u8; 65536];
    let mut cleanup_interval = tokio::time::interval(Duration::from_secs(15));

    loop {
        tokio::select! {
            _ = cleanup_interval.tick() => {
                let now = Instant::now();
                hosts.retain(|id, h| {
                    let keep = now.duration_since(h.last_seen) < HOST_TTL;
                    if !keep {
                        info!(peer_id = id, "Host registration expired");
                    }
                    keep
                });
                sessions.retain(|sid, s| {
                    let keep = now.duration_since(s.last_activity) < SESSION_TTL;
                    if !keep {
                        debug!(session_id = sid, packets = s.relayed_packets, "Relay session expired");
                    }
                    keep
                });
            }
            recv = socket.recv_from(&mut buf) => {
                let (len, src) = match recv {
                    Ok(v) => v,
                    Err(e) => {
                        // On Windows, UDP WSAECONNRESET (10054) can occur when a peer closes; never crash server!
                        debug!(error = %e, "UDP recv_from transient error");
                        continue;
                    }
                };
                let pkt = &buf[..len];
                if !is_prism_packet(pkt) {
                    continue;
                }
                match pkt[4] {
                    KIND_SIGNAL => {
                        match decode_signal(pkt) {
                            Ok(msg) => {
                                handle_signal(&socket, src, msg, &mut hosts, &mut sessions).await;
                            }
                            Err(e) => {
                                warn!(%src, error = %e, "Malformed signal packet");
                            }
                        }
                    }
                    KIND_RELAY_DATA => {
                        if let Some((session_id, _)) = decode_relay_data(pkt) {
                            if let Some(sess) = sessions.get_mut(&session_id) {
                                sess.last_activity = Instant::now();
                                sess.relayed_packets += 1;
                                let dst = if src == sess.host_addr {
                                    sess.client_addr
                                } else if src == sess.client_addr {
                                    sess.host_addr
                                } else {
                                    continue;
                                };
                                let _ = socket.send_to(pkt, dst).await;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn handle_signal(
    socket: &UdpSocket,
    src: SocketAddr,
    msg: SignalMessage,
    hosts: &mut HashMap<u64, HostEntry>,
    sessions: &mut HashMap<u64, RelaySession>,
) {
    match msg {
        SignalMessage::RegisterHost {
            peer_id,
            local_addrs,
        } => {
            let is_new = !hosts.contains_key(&peer_id);
            hosts.insert(
                peer_id,
                HostEntry {
                    public_addr: src,
                    local_addrs,
                    last_seen: Instant::now(),
                },
            );
            if is_new {
                info!(
                    peer_id = %prism_proto::format_peer_id(peer_id),
                    %src,
                    "Host registered"
                );
            }
            if let Ok(reply) = encode_signal(&SignalMessage::RegisterAck {
                peer_id,
                observed_addr: src,
            }) {
                let _ = socket.send_to(&reply, src).await;
            }
        }
        SignalMessage::ConnectRequest {
            target_peer_id,
            client_local_addrs,
        } => {
            let host_opt = hosts.get(&target_peer_id).and_then(|h| {
                if h.last_seen.elapsed() < HOST_TTL {
                    Some((h.public_addr, h.local_addrs.clone()))
                } else {
                    None
                }
            });

            match host_opt {
                Some((host_public_addr, host_local_addrs)) => {
                    let mut session_id: u64 = rand::thread_rng().gen();
                    if session_id == 0 {
                        session_id = 1;
                    }
                    sessions.insert(
                        session_id,
                        RelaySession {
                            host_addr: host_public_addr,
                            client_addr: src,
                            last_activity: Instant::now(),
                            relayed_packets: 0,
                        },
                    );
                    info!(
                        session_id,
                        target = %prism_proto::format_peer_id(target_peer_id),
                        client = %src,
                        host = %host_public_addr,
                        "Coordinating P2P hole-punch & relay session"
                    );

                    // Notify Host of incoming peer
                    if let Ok(notify) = encode_signal(&SignalMessage::IncomingPeer {
                        session_id,
                        peer_public_addr: src,
                        peer_local_addrs: client_local_addrs,
                    }) {
                        let _ = socket.send_to(&notify, host_public_addr).await;
                    }

                    // Reply to Client with Host candidates
                    if let Ok(resp) = encode_signal(&SignalMessage::ConnectResponse {
                        ok: true,
                        reason: None,
                        session_id,
                        peer_public_addr: Some(host_public_addr),
                        peer_local_addrs: host_local_addrs,
                    }) {
                        let _ = socket.send_to(&resp, src).await;
                    }
                }
                None => {
                    if let Ok(resp) = encode_signal(&SignalMessage::ConnectResponse {
                        ok: false,
                        reason: Some(format!(
                            "设备 {} 未在线或不存在",
                            prism_proto::format_peer_id(target_peer_id)
                        )),
                        session_id: 0,
                        peer_public_addr: None,
                        peer_local_addrs: Vec::new(),
                    }) {
                        let _ = socket.send_to(&resp, src).await;
                    }
                }
            }
        }
        SignalMessage::ActivateRelay {
            session_id,
            is_host,
        } => {
            if let Some(sess) = sessions.get_mut(&session_id) {
                if is_host {
                    sess.host_addr = src;
                } else {
                    sess.client_addr = src;
                }
                sess.last_activity = Instant::now();
                info!(session_id, is_host, %src, "Activated E2EE relay path");
                if let Ok(ack) = encode_signal(&SignalMessage::RelayActivated { session_id }) {
                    let _ = socket.send_to(&ack, src).await;
                }
            }
        }
        _ => {}
    }
}
