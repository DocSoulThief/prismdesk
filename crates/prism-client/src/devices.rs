//! Persistent saved device cards (`devices.json`), multi-address UDP latency racing,
//! and one-click `PRISM1:` pairing tokens (UU-Remote style).

use prism_proto::VideoCodec;
use serde::{Deserialize, Serialize};
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedDevice {
    pub name: String,
    pub is_direct: bool,
    pub direct_addr: String,
    /// Optional secondary direct endpoint (e.g. Tailscale `100.x.y.z:19445` alongside LAN IP).
    /// PrismDesk races both addresses automatically and picks the fastest reachable path!
    #[serde(default)]
    pub backup_addr: String,
    pub server_addr: String,
    pub peer_id: String,
    pub password: String,
    pub codec: VideoCodec,
    pub bitrate_mbps: u32,
    pub target_fps: u16,
    pub force_relay: bool,
}

impl SavedDevice {
    /// Return all unique non-empty direct candidate addresses for racing/probing.
    pub fn candidate_addrs(&self) -> Vec<String> {
        let mut out = Vec::new();
        let p = self.direct_addr.trim();
        if !p.is_empty() {
            out.push(p.to_string());
        }
        let b = self.backup_addr.trim();
        if !b.is_empty() && b != p {
            out.push(b.to_string());
        }
        out
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DeviceStoreFile {
    devices: Vec<SavedDevice>,
}

pub fn config_path() -> PathBuf {
    #[cfg(windows)]
    if let Ok(app) = std::env::var("APPDATA") {
        return PathBuf::from(app).join("PrismDesk").join("devices.json");
    }
    if let Ok(home) = std::env::var("HOME") {
        #[cfg(target_os = "macos")]
        return PathBuf::from(home).join("Library/Application Support/PrismDesk/devices.json");
        #[cfg(not(target_os = "macos"))]
        return PathBuf::from(home).join(".config/prismdesk/devices.json");
    }
    PathBuf::from("prismdesk_devices.json")
}

pub fn load_devices() -> Vec<SavedDevice> {
    let path = config_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str::<DeviceStoreFile>(&text)
        .map(|f| f.devices)
        .unwrap_or_default()
}

pub fn save_devices(devices: &[SavedDevice]) {
    let path = config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let store = DeviceStoreFile {
        devices: devices.to_vec(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&store) {
        let _ = std::fs::write(&path, json);
    }
}

pub fn upsert_device(devices: &mut Vec<SavedDevice>, entry: SavedDevice) {
    if let Some(existing) = devices.iter_mut().find(|d| {
        (entry.is_direct
            && d.is_direct
            && (d.direct_addr == entry.direct_addr
                || (!entry.backup_addr.is_empty() && d.backup_addr == entry.backup_addr)
                || (!d.backup_addr.is_empty() && d.backup_addr == entry.direct_addr)))
            || (!entry.is_direct && !d.is_direct && d.peer_id == entry.peer_id)
    }) {
        // Preserve existing backup_addr if the new entry omitted it
        let mut merged = entry;
        if merged.backup_addr.is_empty() && !existing.backup_addr.is_empty() {
            merged.backup_addr = existing.backup_addr.clone();
        }
        *existing = merged;
    } else {
        devices.insert(0, entry);
        devices.truncate(12);
    }
    save_devices(devices);
}

/// Live probe result for a saved device card.
#[derive(Debug, Clone)]
pub struct DeviceProbeStatus {
    pub online: bool,
    pub best_addr: Option<String>,
    pub rtt_ms: Option<f32>,
    pub via_label: String,
}

impl Default for DeviceProbeStatus {
    fn default() -> Self {
        Self {
            online: false,
            best_addr: None,
            rtt_ms: None,
            via_label: String::new(),
        }
    }
}

/// Probe one or more `ip:port` endpoints via our 12-byte `PRMP`/`PRMO` UDP echo
/// and return the fastest reachable address + measured RTT in milliseconds.
pub fn probe_device_endpoints(addrs: &[String], timeout_ms: u64) -> DeviceProbeStatus {
    let mut parsed: Vec<(String, SocketAddr)> = Vec::new();
    for a in addrs {
        if let Ok(sa) = a.trim().parse::<SocketAddr>() {
            parsed.push((a.trim().to_string(), sa));
        }
    }
    if parsed.is_empty() {
        return DeviceProbeStatus::default();
    }

    let mut best: Option<(String, f32)> = None;
    for (orig, sa) in parsed {
        let bind_addr = if sa.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
        let Ok(sock) = UdpSocket::bind(bind_addr) else {
            continue;
        };
        let _ = sock.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let mut pkt = [0u8; 12];
        pkt[..4].copy_from_slice(b"PRMP");
        pkt[4..12].copy_from_slice(&nonce.to_be_bytes());

        let t0 = Instant::now();
        if sock.send_to(&pkt, sa).is_err() {
            continue;
        }
        let mut resp = [0u8; 32];
        if let Ok((n, _)) = sock.recv_from(&mut resp) {
            if n == 12 && &resp[..4] == b"PRMO" && resp[4..12] == pkt[4..12] {
                let rtt = t0.elapsed().as_secs_f32() * 1000.0;
                if best.as_ref().map(|(_, b)| rtt < *b).unwrap_or(true) {
                    best = Some((orig, rtt));
                }
            }
        }
    }

    if let Some((addr, rtt)) = best {
        let via = if addr.starts_with("100.") {
            "Tailscale".to_string()
        } else if addr.starts_with('[') {
            "IPv6".to_string()
        } else {
            "局域网".to_string()
        };
        DeviceProbeStatus {
            online: true,
            best_addr: Some(addr),
            rtt_ms: Some(rtt),
            via_label: via,
        }
    } else {
        DeviceProbeStatus::default()
    }
}

#[derive(Serialize, Deserialize)]
struct PairingPayload {
    n: String,
    a: String,
    #[serde(default)]
    b: String,
    p: String,
    #[serde(default)]
    id: String,
}

/// Encode host connection details into a single copy-pasteable `PRISM1:...` pairing code.
pub fn encode_pairing_code(
    name: &str,
    primary_addr: &str,
    backup_addr: &str,
    password: &str,
    peer_id: &str,
) -> String {
    let payload = PairingPayload {
        n: name.to_string(),
        a: primary_addr.to_string(),
        b: backup_addr.to_string(),
        p: password.to_string(),
        id: peer_id.to_string(),
    };
    let json = serde_json::to_vec(&payload).unwrap_or_default();
    format!("PRISM1:{}", base64url_encode(&json))
}

/// Decode a `PRISM1:...` pairing code into a ready-to-save `SavedDevice`.
pub fn decode_pairing_code(code: &str) -> Option<SavedDevice> {
    let trimmed = code.trim();
    let b64 = trimmed.strip_prefix("PRISM1:")?;
    let bytes = base64url_decode(b64)?;
    let p: PairingPayload = serde_json::from_slice(&bytes).ok()?;
    if p.a.trim().is_empty() && p.b.trim().is_empty() {
        return None;
    }
    let (primary, backup) = if !p.a.trim().is_empty() {
        (p.a.trim().to_string(), p.b.trim().to_string())
    } else {
        (p.b.trim().to_string(), String::new())
    };
    Some(SavedDevice {
        name: if p.n.trim().is_empty() {
            "我的 Windows 主机".into()
        } else {
            p.n.trim().to_string()
        },
        is_direct: true,
        direct_addr: primary,
        backup_addr: backup,
        server_addr: String::new(),
        peer_id: p.id,
        password: p.p,
        codec: if cfg!(target_os = "macos") {
            VideoCodec::HevcHardware
        } else {
            VideoCodec::Hevc444
        },
        bitrate_mbps: 15,
        target_fps: 60,
        force_relay: false,
    })
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((n >> 18) & 63) as usize] as char);
        out.push(B64_TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(n & 63) as usize] as char);
        }
    }
    out
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(input.len());
    for ch in input.bytes() {
        if ch == b'=' {
            continue;
        }
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        vals.push(v);
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    for chunk in vals.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let n = ((chunk[0] as u32) << 18)
            | ((chunk[1] as u32) << 12)
            | ((chunk.get(2).copied().unwrap_or(0) as u32) << 6)
            | (chunk.get(3).copied().unwrap_or(0) as u32);
        out.push(((n >> 16) & 0xff) as u8);
        if chunk.len() > 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk.len() > 3 {
            out.push((n & 0xff) as u8);
        }
    }
    Some(out)
}
