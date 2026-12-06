#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod decoder;
mod devices;
mod host_mgr;
mod icons;
mod keymap;
mod network;
mod renderer;
mod theme;
mod tray;
mod ui;
#[cfg(target_os = "macos")]
mod videotoolbox;

use anyhow::Result;
use clap::Parser;
use devices::{
    load_devices, load_thumbnail, probe_device_endpoints, save_devices, save_thumbnail_from_frame,
    upsert_device, DeviceProbeStatus, SavedDevice,
};
use host_mgr::{HostServiceManager, HostUiConfig};
use keymap::keycode_to_scancode;
use network::{start_session, ConnectParams, ConnectionState, SharedSessionState};
use parking_lot::Mutex;
use prism_net::ConnectTarget;
use prism_proto::{
    parse_peer_id, ControlMessage, CursorShapeKind, InputEvent, MouseButton, StreamConfig,
    VideoCodec,
};
use renderer::{VideoRenderer, VideoViewport, ViewScaleMode};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{
    DeviceEvent, DeviceId, ElementState, KeyEvent, MouseButton as WinitMouseButton,
    MouseScrollDelta, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorGrabMode, CursorIcon, Fullscreen, Window, WindowId};

#[derive(Parser, Debug, Clone)]
#[command(
    name = "PrismDesk",
    about = "PrismDesk cross-platform 4:4:4 true-color remote desktop (UU-Remote Pro edition)"
)]
struct CliArgs {
    /// Direct host address (IPv4 or IPv6, e.g. 192.168.1.100:19445 or [2001:db8::1]:19445)
    #[arg(long)]
    direct: Option<String>,

    /// Public prism-server signaling/relay address (e.g. 1.2.3.4:19444)
    #[arg(long, default_value = "127.0.0.1:19444")]
    server: String,

    /// 9-digit target Peer ID
    #[arg(long, default_value = "")]
    id: String,

    /// Connection password
    #[arg(short, long, default_value = "")]
    password: String,

    /// Initial codec: hevc_hw | hevc444 | h264444 | lossless
    #[arg(long)]
    codec: Option<String>,

    /// Force E2EE relay path via prism-server
    #[arg(long, default_value_t = false)]
    force_relay: bool,

    /// Automatically connect on startup
    #[arg(long, default_value_t = false)]
    auto_connect: bool,

    /// Start silently minimized to the Windows system tray (great for Startup autolaunch)
    #[arg(long, default_value_t = false)]
    minimized: bool,
}

#[derive(Debug, Clone, Copy)]
enum UserEvent {
    WakeRepaint,
    TrayShow,
    TrayExit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectMode {
    PublicPeerId,
    DirectIp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavTab {
    Devices,
    Host,
    Settings,
}

struct UiForm {
    mode: ConnectMode,
    device_nickname: String,
    server_addr: String,
    peer_id: String,
    direct_addr: String,
    backup_addr: String,
    password: String,
    force_relay: bool,
    codec: VideoCodec,
    bitrate_mbps: u32,
    target_fps: u16,
    cq: u8,
    show_hud: bool,
    relative_mouse: bool,
    fullscreen: bool,
    pixel_1to1: bool,
    swap_cmd_ctrl: bool,
    privacy_screen: bool,
    auto_reconnect: bool,
    auto_fit_resolution: bool,
    selected_monitor: u32,
    error_banner: Option<String>,
}

impl UiForm {
    fn from_args(args: &CliArgs) -> Self {
        let default_codec = if cfg!(target_os = "macos") {
            // Native Apple VideoToolbox hardware decode on ALL Macs (zero FFmpeg required!)
            VideoCodec::HevcHardware
        } else {
            VideoCodec::Hevc444
        };
        let codec = match args.codec.as_deref().map(str::to_lowercase).as_deref() {
            Some("hevc444") => VideoCodec::Hevc444,
            Some("hevc_hw" | "hevchw" | "hw") => VideoCodec::HevcHardware,
            Some("h264" | "h264444" | "h264_444") => VideoCodec::H264_444,
            Some("lossless" | "rgb" | "tile") => VideoCodec::LosslessRgbTile,
            _ => default_codec,
        };
        let (mode, direct_addr) = if let Some(ref d) = args.direct {
            (ConnectMode::DirectIp, d.clone())
        } else {
            (ConnectMode::DirectIp, "127.0.0.1:19445".to_string())
        };
        Self {
            mode,
            device_nickname: "我的 Windows 主机".to_string(),
            server_addr: args.server.clone(),
            peer_id: args.id.clone(),
            direct_addr,
            backup_addr: String::new(),
            password: args.password.clone(),
            force_relay: args.force_relay,
            codec,
            bitrate_mbps: 15,
            target_fps: 60,
            cq: 20,
            show_hud: true,
            relative_mouse: false,
            fullscreen: false,
            pixel_1to1: false,
            swap_cmd_ctrl: cfg!(target_os = "macos"),
            privacy_screen: false,
            auto_reconnect: true,
            auto_fit_resolution: false,
            selected_monitor: 0,
            error_banner: None,
        }
    }

    fn apply_saved(&mut self, d: &SavedDevice) {
        self.device_nickname = d.name.clone();
        self.mode = if d.is_direct {
            ConnectMode::DirectIp
        } else {
            ConnectMode::PublicPeerId
        };
        self.direct_addr = d.direct_addr.clone();
        self.backup_addr = d.backup_addr.clone();
        self.server_addr = d.server_addr.clone();
        self.peer_id = d.peer_id.clone();
        self.password = d.password.clone();
        self.codec = d.codec;
        self.bitrate_mbps = d.bitrate_mbps;
        self.target_fps = d.target_fps;
        self.force_relay = d.force_relay;
    }

    fn to_saved(&self) -> SavedDevice {
        let name = if self.device_nickname.trim().is_empty() {
            if self.mode == ConnectMode::DirectIp {
                self.direct_addr.clone()
            } else {
                format!("设备 {}", self.peer_id)
            }
        } else {
            self.device_nickname.trim().to_string()
        };
        SavedDevice {
            name,
            is_direct: self.mode == ConnectMode::DirectIp,
            direct_addr: self.direct_addr.trim().to_string(),
            backup_addr: self.backup_addr.trim().to_string(),
            server_addr: self.server_addr.trim().to_string(),
            peer_id: self.peer_id.trim().to_string(),
            password: self.password.clone(),
            codec: self.codec,
            bitrate_mbps: self.bitrate_mbps,
            target_fps: self.target_fps,
            force_relay: self.force_relay,
        }
    }

    fn stream_config(&self) -> StreamConfig {
        StreamConfig {
            codec: self.codec,
            bitrate_kbps: self.bitrate_mbps * 1000,
            target_fps: self.target_fps,
            cq: self.cq,
        }
    }
}

struct GpuState {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_config: wgpu::SurfaceConfiguration,
    video_renderer: VideoRenderer,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    last_viewport: VideoViewport,
}

struct PrismApp {
    args: CliArgs,
    form: UiForm,
    active_tab: NavTab,
    show_add_device: bool,
    show_pairing_import: bool,
    show_host_logs: bool,
    show_file_mgr: bool,
    pairing_import_input: String,
    saved_devices: Vec<SavedDevice>,
    probe_devices_shared: Arc<Mutex<Vec<SavedDevice>>>,
    probe_results: Arc<Mutex<HashMap<String, DeviceProbeStatus>>>,
    host_cfg: HostUiConfig,
    host_mgr: HostServiceManager,
    shared: Arc<SharedSessionState>,
    proxy: EventLoopProxy<UserEvent>,
    gpu: Option<GpuState>,
    auto_connected: bool,
    was_connected: bool,
    user_disconnected: bool,
    reconnect_attempts: u8,
    last_reconnect_try: Option<Instant>,
    auto_fit_applied: bool,
    scroll_accum_x: f32,
    scroll_accum_y: f32,
    device_thumbs: HashMap<String, egui::TextureHandle>,
    pending_thumb_updates: Arc<Mutex<Vec<(String, usize, usize, Vec<u8>)>>>,
    active_thumb_key: Option<String>,
    last_thumb_capture: Option<Instant>,
    thumbs_loaded: bool,
    repaint_queued: Arc<AtomicBool>,
    redraw_pending: bool,
    hovered_file: Option<std::path::PathBuf>,
    hud_last_hover: Instant,
}

impl PrismApp {
    fn sync_probe_targets(&self) {
        *self.probe_devices_shared.lock() = self.saved_devices.clone();
    }

    fn request_redraw_coalesced(&mut self) {
        if self.redraw_pending {
            return;
        }
        if let Some(ref gpu) = self.gpu {
            self.redraw_pending = true;
            gpu.window.request_redraw();
        }
    }

    fn trigger_connect(&mut self) {
        self.form.error_banner = None;
        self.user_disconnected = false;
        let (target, peer_id) = match self.form.mode {
            ConnectMode::DirectIp => {
                // Multi-address smart route selection: if probe already knows a faster online route, use it!
                let key = self.form.direct_addr.trim().to_string();
                let probed_best = self
                    .probe_results
                    .lock()
                    .get(&key)
                    .and_then(|s| s.best_addr.clone());
                let chosen_str = probed_best.unwrap_or_else(|| {
                    if !self.form.direct_addr.trim().is_empty() {
                        self.form.direct_addr.trim().to_string()
                    } else {
                        self.form.backup_addr.trim().to_string()
                    }
                });
                let addr: SocketAddr = match chosen_str.parse() {
                    Ok(a) => a,
                    Err(_) => {
                        self.form.error_banner = Some(
                            "请输入有效的直连地址（支持 IPv4 如 100.64.0.1:19445 或 IPv6 如 [2001:db8::1]:19445）"
                                .into(),
                        );
                        return;
                    }
                };
                if addr.ip().is_loopback() && !self.args.auto_connect {
                    self.form.error_banner = Some(
                        "不能直接连接本机回环地址（会导致无限套娃自控），请输入远端主机的局域网或 Tailscale IP"
                            .into(),
                    );
                    return;
                }
                (ConnectTarget::Direct(addr), 0)
            }
            ConnectMode::PublicPeerId => {
                let server_addr: SocketAddr = match self.form.server_addr.trim().parse() {
                    Ok(a) => a,
                    Err(_) => {
                        self.form.error_banner =
                            Some("请输入有效的信令服务器地址，例如 1.2.3.4:19444".into());
                        return;
                    }
                };
                let Some(id) = parse_peer_id(&self.form.peer_id) else {
                    self.form.error_banner = Some("请输入有效的 9 位设备 ID".into());
                    return;
                };
                (
                    ConnectTarget::ViaServer {
                        server_addr,
                        peer_id: id,
                        force_relay: self.form.force_relay,
                    },
                    id,
                )
            }
        };

        // Persist as a UU-style quick-connect device card (skip CLI --auto-connect & loopback targets)
        let is_loopback_target = matches!(target, ConnectTarget::Direct(a) if a.ip().is_loopback());
        if !self.args.auto_connect && !is_loopback_target {
            let saved = self.form.to_saved();
            self.active_thumb_key = Some(saved.thumb_key());
            self.last_thumb_capture = None;
            upsert_device(&mut self.saved_devices, saved);
            self.sync_probe_targets();
        }

        let params = ConnectParams {
            target,
            peer_id,
            password: self.form.password.clone(),
            preferred_config: self.form.stream_config(),
        };
        let proxy = self.proxy.clone();
        let repaint_queued = self.repaint_queued.clone();
        let wake = Arc::new(move || {
            if !repaint_queued.swap(true, Ordering::AcqRel) {
                let _ = proxy.send_event(UserEvent::WakeRepaint);
            }
        });
        start_session(self.shared.clone(), params, wake);
    }

    fn is_connected(&self) -> bool {
        matches!(*self.shared.conn_state.lock(), ConnectionState::Connected { .. })
    }

    fn toggle_relative_mouse(&mut self, enable: bool) {
        self.form.relative_mouse = enable;
        if let Some(ref gpu) = self.gpu {
            if enable {
                let _ = gpu
                    .window
                    .set_cursor_grab(CursorGrabMode::Locked)
                    .or_else(|_| gpu.window.set_cursor_grab(CursorGrabMode::Confined));
                gpu.window.set_cursor_visible(false);
            } else {
                let _ = gpu.window.set_cursor_grab(CursorGrabMode::None);
                gpu.window.set_cursor_visible(true);
            }
        }
    }

    fn toggle_fullscreen(&mut self) {
        self.form.fullscreen = !self.form.fullscreen;
        if self.form.fullscreen {
            // Auto-collapse HUD into minimal top pill when entering fullscreen (UU Remote style!)
            self.form.show_hud = false;
        }
        if let Some(ref gpu) = self.gpu {
            if self.form.fullscreen {
                gpu.window
                    .set_fullscreen(Some(Fullscreen::Borderless(None)));
            } else {
                gpu.window.set_fullscreen(None);
            }
        }
    }

    fn request_fit_client_resolution(&self) {
        let Some(ref gpu) = self.gpu else {
            return;
        };
        let Some(mon) = gpu.window.current_monitor() else {
            return;
        };
        let phys = mon.size();
        let aspect = (phys.width as f32) / (phys.height.max(1) as f32);
        // Pick crisp standard resolution matching client's display aspect ratio (16:10 Mac Retina vs 16:9)
        let (w, h) = if (aspect - 1.6).abs() < 0.08 {
            if phys.width >= 2400 {
                (2560, 1600)
            } else {
                (1920, 1200)
            }
        } else if phys.width >= 2400 {
            (2560, 1440)
        } else {
            (1920, 1080)
        };
        self.shared.send_control(ControlMessage::SetDisplayMode {
            width: w,
            height: h,
            refresh_hz: self.form.target_fps as u32,
        });
        self.shared
            .set_toast(format!("已请求主机适配本机分辨率 ({w}×{h})"));
    }

    fn send_combo(&self, keys: &[(u16, bool)]) {
        for &(sc, ext) in keys {
            self.shared.send_input(InputEvent::Key {
                scancode: sc,
                extended: ext,
                pressed: true,
            });
        }
        for &(sc, ext) in keys.iter().rev() {
            self.shared.send_input(InputEvent::Key {
                scancode: sc,
                extended: ext,
                pressed: false,
            });
        }
    }

    fn render_frame(&mut self) {
        let Some(ref mut gpu) = self.gpu else {
            return;
        };

        // Load cached live desktop thumbnails once at startup & apply any freshly captured screenshots
        if !self.thumbs_loaded {
            self.thumbs_loaded = true;
            for dev in &self.saved_devices {
                let key = dev.thumb_key();
                if let Some((w, h, rgba)) = load_thumbnail(&key) {
                    let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                    let tex = gpu.egui_ctx.load_texture(
                        format!("thumb_{key}"),
                        img,
                        egui::TextureOptions::LINEAR,
                    );
                    self.device_thumbs.insert(key, tex);
                }
            }
        }
        {
            let updates: Vec<_> = self.pending_thumb_updates.lock().drain(..).collect();
            for (key, w, h, rgba) in updates {
                let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                let tex = gpu.egui_ctx.load_texture(
                    format!("thumb_{key}"),
                    img,
                    egui::TextureOptions::LINEAR,
                );
                self.device_thumbs.insert(key, tex);
            }
        }

        // Acquire the swapchain drawable FIRST (Fifo VSync may block here), then pop the newest
        // decoded frame immediately before GPU upload so we never present a frame aged during VSync wait.
        let output = match gpu.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                gpu.surface.configure(&gpu.device, &gpu.surface_config);
                return;
            }
            Err(e) => {
                warn!(error = %e, "Surface acquire error");
                return;
            }
        };

        let ready_frame = self.shared.latest_frame.lock().take();
        let decoded_at = ready_frame.as_ref().map(|ready| ready.decoded_at);
        if let Some(ready) = ready_frame {
            let frame = ready.frame;
            let upload_t0 = Instant::now();
            gpu.video_renderer.upload_frame(&gpu.device, &gpu.queue, &frame);
            let upload_us = upload_t0.elapsed().as_micros() as u64;
            self.shared.stats.lock().upload_ms = Some(upload_us as f32 / 1000.0);
            static PROFILE_UPLOAD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *PROFILE_UPLOAD.get_or_init(|| std::env::var_os("PRISMDESK_PROFILE_COPY").is_some())
            {
                static UP_SAMPLES: std::sync::OnceLock<Mutex<Vec<u64>>> =
                    std::sync::OnceLock::new();
                let mut s = UP_SAMPLES.get_or_init(|| Mutex::new(Vec::new())).lock();
                s.push(upload_us);
                if s.len() >= 60 {
                    s.sort_unstable();
                    let p50 = s[s.len() / 2] as f64 / 1000.0;
                    let p95 = s[(s.len() * 95) / 100] as f64 / 1000.0;
                    let st = self.shared.stats.lock();
                    info!(
                        res = format!("{}x{}", st.frame_width, st.frame_height),
                        pixel_format = st.pixel_format,
                        color_range = st.color_range,
                        wgpu_upload_p50_ms = p50,
                        wgpu_upload_p95_ms = p95,
                        "GPU texture upload overhead"
                    );
                    s.clear();
                }
            }
            if let Some(ref key) = self.active_thumb_key {
                let due = self
                    .last_thumb_capture
                    .map(|t| t.elapsed() >= Duration::from_secs(15))
                    .unwrap_or(true);
                if due {
                    self.last_thumb_capture = Some(Instant::now());
                    let key_owned = key.clone();
                    let pending = self.pending_thumb_updates.clone();
                    let proxy = self.proxy.clone();
                    let repaint_queued = self.repaint_queued.clone();
                    std::thread::spawn(move || {
                        if let Some((w, h, rgba)) = save_thumbnail_from_frame(&key_owned, &frame) {
                            pending.lock().push((key_owned, w, h, rgba));
                            if !repaint_queued.swap(true, Ordering::AcqRel) {
                                let _ = proxy.send_event(UserEvent::WakeRepaint);
                            }
                        }
                    });
                }
            }
        }

        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("prism_frame_encoder"),
            });

        let win_w = gpu.surface_config.width;
        let win_h = gpu.surface_config.height;
        gpu.video_renderer.scale_mode = if self.form.pixel_1to1 {
            ViewScaleMode::Pixel1To1
        } else {
            ViewScaleMode::Fit
        };
        gpu.last_viewport = gpu.video_renderer.render(&gpu.queue, &mut encoder, &view, win_w, win_h);

        let raw_input = gpu.egui_state.take_egui_input(&gpu.window);
        let conn_state = self.shared.conn_state.lock().clone();
        let stats = self.shared.stats.lock().clone();
        let toast = self.shared.active_toast();
        let mut is_muted = self.shared.audio_muted.load(Ordering::Relaxed);

        self.host_mgr.refresh_status();

        // Track connection drops for automatic reconnect & optional auto-fit resolution
        let mut auto_fit_now = false;
        if matches!(conn_state, ConnectionState::Connected { .. }) {
            self.was_connected = true;
            self.reconnect_attempts = 0;
            self.last_reconnect_try = None;
            if self.form.auto_fit_resolution && !self.auto_fit_applied {
                self.auto_fit_applied = true;
                auto_fit_now = true;
            }
        } else {
            self.auto_fit_applied = false;
        }
        let mut auto_reconnect_now = false;
        let reconnecting_attempt = if self.was_connected
            && !self.user_disconnected
            && self.form.auto_reconnect
            && matches!(conn_state, ConnectionState::Error(_))
            && self.reconnect_attempts < 5
        {
            let due = self
                .last_reconnect_try
                .map(|t| t.elapsed() >= Duration::from_secs(3))
                .unwrap_or(true);
            if due {
                self.reconnect_attempts += 1;
                self.last_reconnect_try = Some(Instant::now());
                auto_reconnect_now = true;
            }
            Some(self.reconnect_attempts)
        } else {
            None
        };

        let probe_snapshot = self.probe_results.lock().clone();
        let remote_dir_snapshot = self.shared.remote_dir.lock().clone();
        let file_transfer_snapshot = self.shared.file_transfer.lock().clone().filter(|t| {
            !t.finished || t.updated_at.elapsed() < Duration::from_secs(12)
        });
        let mut act = ui::UiActions::default();

        let hovered_file_name = self
            .hovered_file
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(str::to_string);
        let viewport_1to1_norm = if self.form.pixel_1to1
            && (gpu.last_viewport.src_w < 0.999 || gpu.last_viewport.src_h < 0.999)
        {
            Some((
                gpu.last_viewport.src_x,
                gpu.last_viewport.src_y,
                gpu.last_viewport.src_w,
                gpu.last_viewport.src_h,
            ))
        } else {
            None
        };
        let mut hud_hovered_now = false;
        let hud_auto_collapsed = self.form.show_hud
            && self.hud_last_hover.elapsed() >= Duration::from_secs(3)
            && !gpu.egui_ctx.memory(|m| m.any_popup_open());

        let full_output = gpu.egui_ctx.run(raw_input, |ctx| {
            let mut view = ui::UiViewState {
                form: &mut self.form,
                active_tab: &mut self.active_tab,
                show_add_device: &mut self.show_add_device,
                show_pairing_import: &mut self.show_pairing_import,
                show_host_logs: &mut self.show_host_logs,
                show_file_mgr: &mut self.show_file_mgr,
                pairing_import_input: &mut self.pairing_import_input,
                saved_devices: &self.saved_devices,
                probe_snapshot: &probe_snapshot,
                device_thumbs: &self.device_thumbs,
                remote_dir: &remote_dir_snapshot,
                file_transfer: file_transfer_snapshot.as_ref(),
                host_cfg: &mut self.host_cfg,
                host_mgr: &self.host_mgr,
                conn_state: &conn_state,
                stats: &stats,
                toast: toast.as_deref(),
                is_muted: &mut is_muted,
                reconnecting_attempt,
                hovered_file_name: hovered_file_name.as_deref(),
                hud_auto_collapsed,
                hud_hovered_now: &mut hud_hovered_now,
                viewport_1to1_norm,
            };
            act = ui::render_ui(ctx, &mut view);
        });
        if hud_hovered_now || gpu.egui_ctx.memory(|m| m.any_popup_open()) {
            self.hud_last_hover = Instant::now();
        }

        gpu.egui_state
            .handle_platform_output(&gpu.window, full_output.platform_output);

        // Apply 0ms local hardware cursor synchronized from host when over the remote desktop
        if matches!(conn_state, ConnectionState::Connected { .. })
            && !self.form.relative_mouse
            && !gpu.egui_ctx.is_pointer_over_area()
        {
            let shape = *self.shared.cursor_shape.lock();
            if shape == CursorShapeKind::Hidden {
                gpu.window.set_cursor_visible(false);
            } else {
                gpu.window.set_cursor_visible(true);
                gpu.window.set_cursor(map_cursor_icon(shape));
            }
        } else if !self.form.relative_mouse {
            gpu.window.set_cursor_visible(true);
        }

        let tris = gpu
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);
        for (id, image_delta) in &full_output.textures_delta.set {
            gpu.egui_renderer
                .update_texture(&gpu.device, &gpu.queue, *id, image_delta);
        }

        let screen_desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [win_w, win_h],
            pixels_per_point: full_output.pixels_per_point,
        };
        gpu.egui_renderer
            .update_buffers(&gpu.device, &gpu.queue, &mut encoder, &tris, &screen_desc);

        {
            let mut rpass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("prism_egui_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                })
                .forget_lifetime();
            gpu.egui_renderer.render(&mut rpass, &tris, &screen_desc);
        }

        for id in &full_output.textures_delta.free {
            gpu.egui_renderer.free_texture(id);
        }

        gpu.queue.submit(std::iter::once(encoder.finish()));
        output.present();
        if let Some(decoded_at) = decoded_at {
            self.shared.stats.lock().decode_to_present_ms =
                Some(decoded_at.elapsed().as_secs_f32() * 1000.0);
        }

        // Execute deferred UI actions
        if let Some(msg) = act.toast_msg {
            self.shared.set_toast(msg);
        }
        if let Some(dir_path) = act.list_dir {
            self.shared.remote_dir.lock().loading = true;
            self.shared
                .send_control(ControlMessage::ListDir { path: dir_path });
        }
        if let Some(dl_path) = act.download_file {
            let fname = std::path::Path::new(&dl_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            *self.shared.file_transfer.lock() = Some(network::FileTransferProgress {
                file_name: fname.clone(),
                is_upload: false,
                bytes_done: 0,
                total_bytes: 0,
                speed_mbps: 0.0,
                finished: false,
                updated_at: Instant::now(),
            });
            self.shared.set_toast(format!("正在从主机下载: {fname} ..."));
            self.shared
                .send_control(ControlMessage::DownloadFile { path: dl_path });
        }
        if let Some(dev) = act.import_device {
            self.form.apply_saved(&dev);
            upsert_device(&mut self.saved_devices, dev);
            self.sync_probe_targets();
        }
        if act.save_card_only {
            let saved = self.form.to_saved();
            upsert_device(&mut self.saved_devices, saved);
            self.sync_probe_targets();
            self.shared.set_toast("设备卡片已保存");
        }
        if let Some(idx) = act.edit_card {
            if let Some(dev) = self.saved_devices.get(idx).cloned() {
                self.form.apply_saved(&dev);
                self.show_add_device = true;
                self.show_pairing_import = false;
            }
        }
        if let Some(idx) = act.delete_card {
            if idx < self.saved_devices.len() {
                self.saved_devices.remove(idx);
                save_devices(&self.saved_devices);
                self.sync_probe_targets();
            }
        }
        if let Some(idx) = act.connect_card {
            if let Some(dev) = self.saved_devices.get(idx).cloned() {
                self.form.apply_saved(&dev);
                act.connect = true;
            }
        }
        if act.cancel_reconnect {
            self.was_connected = false;
            self.user_disconnected = true;
            self.reconnect_attempts = 0;
        }
        if act.connect || auto_reconnect_now {
            self.trigger_connect();
        }
        if act.disconnect {
            self.user_disconnected = true;
            self.was_connected = false;
            self.reconnect_attempts = 0;
            self.toggle_relative_mouse(false);
            self.form.privacy_screen = false;
            self.shared.disconnect();
            if let Some(ref mut g) = self.gpu {
                g.video_renderer.has_frame = false;
            }
        }
        if act.apply_stream {
            self.shared
                .send_control(ControlMessage::SetStreamConfig(self.form.stream_config()));
        }
        if act.keyframe {
            self.shared.send_control(ControlMessage::RequestKeyFrame);
        }
        if let Some(rel) = act.toggle_rel {
            self.toggle_relative_mouse(rel);
        }
        if act.toggle_fs {
            self.toggle_fullscreen();
        }
        if let Some(enable_1to1) = act.toggle_pixel_1to1 {
            self.form.pixel_1to1 = enable_1to1;
            if let Some(ref mut gpu) = self.gpu {
                gpu.video_renderer.scale_mode = if enable_1to1 {
                    ViewScaleMode::Pixel1To1
                } else {
                    ViewScaleMode::Fit
                };
                if enable_1to1 {
                    let vw = gpu.video_renderer.video_width as f32;
                    let vh = gpu.video_renderer.video_height as f32;
                    let ww = gpu.surface_config.width as f32;
                    let wh = gpu.surface_config.height as f32;
                    gpu.video_renderer.pan_x = ((vw - ww) * 0.5).max(0.0).floor();
                    gpu.video_renderer.pan_y = ((vh - wh) * 0.5).max(0.0).floor();
                }
            }
            self.request_redraw_coalesced();
        }
        if let Some(mon) = act.switch_monitor {
            self.shared
                .send_control(ControlMessage::SwitchMonitor { monitor_index: mon });
        }
        if act.fit_client_res || auto_fit_now {
            self.request_fit_client_resolution();
        }
        if let Some((w, h, hz)) = act.set_res {
            self.shared.send_control(ControlMessage::SetDisplayMode {
                width: w,
                height: h,
                refresh_hz: hz,
            });
        }
        if let Some(priv_on) = act.set_privacy {
            self.shared
                .send_control(ControlMessage::SetPrivacyScreen { enabled: priv_on });
        }
        if let Some(muted) = act.set_muted {
            self.shared.set_audio_muted(muted);
        }
        if let Some(combo) = act.combo {
            match combo {
                // Win + D (Show Desktop)
                1 => self.send_combo(&[(0x5B, true), (0x20, false)]),
                // Alt + Tab
                2 => self.send_combo(&[(0x38, false), (0x0F, false)]),
                // Ctrl + Shift + Esc (Task Manager)
                3 => self.send_combo(&[(0x1D, false), (0x2A, false), (0x01, false)]),
                // Win + Tab (Task View)
                4 => self.send_combo(&[(0x5B, true), (0x0F, false)]),
                // Win + Shift + S (Snipping Tool)
                5 => self.send_combo(&[(0x5B, true), (0x2A, false), (0x1F, false)]),
                // Win + L (Lock Screen)
                6 => self.send_combo(&[(0x5B, true), (0x26, false)]),
                _ => {}
            }
        }
        if act.save_host_cfg {
            self.host_cfg.save();
        }
        if act.refresh_ips {
            self.host_mgr.refresh_network_addrs();
        }
        if act.start_host {
            self.host_mgr.start(&self.host_cfg);
        }
        if act.stop_host {
            self.host_mgr.stop();
        }
        if act.open_firewall {
            #[cfg(windows)]
            self.host_mgr.open_windows_firewall();
        }
        if act.install_service {
            #[cfg(windows)]
            self.host_mgr.install_windows_service(&self.host_cfg);
        }
        // Lightweight periodic repaint for reconnect countdown or live host status
        if self.host_mgr.running || reconnecting_attempt.is_some() {
            if let Some(ref gpu) = self.gpu {
                gpu.egui_ctx
                    .request_repaint_after(Duration::from_millis(500));
            }
        }
        // If a newer frame arrived while we were presenting, schedule the next redraw immediately
        if self.shared.latest_frame.lock().is_some() {
            self.request_redraw_coalesced();
        }
    }
}
impl ApplicationHandler<UserEvent> for PrismApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gpu.is_some() {
            return;
        }
        let win_icon = winit::window::Icon::from_rgba(
            include_bytes!("../../../assets/prismdesk_64.rgba").to_vec(),
            64,
            64,
        )
        .ok();
        let attrs = Window::default_attributes()
            .with_title("PrismDesk v1.0.0 · 4:4:4 原画远程控制")
            .with_window_icon(win_icon)
            .with_inner_size(LogicalSize::new(1240.0, 760.0))
            .with_theme(Some(winit::window::Theme::Dark))
            .with_visible(!self.args.minimized);
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("create winit window"),
        );

        let instance = wgpu::Instance::default();
        let surface = instance
            .create_surface(window.clone())
            .expect("create wgpu surface");
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .expect("find suitable GPU adapter");

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("prism_device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: Default::default(),
            },
            None,
        ))
        .expect("create wgpu device");

        let caps = surface.get_capabilities(&adapter);
        // Prefer non-sRGB Bgra8Unorm/Rgba8Unorm so egui dark-glass UI has true deep contrast
        // (VideoRenderer outputs exact sRGB directly when output_is_srgb == false).
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .or_else(|| caps.formats.iter().copied().find(|f| !f.is_srgb()))
            .unwrap_or(caps.formats[0]);

        let size = window.inner_size();
        // Use Fifo (VSync) on all platforms so idle GUI never spins at 100% CPU on high-Hz monitors
        let present_mode = wgpu::PresentMode::Fifo;

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &surface_config);

        let video_renderer = VideoRenderer::new(&device, format);

        let egui_ctx = egui::Context::default();
        install_cjk_fallback_font(&egui_ctx);
        theme::apply_prism_theme(&egui_ctx);
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let egui_renderer = egui_wgpu::Renderer::new(&device, format, None, 1, false);

        info!(
            adapter = %adapter.get_info().name,
            ?format,
            ?present_mode,
            "wgpu client renderer initialized"
        );

        self.gpu = Some(GpuState {
            window,
            surface,
            device,
            queue,
            surface_config,
            video_renderer,
            egui_ctx,
            egui_state,
            egui_renderer,
            last_viewport: VideoViewport::default(),
        });

        if self.args.auto_connect && !self.auto_connected {
            self.auto_connected = true;
            self.trigger_connect();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::WakeRepaint => {
                self.repaint_queued.store(false, Ordering::Release);
                self.request_redraw_coalesced();
            }
            UserEvent::TrayShow => {
                if let Some(ref gpu) = self.gpu {
                    gpu.window.set_visible(true);
                    gpu.window.set_minimized(false);
                    gpu.window.focus_window();
                }
                self.request_redraw_coalesced();
            }
            UserEvent::TrayExit => {
                self.shared.disconnect();
                self.host_mgr.stop();
                event_loop.exit();
            }
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if self.form.relative_mouse && self.is_connected() {
            if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
                let ix = dx.round() as i32;
                let iy = dy.round() as i32;
                if ix != 0 || iy != 0 {
                    self.shared
                        .send_input(InputEvent::MouseMoveRel { dx: ix, dy: iy });
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let (egui_consumed, egui_repaint) = if let Some(ref mut gpu) = self.gpu {
            let resp = gpu.egui_state.on_window_event(&gpu.window, &event);
            (resp.consumed, resp.repaint)
        } else {
            (false, false)
        };
        if egui_repaint {
            self.request_redraw_coalesced();
        }

        match event {
            WindowEvent::CloseRequested => {
                // Clicking 'X' always minimizes/hides cleanly to system tray (keeps background host service alive!).
                // Users can fully exit via the Windows system tray right-click menu or macOS Cmd+Q.
                if self.is_connected() {
                    self.user_disconnected = true;
                    self.was_connected = false;
                    self.reconnect_attempts = 0;
                    self.toggle_relative_mouse(false);
                    self.form.privacy_screen = false;
                    self.shared.disconnect();
                    if let Some(ref mut g) = self.gpu {
                        g.video_renderer.has_frame = false;
                    }
                }
                #[cfg(windows)]
                if let Some(ref gpu) = self.gpu {
                    gpu.window.set_visible(false);
                    return;
                }
                #[cfg(target_os = "macos")]
                if let Some(ref gpu) = self.gpu {
                    gpu.window.set_visible(false);
                    return;
                }
                self.host_mgr.stop();
                event_loop.exit();
            }
            WindowEvent::HoveredFile(path) => {
                if self.is_connected() && path.is_file() {
                    self.hovered_file = Some(path);
                    self.request_redraw_coalesced();
                }
            }
            WindowEvent::HoveredFileCancelled => {
                if self.hovered_file.take().is_some() {
                    self.request_redraw_coalesced();
                }
            }
            WindowEvent::DroppedFile(path) => {
                self.hovered_file = None;
                if self.is_connected() && path.is_file() {
                    self.shared.queue_file_upload(path);
                }
                self.request_redraw_coalesced();
            }
            WindowEvent::Resized(new_size) => {
                let mut resized = false;
                if let Some(ref mut gpu) = self.gpu {
                    if new_size.width > 0 && new_size.height > 0 {
                        gpu.surface_config.width = new_size.width;
                        gpu.surface_config.height = new_size.height;
                        gpu.surface.configure(&gpu.device, &gpu.surface_config);
                        resized = true;
                    }
                }
                if resized {
                    self.request_redraw_coalesced();
                }
            }
            WindowEvent::Focused(false) => {
                if self.is_connected() {
                    self.shared.send_input(InputEvent::ReleaseAll);
                    if self.form.relative_mouse {
                        self.toggle_relative_mouse(false);
                    }
                }
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        physical_key: PhysicalKey::Code(code),
                        state,
                        ..
                    },
                ..
            } => {
                let pressed = state == ElementState::Pressed;
                if pressed && self.is_connected() {
                    if code == KeyCode::F8 {
                        self.form.pixel_1to1 = !self.form.pixel_1to1;
                        if let Some(ref mut gpu) = self.gpu {
                            gpu.video_renderer.scale_mode = if self.form.pixel_1to1 {
                                ViewScaleMode::Pixel1To1
                            } else {
                                ViewScaleMode::Fit
                            };
                            if self.form.pixel_1to1 {
                                let vw = gpu.video_renderer.video_width as f32;
                                let vh = gpu.video_renderer.video_height as f32;
                                let ww = gpu.surface_config.width as f32;
                                let wh = gpu.surface_config.height as f32;
                                gpu.video_renderer.pan_x = ((vw - ww) * 0.5).max(0.0).floor();
                                gpu.video_renderer.pan_y = ((vh - wh) * 0.5).max(0.0).floor();
                            }
                        }
                        self.request_redraw_coalesced();
                        return;
                    }
                    if code == KeyCode::F9 {
                        self.form.show_hud = !self.form.show_hud;
                        self.request_redraw_coalesced();
                        return;
                    }
                    if code == KeyCode::F10 {
                        let next = !self.form.relative_mouse;
                        self.toggle_relative_mouse(next);
                        return;
                    }
                    if code == KeyCode::F11 {
                        self.toggle_fullscreen();
                        return;
                    }
                }

                if self.is_connected() && !egui_consumed {
                    if let Some((scancode, extended)) =
                        keycode_to_scancode(code, self.form.swap_cmd_ctrl)
                    {
                        self.shared.send_input(InputEvent::Key {
                            scancode,
                            extended,
                            pressed,
                        });
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if self.is_connected() && position.y <= 32.0 {
                    let was_collapsed =
                        self.hud_last_hover.elapsed() >= Duration::from_secs(3);
                    self.hud_last_hover = Instant::now();
                    if was_collapsed {
                        self.request_redraw_coalesced();
                    }
                }
                if self.is_connected() && !self.form.relative_mouse && !egui_consumed {
                    let mut panned = false;
                    if let Some(ref mut gpu) = self.gpu {
                        // In 1:1 physical pixel mode, moving cursor into the outer 12% edge margin smoothly pans
                        if self.form.pixel_1to1 {
                            let ww = gpu.surface_config.width as f32;
                            let wh = gpu.surface_config.height as f32;
                            let vw = gpu.video_renderer.video_width as f32;
                            let vh = gpu.video_renderer.video_height as f32;
                            let max_px = (vw - ww).max(0.0);
                            let max_py = (vh - wh).max(0.0);
                            let px = position.x as f32;
                            let py = position.y as f32;
                            if max_px > 0.0 && ww > 1.0 {
                                let edge = (ww * 0.12).max(48.0);
                                let step = if px < edge {
                                    -((1.0 - px / edge) * 32.0)
                                } else if px > ww - edge {
                                    ((px - (ww - edge)) / edge) * 32.0
                                } else {
                                    0.0
                                };
                                if step.abs() >= 1.0 {
                                    let next = (gpu.video_renderer.pan_x + step).clamp(0.0, max_px).floor();
                                    if (next - gpu.video_renderer.pan_x).abs() >= 1.0 {
                                        gpu.video_renderer.pan_x = next;
                                        panned = true;
                                    }
                                }
                            }
                            if max_py > 0.0 && wh > 1.0 {
                                let edge = (wh * 0.12).max(48.0);
                                let step = if py < edge {
                                    -((1.0 - py / edge) * 32.0)
                                } else if py > wh - edge {
                                    ((py - (wh - edge)) / edge) * 32.0
                                } else {
                                    0.0
                                };
                                if step.abs() >= 1.0 {
                                    let next = (gpu.video_renderer.pan_y + step).clamp(0.0, max_py).floor();
                                    if (next - gpu.video_renderer.pan_y).abs() >= 1.0 {
                                        gpu.video_renderer.pan_y = next;
                                        panned = true;
                                    }
                                }
                            }
                        }
                        if let Some((nx, ny)) =
                            gpu.last_viewport
                                .map_pointer(position.x as f32, position.y as f32)
                        {
                            self.shared
                                .send_input(InputEvent::MouseMoveAbs { x: nx, y: ny });
                        }
                    }
                    if panned {
                        self.request_redraw_coalesced();
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if self.is_connected() && (!egui_consumed || self.form.relative_mouse) {
                    let mapped = match button {
                        WinitMouseButton::Left => Some(MouseButton::Left),
                        WinitMouseButton::Right => Some(MouseButton::Right),
                        WinitMouseButton::Middle => Some(MouseButton::Middle),
                        WinitMouseButton::Back => Some(MouseButton::Back),
                        WinitMouseButton::Forward => Some(MouseButton::Forward),
                        _ => None,
                    };
                    if let Some(btn) = mapped {
                        self.shared.send_input(InputEvent::MouseButton {
                            button: btn,
                            pressed: state == ElementState::Pressed,
                        });
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.is_connected() && !egui_consumed {
                    match delta {
                        MouseScrollDelta::LineDelta(x, y) => {
                            self.shared.send_input(InputEvent::MouseWheel { dx: x, dy: y });
                        }
                        MouseScrollDelta::PixelDelta(p) => {
                            // Accumulate sub-tick Mac trackpad deltas for buttery-smooth two-finger scrolling
                            self.scroll_accum_x += (p.x / 16.0) as f32;
                            self.scroll_accum_y += (p.y / 16.0) as f32;
                            let send_x = if self.scroll_accum_x.abs() >= 0.15 {
                                let v = self.scroll_accum_x;
                                self.scroll_accum_x = 0.0;
                                v
                            } else {
                                0.0
                            };
                            let send_y = if self.scroll_accum_y.abs() >= 0.15 {
                                let v = self.scroll_accum_y;
                                self.scroll_accum_y = 0.0;
                                v
                            } else {
                                0.0
                            };
                            if send_x != 0.0 || send_y != 0.0 {
                                self.shared.send_input(InputEvent::MouseWheel {
                                    dx: send_x,
                                    dy: send_y,
                                });
                            }
                        }
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                self.redraw_pending = false;
                self.render_frame();
            }
            _ => {}
        }
    }
}

fn map_cursor_icon(shape: CursorShapeKind) -> CursorIcon {
    match shape {
        CursorShapeKind::Default | CursorShapeKind::Hidden => CursorIcon::Default,
        CursorShapeKind::Pointer => CursorIcon::Pointer,
        CursorShapeKind::Text => CursorIcon::Text,
        CursorShapeKind::Crosshair => CursorIcon::Crosshair,
        CursorShapeKind::Move => CursorIcon::Move,
        CursorShapeKind::ResizeNs => CursorIcon::NsResize,
        CursorShapeKind::ResizeEw => CursorIcon::EwResize,
        CursorShapeKind::ResizeNesw => CursorIcon::NeswResize,
        CursorShapeKind::ResizeNwse => CursorIcon::NwseResize,
        CursorShapeKind::Wait => CursorIcon::Wait,
        CursorShapeKind::Progress => CursorIcon::Progress,
        CursorShapeKind::NotAllowed => CursorIcon::NotAllowed,
    }
}

fn install_cjk_fallback_font(ctx: &egui::Context) {
    let candidates: &[&str] = &[
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/STHeiti Medium.ttc",
        "/System/Library/Fonts/STHeiti Light.ttc",
        "/System/Library/Fonts/Supplemental/Songti.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    ];

    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("cjk_sys".to_owned(), egui::FontData::from_owned(bytes));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .push("cjk_sys".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk_sys".to_owned());
            ctx.set_fonts(fonts);
            info!(font = path, "Loaded system CJK font for UI");
            return;
        }
    }
}

#[cfg(windows)]
fn acquire_windows_single_instance() -> Option<isize> {
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            lp_mutex_attributes: *const std::ffi::c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> isize;
        fn GetLastError() -> u32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn FindWindowW(lp_class_name: *const u16, lp_window_name: *const u16) -> isize;
        fn ShowWindow(h_wnd: isize, n_cmd_show: i32) -> i32;
        fn SetForegroundWindow(h_wnd: isize) -> i32;
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;
    let name: Vec<u16> = "Local\\PrismDeskUnifiedGuiMutex\0".encode_utf16().collect();
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
        if handle == 0 {
            return None;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // Restore existing window (even if hidden in Windows system tray!)
            for title in [
                "PrismDesk v1.0.0 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.9.0 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.8.4 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.8.3 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.8.2 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.8.1 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.8.0 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.7.0 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.6.0 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.5.0 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.4.0 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.3.0 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.2.3 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.2 · 4:4:4 原画远程控制\0",
            ] {
                let wtitle: Vec<u16> = title.encode_utf16().collect();
                let hwnd = FindWindowW(std::ptr::null(), wtitle.as_ptr());
                if hwnd != 0 {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                    return None;
                }
            }
            return Some(handle);
        }
        Some(handle)
    }
}

fn main() -> Result<()> {
    // On macOS, run the host service inside the EXACT same `PrismDesk` executable (`--host-daemon`)
    // so macOS TCC Screen Recording & Accessibility permissions granted to `PrismDesk.app`
    // apply 100% identically to ScreenCaptureKit and CGEventPost (single ad-hoc CDHash!).
    #[cfg(target_os = "macos")]
    {
        let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        if raw_args.get(1).and_then(|s| s.to_str()) == Some("--host-daemon") {
            let mut host_args = Vec::with_capacity(raw_args.len().saturating_sub(1));
            host_args.push(std::ffi::OsString::from("prism-host"));
            host_args.extend_from_slice(&raw_args[2..]);
            return prism_host::run_cli_from(host_args);
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,wgpu_core=warn,wgpu_hal=warn,naga=warn")),
        )
        .init();

    let args = CliArgs::parse();

    // Prevent duplicate GUI + prism-host instances on Windows from fighting over UDP 19445
    #[cfg(windows)]
    let _single_instance_guard = if !args.auto_connect {
        match acquire_windows_single_instance() {
            Some(h) => Some(h),
            None => {
                info!("PrismDesk is already running; exiting duplicate instance");
                return Ok(());
            }
        }
    } else {
        None
    };

    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();

    let host_cfg = HostUiConfig::load_or_create();
    let mut host_mgr = HostServiceManager::new();
    #[cfg(any(windows, target_os = "macos"))]
    if host_cfg.auto_start_host && !args.auto_connect {
        host_mgr.start(&host_cfg);
    }

    let saved_devices = load_devices();
    let mut form = UiForm::from_args(&args);
    if args.direct.is_none() && args.id.is_empty() {
        if let Some(first) = saved_devices.first() {
            form.apply_saved(first);
        }
    }

    let shared = SharedSessionState::new();
    let probe_devices_shared = Arc::new(Mutex::new(saved_devices.clone()));
    let probe_results: Arc<Mutex<HashMap<String, DeviceProbeStatus>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // Lightweight background UDP probe thread (updates online green dot + RTT ms on saved device cards!)
    {
        let devs_ref = probe_devices_shared.clone();
        let res_ref = probe_results.clone();
        let shared_ref = shared.clone();
        let proxy_ref = proxy.clone();
        std::thread::spawn(move || loop {
            let is_idle = !matches!(
                *shared_ref.conn_state.lock(),
                ConnectionState::Connected { .. }
            );
            if is_idle {
                let list = devs_ref.lock().clone();
                for d in list {
                    if !d.is_direct {
                        continue;
                    }
                    let addrs = d.candidate_addrs();
                    let status = probe_device_endpoints(&addrs, 350);
                    res_ref
                        .lock()
                        .insert(d.direct_addr.trim().to_string(), status);
                }
                let _ = proxy_ref.send_event(UserEvent::WakeRepaint);
            }
            std::thread::sleep(Duration::from_secs(4));
        });
    }

    let active_tab = if cfg!(windows) {
        NavTab::Host
    } else {
        NavTab::Devices
    };

    #[cfg(windows)]
    {
        let p_show = proxy.clone();
        let p_exit = proxy.clone();
        tray::spawn_windows_tray(
            move || {
                let _ = p_show.send_event(UserEvent::TrayShow);
            },
            move || {
                let _ = p_exit.send_event(UserEvent::TrayExit);
            },
        );
    }

    #[cfg(target_os = "macos")]
    {
        let p_show = proxy.clone();
        let p_exit = proxy.clone();
        tray::init_macos_menu_bar_tray(
            move || {
                tray::activate_macos_app();
                let _ = p_show.send_event(UserEvent::TrayShow);
            },
            move || {
                let _ = p_exit.send_event(UserEvent::TrayExit);
            },
        );
    }

    let repaint_queued = Arc::new(AtomicBool::new(false));
    let mut app = PrismApp {
        form,
        active_tab,
        show_add_device: false,
        show_pairing_import: false,
        show_host_logs: false,
        show_file_mgr: false,
        pairing_import_input: String::new(),
        saved_devices,
        probe_devices_shared,
        probe_results,
        host_cfg,
        host_mgr,
        args,
        shared,
        proxy,
        gpu: None,
        auto_connected: false,
        was_connected: false,
        user_disconnected: false,
        reconnect_attempts: 0,
        last_reconnect_try: None,
        auto_fit_applied: false,
        scroll_accum_x: 0.0,
        scroll_accum_y: 0.0,
        device_thumbs: HashMap::new(),
        pending_thumb_updates: Arc::new(Mutex::new(Vec::new())),
        active_thumb_key: None,
        last_thumb_capture: None,
        thumbs_loaded: false,
        repaint_queued,
        redraw_pending: false,
        hovered_file: None,
        hud_last_hover: Instant::now(),
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}
