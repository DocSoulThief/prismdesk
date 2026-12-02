//! Persistent saved device cards (`~/.prismdesk/devices.json`), UU-Remote style.

use prism_proto::VideoCodec;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedDevice {
    pub name: String,
    pub is_direct: bool,
    pub direct_addr: String,
    pub server_addr: String,
    pub peer_id: String,
    pub password: String,
    pub codec: VideoCodec,
    pub bitrate_mbps: u32,
    pub target_fps: u16,
    pub force_relay: bool,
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
        return PathBuf::from(home)
            .join("Library/Application Support/PrismDesk/devices.json");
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
        (entry.is_direct && d.is_direct && d.direct_addr == entry.direct_addr)
            || (!entry.is_direct && !d.is_direct && d.peer_id == entry.peer_id)
    }) {
        *existing = entry;
    } else {
        devices.insert(0, entry);
        devices.truncate(12);
    }
    save_devices(devices);
}
