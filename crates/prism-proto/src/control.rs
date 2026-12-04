use crate::signal::TransportMode;
use crate::video::{ColorSpace, VideoCodec};
use serde::{Deserialize, Serialize};

/// Stream quality & codec configuration negotiated between client and host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamConfig {
    pub codec: VideoCodec,
    /// Target bitrate in kbps (used by HEVC/H.264 4:4:4; ignored by LosslessRgbTile).
    pub bitrate_kbps: u32,
    /// Target capture/encode FPS (e.g., 30, 60, 120, 144).
    pub target_fps: u16,
    /// Constant quality parameter for NVENC/x264/x265 (lower = higher quality; 0 = lossless, 12-18 = visually lossless).
    pub cq: u8,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            codec: VideoCodec::Hevc444,
            bitrate_kbps: 25_000,
            target_fps: 60,
            cq: 14,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthRequest {
    pub peer_id: u64,
    pub password_hash: [u8; 32],
    pub client_name: String,
    pub preferred_config: StreamConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthResponse {
    pub ok: bool,
    pub reason: Option<String>,
    pub host_name: String,
    pub screen_width: u32,
    pub screen_height: u32,
    pub active_codec: VideoCodec,
    pub color_space: ColorSpace,
    pub available_codecs: Vec<VideoCodec>,
    pub monitors: Vec<MonitorInfo>,
    pub audio_available: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Standard OS cursor shapes synchronized from host to client for 0ms local hardware cursor rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CursorShapeKind {
    #[default]
    Default,
    Pointer,
    Text,
    Crosshair,
    Move,
    ResizeNs,
    ResizeEw,
    ResizeNesw,
    ResizeNwse,
    Wait,
    Progress,
    NotAllowed,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Hardware Set-1 scan code (cross-platform physical key mapping).
    Key {
        scancode: u16,
        extended: bool,
        pressed: bool,
    },
    /// Absolute normalized pointer coordinates in `[0.0, 1.0]`.
    MouseMoveAbs { x: f32, y: f32 },
    /// Relative pointer motion delta (pixels/mickeys) for 3D apps / games.
    MouseMoveRel { dx: i32, dy: i32 },
    MouseButton { button: MouseButton, pressed: bool },
    /// Scroll wheel delta in standard wheel ticks (1.0 = one notch = 120 WHEEL_DELTA).
    MouseWheel { dx: f32, dy: f32 },
    /// Release all currently pressed keys/buttons (e.g., when client loses focus).
    ReleaseAll,
}

/// Reliable control messages sent over a QUIC bidirectional stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlMessage {
    AuthRequest(AuthRequest),
    AuthResponse(AuthResponse),
    Input(InputEvent),
    SetStreamConfig(StreamConfig),
    RequestKeyFrame,
    Ping { client_ts_us: u64 },
    Pong { client_ts_us: u64, host_ts_us: u64 },
    ScreenChanged {
        width: u32,
        height: u32,
        active_codec: VideoCodec,
        color_space: ColorSpace,
    },
    HostStats {
        capture_us: u32,
        encode_us: u32,
        bitrate_kbps: u32,
        fps: f32,
        transport: TransportMode,
    },
    /// Bidirectional clipboard UTF-8 text synchronization.
    ClipboardText {
        text: String,
    },
    /// Bidirectional clipboard RGBA screenshot synchronization (Zstd-compressed).
    ClipboardImage {
        width: u32,
        height: u32,
        zstd_rgba: Vec<u8>,
    },
    /// Switch active captured monitor index on the host.
    SwitchMonitor {
        monitor_index: u32,
    },
    /// Request host display resolution/refresh-rate change (0x0 restores original display mode).
    SetDisplayMode {
        width: u32,
        height: u32,
        refresh_hz: u32,
    },
    /// Enable or disable host physical monitor privacy curtain / standby.
    SetPrivacyScreen {
        enabled: bool,
    },
    /// Enable or mute desktop audio streaming from host.
    SetAudioEnabled {
        enabled: bool,
    },
    /// Notification emitted by host when an uploaded file has been saved.
    FileReceived {
        file_name: String,
        saved_path: String,
        size_bytes: u64,
    },
    /// Host cursor shape change for 0ms local hardware cursor rendering on the client.
    CursorShape {
        shape: CursorShapeKind,
    },
    /// Request directory listing from host (empty path = host Desktop/Home).
    ListDir {
        path: String,
    },
    /// Directory listing returned by host for the bidirectional file manager.
    DirListing {
        path: String,
        parent_path: Option<String>,
        entries: Vec<RemoteFileEntry>,
        error: Option<String>,
    },
    /// Request host to stream a file back to the client over a QUIC uni stream.
    DownloadFile {
        path: String,
    },
}

/// A single file or directory entry returned by `ControlMessage::DirListing`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteFileEntry {
    pub name: String,
    pub full_path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
}

/// Encode a length-prefixed ControlMessage (4-byte big-endian length + bincode payload).
pub fn encode_control_frame(msg: &ControlMessage) -> anyhow::Result<Vec<u8>> {
    let body = bincode::serialize(msg)?;
    let len = body.len() as u32;
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}
