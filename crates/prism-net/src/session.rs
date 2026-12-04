use crate::socket::{PrismSocketChannels, PrismUdpSocket};
use crate::tls::{build_client_config, build_server_config};
use anyhow::{anyhow, Context};
use bytes::Bytes;
use prism_proto::{
    chunk_frame, encode_control_frame, encode_punch, encode_signal, AudioFrame, ColorSpace,
    ControlMessage, EncodedFrame, SignalMessage, TransportMode, VideoCodec,
};
use quinn::{Connection, Endpoint, EndpointConfig, RecvStream, SendStream};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Maximum reliable control frame size (16 MB, supports full-res Zstd clipboard screenshots).
const MAX_CONTROL_FRAME: usize = 16 * 1024 * 1024;
/// Maximum video uni-stream frame size (32 MB, plenty for 8K lossless keyframes).
const MAX_VIDEO_FRAME: usize = 32 * 1024 * 1024;
/// Maximum audio uni-stream frame size (512 KB).
const MAX_AUDIO_FRAME: usize = 512 * 1024;
/// Maximum file upload over uni-stream (256 MB).
const MAX_FILE_TRANSFER: usize = 256 * 1024 * 1024;

pub const UNI_TAG_VIDEO: u8 = 0x01;
pub const UNI_TAG_AUDIO: u8 = 0x02;
pub const UNI_TAG_FILE: u8 = 0x03;
/// Persistent ordered video stream carrying sequential length-prefixed frames (zero HoL reordering, zero per-frame stream overhead).
pub const UNI_TAG_VIDEO_STREAM: u8 = 0x04;

/// Multiplexed items carried on independent QUIC unidirectional streams.
#[derive(Debug)]
pub enum UniStreamItem {
    Video(EncodedFrame),
    Audio(AudioFrame),
    File { file_name: String, data: Vec<u8> },
    /// A long-lived strictly ordered video stream; read frames via `read_video_stream_frame`.
    VideoStream(RecvStream),
}

/// Write a length-prefixed `ControlMessage` to a reliable QUIC send stream.
pub async fn write_control(send: &mut SendStream, msg: &ControlMessage) -> anyhow::Result<()> {
    let bytes = encode_control_frame(msg)?;
    send.write_all(&bytes).await.context("write control frame")?;
    Ok(())
}

/// Read a length-prefixed `ControlMessage` from a reliable QUIC recv stream.
pub async fn read_control(recv: &mut RecvStream) -> anyhow::Result<ControlMessage> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .context("read control frame len")?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CONTROL_FRAME {
        anyhow::bail!("invalid control frame length: {len}");
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body)
        .await
        .context("read control frame body")?;
    Ok(bincode::deserialize(&body)?)
}

/// Send an encoded video frame over QUIC.
/// - For small non-keyframe packets in low-latency datagram mode (`prefer_datagrams == true`),
///   uses QUIC unreliable datagrams (`send_datagram`).
/// - For keyframes, Lossless RGB tiles, or larger WAN frames, uses an independent QUIC
///   unidirectional stream (`open_uni`) to guarantee zero corruption without cross-frame HoL blocking.
pub async fn send_video_frame(
    conn: &Connection,
    frame: &EncodedFrame,
    prefer_datagrams: bool,
) -> anyhow::Result<()> {
    let max_dgram = conn.max_datagram_size().unwrap_or(0);
    let can_use_dgram = prefer_datagrams
        && !frame.is_keyframe
        && frame.codec != VideoCodec::LosslessRgbTile
        && max_dgram >= 600
        && frame.data.len() <= max_dgram.saturating_sub(32) * 32;

    if can_use_dgram {
        let chunks = chunk_frame(frame, max_dgram);
        for pkt in chunks {
            conn.send_datagram(Bytes::from(pkt))
                .context("send video datagram")?;
        }
        return Ok(());
    }

    // Independent per-frame QUIC unidirectional stream:
    // Tag(1) + Header: frame_id(4) + ts_us(8) + codec(1) + color_space(1) + is_keyframe(1) + w(4) + h(4) + len(4) = 28 bytes
    let mut header = [0u8; 28];
    header[0] = UNI_TAG_VIDEO;
    header[1..5].copy_from_slice(&frame.frame_id.to_be_bytes());
    header[5..13].copy_from_slice(&frame.timestamp_us.to_be_bytes());
    header[13] = frame.codec as u8;
    header[14] = frame.color_space as u8;
    header[15] = u8::from(frame.is_keyframe);
    header[16..20].copy_from_slice(&frame.width.to_be_bytes());
    header[20..24].copy_from_slice(&frame.height.to_be_bytes());
    header[24..28].copy_from_slice(&(frame.data.len() as u32).to_be_bytes());

    let mut uni = conn.open_uni().await.context("open uni video stream")?;
    uni.write_all(&header).await?;
    uni.write_all(&frame.data).await?;
    uni.finish()?;
    Ok(())
}

/// Open a single persistent strictly-ordered QUIC unidirectional stream for continuous video frames.
pub async fn open_video_stream(conn: &Connection) -> anyhow::Result<SendStream> {
    let mut uni = conn.open_uni().await.context("open persistent video stream")?;
    uni.write_all(&[UNI_TAG_VIDEO_STREAM]).await?;
    Ok(uni)
}

/// Write one encoded video frame onto a persistent ordered video stream (zero per-frame stream allocation).
pub async fn write_video_stream_frame(
    uni: &mut SendStream,
    frame: &EncodedFrame,
) -> anyhow::Result<()> {
    let mut header = [0u8; 27];
    header[0..4].copy_from_slice(&frame.frame_id.to_be_bytes());
    header[4..12].copy_from_slice(&frame.timestamp_us.to_be_bytes());
    header[12] = frame.codec as u8;
    header[13] = frame.color_space as u8;
    header[14] = u8::from(frame.is_keyframe);
    header[15..19].copy_from_slice(&frame.width.to_be_bytes());
    header[19..23].copy_from_slice(&frame.height.to_be_bytes());
    header[23..27].copy_from_slice(&(frame.data.len() as u32).to_be_bytes());

    uni.write_all(&header).await?;
    uni.write_all(&frame.data).await?;
    Ok(())
}

/// Read the next encoded video frame from a persistent ordered video stream.
pub async fn read_video_stream_frame(uni: &mut RecvStream) -> anyhow::Result<EncodedFrame> {
    let mut header = [0u8; 27];
    uni.read_exact(&mut header).await?;

    let frame_id = u32::from_be_bytes(header[0..4].try_into()?);
    let timestamp_us = u64::from_be_bytes(header[4..12].try_into()?);
    let codec = VideoCodec::from_u8(header[12]).ok_or_else(|| anyhow!("unknown codec"))?;
    let color_space = match header[13] {
        1 => ColorSpace::Yuv444FullBt709,
        2 => ColorSpace::Bgra8,
        other => anyhow::bail!("unknown color space {other}"),
    };
    let is_keyframe = header[14] != 0;
    let width = u32::from_be_bytes(header[15..19].try_into()?);
    let height = u32::from_be_bytes(header[19..23].try_into()?);
    let payload_len = u32::from_be_bytes(header[23..27].try_into()?) as usize;

    if payload_len > MAX_VIDEO_FRAME {
        anyhow::bail!("video frame too large: {payload_len}");
    }

    let mut data = vec![0u8; payload_len];
    uni.read_exact(&mut data).await?;

    Ok(EncodedFrame {
        frame_id,
        timestamp_us,
        codec,
        color_space,
        width,
        height,
        is_keyframe,
        data,
    })
}

/// Send a lossless studio audio frame over an independent QUIC unidirectional stream.
pub async fn send_audio_frame(conn: &Connection, frame: &AudioFrame) -> anyhow::Result<()> {
    let mut header = [0u8; 19];
    header[0] = UNI_TAG_AUDIO;
    header[1..5].copy_from_slice(&frame.sample_rate.to_be_bytes());
    header[5..7].copy_from_slice(&frame.channels.to_be_bytes());
    header[7..15].copy_from_slice(&frame.timestamp_us.to_be_bytes());
    header[15..19].copy_from_slice(&(frame.compressed_pcm.len() as u32).to_be_bytes());

    let mut uni = conn.open_uni().await.context("open uni audio stream")?;
    uni.write_all(&header).await?;
    uni.write_all(&frame.compressed_pcm).await?;
    uni.finish()?;
    Ok(())
}

/// Send a file over a dedicated QUIC unidirectional stream (drag-and-drop file transfer).
pub async fn send_file_bytes(
    conn: &Connection,
    file_name: &str,
    data: &[u8],
) -> anyhow::Result<()> {
    if data.len() > MAX_FILE_TRANSFER {
        anyhow::bail!("文件过大（当前单文件上限 256 MB）");
    }
    let name_bytes = file_name.as_bytes();
    let name_len = name_bytes.len().min(u16::MAX as usize) as u16;

    let mut header = [0u8; 7];
    header[0] = UNI_TAG_FILE;
    header[1..3].copy_from_slice(&name_len.to_be_bytes());
    header[3..7].copy_from_slice(&(data.len() as u32).to_be_bytes());

    let mut uni = conn.open_uni().await.context("open uni file stream")?;
    uni.write_all(&header).await?;
    uni.write_all(&name_bytes[..name_len as usize]).await?;
    uni.write_all(data).await?;
    uni.finish()?;
    Ok(())
}

/// Receive any multiplexed item (Video / Audio / File) sent on a QUIC unidirectional stream.
pub async fn recv_uni_stream(mut uni: RecvStream) -> anyhow::Result<UniStreamItem> {
    let mut tag = [0u8; 1];
    uni.read_exact(&mut tag).await?;
    match tag[0] {
        UNI_TAG_VIDEO => {
            let mut header = [0u8; 27];
            uni.read_exact(&mut header).await?;

            let frame_id = u32::from_be_bytes(header[0..4].try_into()?);
            let timestamp_us = u64::from_be_bytes(header[4..12].try_into()?);
            let codec = VideoCodec::from_u8(header[12]).ok_or_else(|| anyhow!("unknown codec"))?;
            let color_space = match header[13] {
                1 => ColorSpace::Yuv444FullBt709,
                2 => ColorSpace::Bgra8,
                other => anyhow::bail!("unknown color space {other}"),
            };
            let is_keyframe = header[14] != 0;
            let width = u32::from_be_bytes(header[15..19].try_into()?);
            let height = u32::from_be_bytes(header[19..23].try_into()?);
            let payload_len = u32::from_be_bytes(header[23..27].try_into()?) as usize;

            if payload_len > MAX_VIDEO_FRAME {
                anyhow::bail!("video frame too large: {payload_len}");
            }

            let mut data = vec![0u8; payload_len];
            uni.read_exact(&mut data).await?;

            Ok(UniStreamItem::Video(EncodedFrame {
                frame_id,
                timestamp_us,
                codec,
                color_space,
                width,
                height,
                is_keyframe,
                data,
            }))
        }
        UNI_TAG_AUDIO => {
            let mut header = [0u8; 18];
            uni.read_exact(&mut header).await?;
            let sample_rate = u32::from_be_bytes(header[0..4].try_into()?);
            let channels = u16::from_be_bytes(header[4..6].try_into()?);
            let timestamp_us = u64::from_be_bytes(header[6..14].try_into()?);
            let payload_len = u32::from_be_bytes(header[14..18].try_into()?) as usize;
            if payload_len > MAX_AUDIO_FRAME {
                anyhow::bail!("audio frame too large: {payload_len}");
            }
            let mut compressed_pcm = vec![0u8; payload_len];
            uni.read_exact(&mut compressed_pcm).await?;
            Ok(UniStreamItem::Audio(AudioFrame {
                sample_rate,
                channels,
                timestamp_us,
                compressed_pcm,
            }))
        }
        UNI_TAG_FILE => {
            let mut header = [0u8; 6];
            uni.read_exact(&mut header).await?;
            let name_len = u16::from_be_bytes(header[0..2].try_into()?) as usize;
            let file_len = u32::from_be_bytes(header[2..6].try_into()?) as usize;
            if file_len > MAX_FILE_TRANSFER {
                anyhow::bail!("file too large: {file_len}");
            }
            let mut name_buf = vec![0u8; name_len];
            uni.read_exact(&mut name_buf).await?;
            let file_name = String::from_utf8_lossy(&name_buf).to_string();
            let mut data = vec![0u8; file_len];
            uni.read_exact(&mut data).await?;
            Ok(UniStreamItem::File { file_name, data })
        }
        UNI_TAG_VIDEO_STREAM => Ok(UniStreamItem::VideoStream(uni)),
        other => anyhow::bail!("unknown uni stream tag {other}"),
    }
}

/// Receive a single video frame sent on an independent QUIC unidirectional stream.
pub async fn recv_video_uni_frame(uni: RecvStream) -> anyhow::Result<EncodedFrame> {
    match recv_uni_stream(uni).await? {
        UniStreamItem::Video(f) => Ok(f),
        other => anyhow::bail!("expected video uni stream, got {other:?}"),
    }
}

/// Host-side network endpoint supporting direct LAN connections + public `prism-server`
/// registration, UDP NAT hole punching, and automatic E2EE relay fallback.
pub struct HostNetEndpoint {
    pub endpoint: Endpoint,
    pub socket: Arc<PrismUdpSocket>,
    pub local_addr: SocketAddr,
}

impl HostNetEndpoint {
    pub async fn bind(
        bind_addr: SocketAddr,
        peer_id: u64,
        signal_server: Option<SocketAddr>,
    ) -> anyhow::Result<Self> {
        let (socket, channels) = PrismUdpSocket::bind(bind_addr).await?;
        let local_addr = socket.local_socket_addr()?;
        let server_cfg = build_server_config()?;
        let runtime = quinn::default_runtime().ok_or_else(|| anyhow!("no async runtime"))?;
        let endpoint = Endpoint::new_with_abstract_socket(
            EndpointConfig::default(),
            Some(server_cfg),
            socket.clone(),
            runtime,
        )?;

        if let Some(server_addr) = signal_server {
            spawn_host_signaling(socket.clone(), channels, peer_id, server_addr);
        }

        Ok(Self {
            endpoint,
            socket,
            local_addr,
        })
    }

    pub fn transport_mode_for(&self, remote: SocketAddr) -> TransportMode {
        if self.socket.is_relay_addr(remote) {
            TransportMode::EncryptedRelay
        } else if is_private_ip(remote.ip()) {
            TransportMode::DirectLan
        } else {
            TransportMode::P2pHolePunch
        }
    }
}

fn spawn_host_signaling(
    socket: Arc<PrismUdpSocket>,
    mut channels: PrismSocketChannels,
    peer_id: u64,
    server_addr: SocketAddr,
) {
    tokio::spawn(async move {
        let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    let msg = SignalMessage::RegisterHost {
                        peer_id,
                        local_addrs: socket.local_candidates(),
                    };
                    if let Ok(pkt) = encode_signal(&msg) {
                        if let Err(e) = socket.send_raw(&pkt, server_addr).await {
                            warn!(error = %e, %server_addr, "Failed to send host registration");
                        }
                    }
                }
                Some((_src, sig)) = channels.signal_rx.recv() => {
                    match sig {
                        SignalMessage::RegisterAck { observed_addr, .. } => {
                            info!(
                                peer_id = %prism_proto::format_peer_id(peer_id),
                                public_addr = %observed_addr,
                                "Registered with public signaling server"
                            );
                        }
                        SignalMessage::IncomingPeer {
                            session_id,
                            peer_public_addr,
                            peer_local_addrs,
                        } => {
                            info!(
                                session_id,
                                %peer_public_addr,
                                local_candidates = ?peer_local_addrs,
                                "Incoming remote peer; initiating NAT hole punch + relay standby"
                            );
                            // Pre-register relay route so client can seamlessly fail over to E2EE relay
                            socket.register_relay_route(session_id, server_addr);

                            // Spawn burst hole-punching task toward client public & LAN candidates
                            let sock_punch = socket.clone();
                            tokio::spawn(async move {
                                let probe = encode_punch(session_id, false);
                                let mut targets = vec![peer_public_addr];
                                for a in peer_local_addrs {
                                    if !targets.contains(&a) {
                                        targets.push(a);
                                    }
                                }
                                for _ in 0..12 {
                                    for &t in &targets {
                                        let _ = sock_punch.send_raw(&probe, t).await;
                                    }
                                    tokio::time::sleep(Duration::from_millis(120)).await;
                                }
                            });
                        }
                        _ => {}
                    }
                }
                Some((src, session_id, is_ack)) = channels.punch_rx.recv() => {
                    debug!(%src, session_id, is_ack, "Host received UDP punch probe");
                    if !is_ack {
                        let ack = encode_punch(session_id, true);
                        let _ = socket.send_raw(&ack, src).await;
                    }
                }
            }
        }
    });
}

#[derive(Debug, Clone)]
pub enum ConnectTarget {
    /// Direct IP:port connection (LAN or port-forwarded host)
    Direct(SocketAddr),
    /// Public Peer ID via `prism-server` (automatic P2P hole punch -> E2EE relay fallback)
    ViaServer {
        server_addr: SocketAddr,
        peer_id: u64,
        /// Force encrypted relay path (useful for testing relay mode or restrictive firewalls)
        force_relay: bool,
    },
}

pub struct ClientConnection {
    pub endpoint: Endpoint,
    pub connection: Connection,
    pub transport_mode: TransportMode,
}

/// Connect from client to host using either Direct IP or Public Signaling + P2P Hole-Punch + E2EE Relay.
pub async fn connect_client(target: ConnectTarget) -> anyhow::Result<ClientConnection> {
    // Pick matching IP family (dual-stack `[::]:0` when connecting to IPv6, or `0.0.0.0:0` for IPv4)
    let needs_v6 = match &target {
        ConnectTarget::Direct(a) => a.is_ipv6(),
        ConnectTarget::ViaServer { server_addr, .. } => server_addr.is_ipv6(),
    };
    let bind_addr: SocketAddr = if needs_v6 { "[::]:0".parse()? } else { "0.0.0.0:0".parse()? };
    let (socket, mut channels) = PrismUdpSocket::bind(bind_addr).await?;
    let client_cfg = build_client_config()?;
    let runtime = quinn::default_runtime().ok_or_else(|| anyhow!("no async runtime"))?;
    let mut endpoint = Endpoint::new_with_abstract_socket(
        EndpointConfig::default(),
        None,
        socket.clone(),
        runtime,
    )?;
    endpoint.set_default_client_config(client_cfg);

    match target {
        ConnectTarget::Direct(addr) => {
            let norm = socket.normalize_addr(addr);
            info!(%addr, "Connecting directly via QUIC");
            let connection = tokio::time::timeout(
                Duration::from_secs(6),
                endpoint.connect(norm, "prismdesk")?,
            )
            .await
            .context("direct QUIC connect timeout")??;
            Ok(ClientConnection {
                endpoint,
                connection,
                transport_mode: TransportMode::DirectLan,
            })
        }
        ConnectTarget::ViaServer {
            server_addr,
            peer_id,
            force_relay,
        } => {
            info!(
                %server_addr,
                peer_id = %prism_proto::format_peer_id(peer_id),
                force_relay,
                "Requesting peer route from prism-server"
            );

            // Send ConnectRequest (retry up to 3 times over UDP)
            let req_pkt = encode_signal(&SignalMessage::ConnectRequest {
                target_peer_id: peer_id,
                client_local_addrs: socket.local_candidates(),
            })?;

            let resp = wait_connect_response(&socket, &mut channels.signal_rx, server_addr, &req_pkt)
                .await?;

            let (session_id, peer_public_addr, peer_local_addrs) = match resp {
                SignalMessage::ConnectResponse {
                    ok: true,
                    session_id,
                    peer_public_addr: Some(pub_addr),
                    peer_local_addrs,
                    ..
                } => (session_id, pub_addr, peer_local_addrs),
                SignalMessage::ConnectResponse { reason, .. } => {
                    anyhow::bail!(
                        "{}",
                        reason.unwrap_or_else(|| "目标设备无法连接".to_string())
                    );
                }
                _ => anyhow::bail!("unexpected signaling reply"),
            };

            // Step 1: Attempt direct P2P UDP hole punching unless force_relay is set
            if !force_relay {
                let mut candidates = Vec::new();
                for a in peer_local_addrs {
                    if !candidates.contains(&a) {
                        candidates.push(a);
                    }
                }
                if !candidates.contains(&peer_public_addr) {
                    candidates.push(peer_public_addr);
                }

                if let Some(punched_addr) =
                    attempt_udp_hole_punch(&socket, &mut channels.punch_rx, session_id, &candidates)
                        .await
                {
                    info!(%punched_addr, session_id, "UDP hole punch succeeded! Establishing P2P QUIC");
                    match tokio::time::timeout(
                        Duration::from_secs(4),
                        endpoint.connect(punched_addr, "prismdesk")?,
                    )
                    .await
                    {
                        Ok(Ok(connection)) => {
                            let mode = if is_private_ip(punched_addr.ip()) {
                                TransportMode::DirectLan
                            } else {
                                TransportMode::P2pHolePunch
                            };
                            return Ok(ClientConnection {
                                endpoint,
                                connection,
                                transport_mode: mode,
                            });
                        }
                        Ok(Err(e)) => {
                            warn!(error = %e, "P2P QUIC handshake failed, falling back to E2EE relay");
                        }
                        Err(_) => {
                            warn!("P2P QUIC handshake timed out, falling back to E2EE relay");
                        }
                    }
                } else {
                    info!(session_id, "P2P hole punch timed out (symmetric NAT), falling back to E2EE relay");
                }
            }

            // Step 2: Activate E2EE relay through prism-server
            let vaddr = socket.register_relay_route(session_id, server_addr);
            let activate = encode_signal(&SignalMessage::ActivateRelay {
                session_id,
                is_host: false,
            })?;
            for _ in 0..3 {
                let _ = socket.send_raw(&activate, server_addr).await;
                if tokio::time::timeout(Duration::from_millis(250), channels.signal_rx.recv())
                    .await
                    .is_ok()
                {
                    break;
                }
            }

            info!(session_id, %vaddr, "Connecting via E2EE QUIC Relay");
            let connection = tokio::time::timeout(
                Duration::from_secs(8),
                endpoint.connect(vaddr, "prismdesk")?,
            )
            .await
            .context("relayed QUIC connect timeout")??;

            Ok(ClientConnection {
                endpoint,
                connection,
                transport_mode: TransportMode::EncryptedRelay,
            })
        }
    }
}

async fn wait_connect_response(
    socket: &Arc<PrismUdpSocket>,
    signal_rx: &mut mpsc::UnboundedReceiver<(SocketAddr, SignalMessage)>,
    server_addr: SocketAddr,
    req_pkt: &[u8],
) -> anyhow::Result<SignalMessage> {
    for attempt in 0..4 {
        socket.send_raw(req_pkt, server_addr).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(900);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, signal_rx.recv()).await {
                Ok(Some((_, msg @ SignalMessage::ConnectResponse { .. }))) => return Ok(msg),
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        debug!(attempt, "Retrying ConnectRequest to prism-server");
    }
    anyhow::bail!("连接信令服务器 {server_addr} 超时")
}

async fn attempt_udp_hole_punch(
    socket: &Arc<PrismUdpSocket>,
    punch_rx: &mut mpsc::UnboundedReceiver<(SocketAddr, u64, bool)>,
    session_id: u64,
    candidates: &[SocketAddr],
) -> Option<SocketAddr> {
    let probe = encode_punch(session_id, false);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1600);
    let mut tick = tokio::time::interval(Duration::from_millis(100));

    while tokio::time::Instant::now() < deadline {
        tokio::select! {
            _ = tick.tick() => {
                for &addr in candidates {
                    let _ = socket.send_raw(&probe, addr).await;
                }
            }
            Some((src, sid, is_ack)) = punch_rx.recv() => {
                if sid == session_id {
                    if !is_ack {
                        let ack = encode_punch(session_id, true);
                        let _ = socket.send_raw(&ack, src).await;
                    }
                    return Some(src);
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                break;
            }
        }
    }
    None
}

fn is_private_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                v4.is_private() || v4.is_loopback() || v4.is_link_local()
            } else {
                v6.is_loopback()
            }
        }
    }
}
