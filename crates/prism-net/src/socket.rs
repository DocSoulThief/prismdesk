use parking_lot::RwLock;
use prism_proto::{
    decode_punch, decode_relay_data, decode_signal, encode_relay_data, is_prism_packet,
    SignalMessage, KIND_PUNCH, KIND_RELAY_DATA, KIND_SIGNAL,
};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::ReadBuf;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

#[derive(Default)]
struct RelayTable {
    /// Virtual peer address (198.18.x.x:port) -> (session_id, relay_server_addr)
    addr_to_session: HashMap<SocketAddr, (u64, SocketAddr)>,
    /// session_id -> (virtual_peer_addr, relay_server_addr)
    session_to_addr: HashMap<u64, (SocketAddr, SocketAddr)>,
}

impl RelayTable {
    /// Deterministic reserved virtual address for a relay session ID.
    /// Matches the socket IP family (IPv4 `240.80.x.x` or IPv6 `fd50:524d::...`)
    /// and avoids `198.18.0.0/15` (TUN/VPN fake-IP).
    fn virtual_addr_for(session_id: u64, is_ipv6: bool) -> SocketAddr {
        let hi = ((session_id >> 24) & 0xff) as u8;
        let lo = ((session_id >> 16) & 0xff) as u8;
        let port = ((session_id & 0xffff) as u16).max(1024);
        if is_ipv6 {
            SocketAddr::new(
                IpAddr::V6(Ipv6Addr::new(
                    0xfd50,
                    0x524d,
                    0,
                    0,
                    0,
                    0,
                    ((hi as u16) << 8) | lo as u16,
                    port,
                )),
                port,
            )
        } else {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(240, 80, hi, lo)), port)
        }
    }

    fn register(&mut self, session_id: u64, server_addr: SocketAddr, is_ipv6: bool) -> SocketAddr {
        if let Some(&(vaddr, _)) = self.session_to_addr.get(&session_id) {
            return vaddr;
        }
        let mut vaddr = Self::virtual_addr_for(session_id, is_ipv6);
        while self.addr_to_session.contains_key(&vaddr) {
            let next_port = vaddr.port().wrapping_add(1).max(1024);
            vaddr.set_port(next_port);
        }
        self.addr_to_session.insert(vaddr, (session_id, server_addr));
        self.session_to_addr.insert(session_id, (vaddr, server_addr));
        vaddr
    }
}

/// Custom QUIC UDP socket that multiplexes:
/// 1. Direct QUIC traffic (LAN & NAT hole-punched P2P)
/// 2. PrismDesk signaling & STUN messages (`PRISM_MAGIC + KIND_SIGNAL`)
/// 3. UDP hole-punch probes (`PRISM_MAGIC + KIND_PUNCH`)
/// 4. End-to-end encrypted QUIC packets tunneled over `prism-server` (`PRISM_MAGIC + KIND_RELAY_DATA`)
pub struct PrismUdpSocket {
    inner: Arc<UdpSocket>,
    is_ipv6: bool,
    relays: RwLock<RelayTable>,
    signal_tx: mpsc::UnboundedSender<(SocketAddr, SignalMessage)>,
    punch_tx: mpsc::UnboundedSender<(SocketAddr, u64, bool)>,
}

impl fmt::Debug for PrismUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrismUdpSocket")
            .field("local_addr", &self.inner.local_addr())
            .finish()
    }
}

pub struct PrismSocketChannels {
    pub signal_rx: mpsc::UnboundedReceiver<(SocketAddr, SignalMessage)>,
    pub punch_rx: mpsc::UnboundedReceiver<(SocketAddr, u64, bool)>,
}

impl PrismUdpSocket {
    pub async fn bind(bind_addr: SocketAddr) -> io::Result<(Arc<Self>, PrismSocketChannels)> {
        let is_ipv6 = bind_addr.is_ipv6();
        let inner = if is_ipv6 {
            let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
            let _ = sock.set_only_v6(false);
            sock.set_nonblocking(true)?;
            sock.bind(&bind_addr.into())?;
            let std_sock: std::net::UdpSocket = sock.into();
            Arc::new(UdpSocket::from_std(std_sock)?)
        } else {
            Arc::new(UdpSocket::bind(bind_addr).await?)
        };
        let (signal_tx, signal_rx) = mpsc::unbounded_channel();
        let (punch_tx, punch_rx) = mpsc::unbounded_channel();

        let sock = Arc::new(Self {
            inner,
            is_ipv6,
            relays: RwLock::new(RelayTable::default()),
            signal_tx,
            punch_tx,
        });
        Ok((sock, PrismSocketChannels { signal_rx, punch_rx }))
    }

    pub fn local_socket_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    /// Normalize a target address to match our dual-stack IPv6 socket when needed.
    pub fn normalize_addr(&self, addr: SocketAddr) -> SocketAddr {
        if self.is_ipv6 {
            match addr {
                SocketAddr::V4(v4) => {
                    SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port())
                }
                v6 => v6,
            }
        } else {
            addr
        }
    }

    /// Register a relay route and return the synthetic virtual peer address that QUIC should connect to.
    pub fn register_relay_route(&self, session_id: u64, server_addr: SocketAddr) -> SocketAddr {
        let norm_srv = self.normalize_addr(server_addr);
        self.relays
            .write()
            .register(session_id, norm_srv, self.is_ipv6)
    }

    /// Check whether a remote peer address is a synthetic relay address.
    pub fn is_relay_addr(&self, addr: SocketAddr) -> bool {
        self.relays.read().addr_to_session.contains_key(&addr)
    }

    /// Send a raw non-QUIC UDP packet (signal or hole-punch probe) directly through the shared socket.
    pub async fn send_raw(&self, data: &[u8], dst: SocketAddr) -> io::Result<usize> {
        self.inner.send_to(data, self.normalize_addr(dst)).await
    }

    /// Discover non-loopback local IPv4 & global IPv6 candidate addresses using our bound UDP port,
    /// avoiding synthetic TUN fake-IP subnets (`198.18.0.0/15`).
    pub fn local_candidates(&self) -> Vec<SocketAddr> {
        let port = match self.inner.local_addr() {
            Ok(a) => a.port(),
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        for target in ["10.255.255.1:80", "192.168.1.1:80", "172.16.0.1:80", "8.8.8.8:80"] {
            if let Ok(probe) = std::net::UdpSocket::bind("0.0.0.0:0") {
                if probe.connect(target).is_ok() {
                    if let Ok(SocketAddr::V4(v4)) = probe.local_addr() {
                        let ip = *v4.ip();
                        let oct = ip.octets();
                        let is_fake_tun = oct[0] == 198 && (oct[1] == 18 || oct[1] == 19);
                        if !ip.is_loopback() && !ip.is_unspecified() && !is_fake_tun {
                            let cand = SocketAddr::new(IpAddr::V4(ip), port);
                            if !out.contains(&cand) {
                                out.push(cand);
                            }
                        }
                    }
                }
            }
        }
        // Probe global public IPv6 (e.g. campus / fiber native IPv6, bypassing NAT!)
        if let Ok(probe6) = std::net::UdpSocket::bind("[::]:0") {
            if probe6.connect("[2400:3200::1]:53").is_ok()
                || probe6.connect("[2001:4860:4860::8888]:53").is_ok()
            {
                if let Ok(SocketAddr::V6(v6)) = probe6.local_addr() {
                    let ip = *v6.ip();
                    let seg0 = ip.segments()[0];
                    if (0x2000..=0x3fff).contains(&seg0) {
                        let cand = SocketAddr::new(IpAddr::V6(ip), port);
                        if !out.contains(&cand) {
                            out.push(cand);
                        }
                    }
                }
            }
        }
        out.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
        out
    }
}

#[derive(Debug)]
struct PrismUdpPoller {
    inner: Arc<UdpSocket>,
}

impl UdpPoller for PrismUdpPoller {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_send_ready(cx)
    }
}

impl AsyncUdpSocket for PrismUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(PrismUdpPoller {
            inner: Arc::clone(&self.inner),
        })
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        let relay_entry = self
            .relays
            .read()
            .addr_to_session
            .get(&transmit.destination)
            .copied();

        if let Some((session_id, server_addr)) = relay_entry {
            let wrapped = encode_relay_data(session_id, transmit.contents);
            self.inner.try_send_to(&wrapped, server_addr)?;
        } else {
            self.inner
                .try_send_to(transmit.contents, transmit.destination)?;
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        if bufs.is_empty() || meta.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let mut scratch = [0u8; 65536];
        loop {
            let mut rbuf = ReadBuf::new(&mut scratch);
            match self.inner.poll_recv_from(cx, &mut rbuf) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => {
                    // Ignore Windows WSAECONNRESET (10054) from ICMP Port Unreachable
                    if e.kind() == io::ErrorKind::ConnectionReset
                        || e.raw_os_error() == Some(10054)
                    {
                        continue;
                    }
                    return Poll::Ready(Err(e));
                }
                Poll::Ready(Ok(src)) => {
                    let data = rbuf.filled();
                    // Ultra-lightweight 12-byte UDP online/RTT probe (`PRMP` -> `PRMO`)
                    if data.len() == 12 && &data[..4] == b"PRMP" {
                        let mut pong = [0u8; 12];
                        pong[..4].copy_from_slice(b"PRMO");
                        pong[4..12].copy_from_slice(&data[4..12]);
                        let _ = self.inner.try_send_to(&pong, src);
                        continue;
                    }
                    if is_prism_packet(data) {
                        match data[4] {
                            KIND_SIGNAL => {
                                if let Ok(msg) = decode_signal(data) {
                                    let _ = self.signal_tx.send((src, msg));
                                }
                                continue;
                            }
                            KIND_PUNCH => {
                                if let Some((sid, is_ack)) = decode_punch(data) {
                                    let _ = self.punch_tx.send((src, sid, is_ack));
                                }
                                continue;
                            }
                            KIND_RELAY_DATA => {
                                if let Some((sid, quic_payload)) = decode_relay_data(data) {
                                    let vaddr = self.relays.write().register(sid, src, self.is_ipv6);
                                    let dst = &mut bufs[0];
                                    let copy_len = quic_payload.len().min(dst.len());
                                    dst[..copy_len].copy_from_slice(&quic_payload[..copy_len]);
                                    meta[0] = RecvMeta {
                                        addr: vaddr,
                                        len: copy_len,
                                        stride: copy_len,
                                        ecn: None,
                                        dst_ip: None,
                                    };
                                    return Poll::Ready(Ok(1));
                                }
                                continue;
                            }
                            _ => continue,
                        }
                    }

                    // Normal QUIC packet (LAN or direct P2P hole-punched peer)
                    let dst = &mut bufs[0];
                    let copy_len = data.len().min(dst.len());
                    dst[..copy_len].copy_from_slice(&data[..copy_len]);
                    meta[0] = RecvMeta {
                        addr: src,
                        len: copy_len,
                        stride: copy_len,
                        ecn: None,
                        dst_ip: None,
                    };
                    return Poll::Ready(Ok(1));
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        1
    }

    fn max_receive_segments(&self) -> usize {
        1
    }

    fn may_fragment(&self) -> bool {
        false
    }
}
