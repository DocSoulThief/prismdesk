#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod decoder;
mod devices;
mod host_mgr;
mod keymap;
mod network;
mod renderer;
#[cfg(target_os = "macos")]
mod videotoolbox;

use anyhow::Result;
use clap::Parser;
use devices::{load_devices, save_devices, upsert_device, SavedDevice};
use host_mgr::{HostServiceManager, HostUiConfig};
use keymap::keycode_to_scancode;
use network::{start_session, ConnectParams, ConnectionState, SharedSessionState};
use prism_net::ConnectTarget;
use prism_proto::{
    format_peer_id, parse_peer_id, ControlMessage, CursorShapeKind, InputEvent, MouseButton,
    StreamConfig, VideoCodec,
};
use renderer::{VideoRenderer, VideoViewport};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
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
}

#[derive(Debug, Clone, Copy)]
enum UserEvent {
    WakeRepaint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectMode {
    PublicPeerId,
    DirectIp,
}

struct UiForm {
    mode: ConnectMode,
    device_nickname: String,
    server_addr: String,
    peer_id: String,
    direct_addr: String,
    password: String,
    force_relay: bool,
    codec: VideoCodec,
    bitrate_mbps: u32,
    target_fps: u16,
    cq: u8,
    show_hud: bool,
    relative_mouse: bool,
    fullscreen: bool,
    swap_cmd_ctrl: bool,
    privacy_screen: bool,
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
            password: args.password.clone(),
            force_relay: args.force_relay,
            codec,
            bitrate_mbps: 15,
            target_fps: 60,
            cq: 20,
            show_hud: true,
            relative_mouse: false,
            fullscreen: false,
            swap_cmd_ctrl: cfg!(target_os = "macos"),
            privacy_screen: false,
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
    saved_devices: Vec<SavedDevice>,
    host_cfg: HostUiConfig,
    host_mgr: HostServiceManager,
    shared: Arc<SharedSessionState>,
    proxy: EventLoopProxy<UserEvent>,
    gpu: Option<GpuState>,
    auto_connected: bool,
}

impl PrismApp {
    fn trigger_connect(&mut self) {
        self.form.error_banner = None;
        let (target, peer_id) = match self.form.mode {
            ConnectMode::DirectIp => {
                let addr: SocketAddr = match self.form.direct_addr.trim().parse() {
                    Ok(a) => a,
                    Err(_) => {
                        self.form.error_banner = Some(
                            "请输入有效的直连地址（支持 IPv4 如 100.64.0.1:19445 或 IPv6 如 [2001:db8::1]:19445）"
                                .into(),
                        );
                        return;
                    }
                };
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

        // Persist as a UU-style quick-connect device card
        let saved = self.form.to_saved();
        upsert_device(&mut self.saved_devices, saved);

        let params = ConnectParams {
            target,
            peer_id,
            password: self.form.password.clone(),
            preferred_config: self.form.stream_config(),
        };
        let proxy = self.proxy.clone();
        let wake = Arc::new(move || {
            let _ = proxy.send_event(UserEvent::WakeRepaint);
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
        if let Some(ref gpu) = self.gpu {
            if self.form.fullscreen {
                gpu.window
                    .set_fullscreen(Some(Fullscreen::Borderless(None)));
            } else {
                gpu.window.set_fullscreen(None);
            }
        }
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

        if let Some(frame) = self.shared.latest_frame.lock().take() {
            gpu.video_renderer.upload_frame(&gpu.device, &gpu.queue, &frame);
        }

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
        gpu.last_viewport = gpu.video_renderer.render(&mut encoder, &view, win_w, win_h);

        let raw_input = gpu.egui_state.take_egui_input(&gpu.window);
        let conn_state = self.shared.conn_state.lock().clone();
        let stats = self.shared.stats.lock().clone();
        let toast = self.shared.active_toast();
        let mut is_muted = self.shared.audio_muted.load(Ordering::Relaxed);

        let mut action_connect = false;
        let mut action_disconnect = false;
        let mut action_apply_stream = false;
        let mut action_keyframe = false;
        let mut action_toggle_rel = None;
        let mut action_toggle_fs = false;
        let mut action_start_host = false;
        let mut action_stop_host = false;
        let mut action_open_firewall = false;
        let mut action_install_service = false;
        let mut action_refresh_ips = false;
        let mut action_save_host_cfg = false;
        let mut action_switch_monitor: Option<u32> = None;
        let mut action_set_res: Option<(u32, u32, u32)> = None;
        let mut action_set_privacy: Option<bool> = None;
        let mut action_set_muted: Option<bool> = None;
        let mut action_combo: Option<u8> = None;
        let mut action_connect_card: Option<usize> = None;
        let mut action_delete_card: Option<usize> = None;

        self.host_mgr.refresh_status();

        let full_output = gpu.egui_ctx.run(raw_input, |ctx| {
            match &conn_state {
                ConnectionState::Connected {
                    host_name,
                    transport,
                    screen_width,
                    screen_height,
                    active_codec,
                    available_codecs,
                    monitors,
                    audio_available,
                } => {
                    if self.form.show_hud {
                        egui::TopBottomPanel::top("prism_hud")
                            .frame(
                                egui::Frame::none()
                                    .fill(egui::Color32::from_rgba_unmultiplied(15, 18, 26, 230))
                                    .inner_margin(egui::Margin::symmetric(10.0, 6.0)),
                            )
                            .show(ctx, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.strong(format!("PrismDesk · {host_name}"));
                                    ui.separator();
                                    ui.colored_label(
                                        egui::Color32::from_rgb(90, 225, 145),
                                        format!("{transport}"),
                                    );
                                    ui.separator();
                                    ui.label(format!("{screen_width}x{screen_height}"));
                                    ui.label(format!(
                                        "FPS {:.0}/{:.0}",
                                        stats.decode_fps, stats.host_fps
                                    ));
                                    ui.label(format!(
                                        "{:.1} Mbps",
                                        stats.bitrate_kbps as f32 / 1000.0
                                    ));
                                    ui.label(format!(
                                        "RTT {:.1}ms · 编码 {:.1}ms",
                                        stats.rtt_ms, stats.encode_ms
                                    ));
                                    ui.separator();

                                    egui::ComboBox::from_id_salt("hud_fps")
                                        .width(72.0)
                                        .selected_text(format!("{} FPS", self.form.target_fps))
                                        .show_ui(ui, |ui| {
                                            for fps in [30u16, 60, 120, 144] {
                                                if ui
                                                    .selectable_value(
                                                        &mut self.form.target_fps,
                                                        fps,
                                                        format!("{fps} FPS"),
                                                    )
                                                    .changed()
                                                {
                                                    action_apply_stream = true;
                                                }
                                            }
                                        });

                                    egui::ComboBox::from_id_salt("hud_codec")
                                        .selected_text(active_codec.display_name())
                                        .show_ui(ui, |ui| {
                                            for &c in available_codecs {
                                                if ui
                                                    .selectable_value(
                                                        &mut self.form.codec,
                                                        c,
                                                        c.display_name(),
                                                    )
                                                    .changed()
                                                {
                                                    action_apply_stream = true;
                                                }
                                            }
                                        });

                                    if self.form.codec != VideoCodec::LosslessRgbTile
                                        && ui
                                            .add(
                                                egui::Slider::new(
                                                    &mut self.form.bitrate_mbps,
                                                    4..=100,
                                                )
                                                .suffix(" Mbps"),
                                            )
                                            .drag_stopped()
                                    {
                                        action_apply_stream = true;
                                    }

                                    // Multi-monitor selector
                                    if monitors.len() > 1 {
                                        egui::ComboBox::from_id_salt("hud_monitor")
                                            .selected_text(format!(
                                                "屏幕 {}",
                                                self.form.selected_monitor + 1
                                            ))
                                            .show_ui(ui, |ui| {
                                                for m in monitors {
                                                    if ui
                                                        .selectable_value(
                                                            &mut self.form.selected_monitor,
                                                            m.index,
                                                            &m.name,
                                                        )
                                                        .changed()
                                                    {
                                                        action_switch_monitor = Some(m.index);
                                                    }
                                                }
                                            });
                                    }

                                    // Adaptive Resolution Menu (Mac 16:10 / 2K / 1080p)
                                    ui.menu_button("分辨率", |ui| {
                                        if ui.button("还原主机原分辨率").clicked() {
                                            action_set_res = Some((0, 0, 0));
                                            ui.close_menu();
                                        }
                                        ui.separator();
                                        for (label, w, h, hz) in [
                                            ("2560x1600 (Mac 16:10)", 2560, 1600, 60),
                                            ("1920x1200 (Mac 16:10)", 1920, 1200, 60),
                                            ("2560x1440 (2K QHD)", 2560, 1440, 60),
                                            ("1920x1080 (FHD)", 1920, 1080, 60),
                                        ] {
                                            if ui.button(label).clicked() {
                                                action_set_res = Some((w, h, hz));
                                                ui.close_menu();
                                            }
                                        }
                                    });

                                    // Quick Windows shortcut combos
                                    ui.menu_button("快捷键", |ui| {
                                        if ui.button("Win + D (显示桌面)").clicked() {
                                            action_combo = Some(1);
                                            ui.close_menu();
                                        }
                                        if ui.button("Ctrl+Shift+Esc (任务管理器)").clicked() {
                                            action_combo = Some(2);
                                            ui.close_menu();
                                        }
                                        if ui.button("Alt + Tab (切换窗口)").clicked() {
                                            action_combo = Some(3);
                                            ui.close_menu();
                                        }
                                    });

                                    // Audio Mute/Unmute
                                    if *audio_available {
                                        let label = if is_muted { "🔇 静音" } else { "🔊 音频" };
                                        if ui.button(label).clicked() {
                                            is_muted = !is_muted;
                                            action_set_muted = Some(is_muted);
                                        }
                                    }

                                    // Privacy curtain toggle
                                    let mut priv_on = self.form.privacy_screen;
                                    if ui.checkbox(&mut priv_on, "隐私黑屏").changed() {
                                        self.form.privacy_screen = priv_on;
                                        action_set_privacy = Some(priv_on);
                                    }

                                    ui.checkbox(
                                        &mut gpu.video_renderer.nearest_sampling,
                                        "点对点",
                                    );
                                    ui.checkbox(&mut self.form.swap_cmd_ctrl, "⌘↔Ctrl");

                                    let mut rel = self.form.relative_mouse;
                                    if ui.checkbox(&mut rel, "相对鼠(F10)").changed() {
                                        action_toggle_rel = Some(rel);
                                    }

                                    if ui.button("全屏(F11)").clicked() {
                                        action_toggle_fs = true;
                                    }
                                    if ui.button("IDR").clicked() {
                                        action_keyframe = true;
                                    }
                                    if ui.button("隐藏(F9)").clicked() {
                                        self.form.show_hud = false;
                                    }
                                    if ui
                                        .button(
                                            egui::RichText::new("断开")
                                                .color(egui::Color32::from_rgb(255, 110, 110)),
                                        )
                                        .clicked()
                                    {
                                        action_disconnect = true;
                                    }
                                });
                            });
                    } else {
                        egui::Area::new(egui::Id::new("hud_restore_btn"))
                            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-8.0, 8.0))
                            .show(ctx, |ui| {
                                if ui.small_button("HUD (F9)").clicked() {
                                    self.form.show_hud = true;
                                }
                            });
                    }

                    // Toast banner (e.g., drag-and-drop file transfer progress/completion)
                    if let Some(ref msg) = toast {
                        egui::Area::new(egui::Id::new("prism_toast"))
                            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -24.0))
                            .show(ctx, |ui| {
                                egui::Frame::none()
                                    .fill(egui::Color32::from_rgba_unmultiplied(20, 26, 38, 235))
                                    .rounding(egui::Rounding::same(8.0))
                                    .inner_margin(egui::Margin::symmetric(16.0, 8.0))
                                    .show(ui, |ui| {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(110, 230, 175),
                                            msg,
                                        );
                                    });
                            });
                    }
                }
                _ => {
                    egui::CentralPanel::default()
                        .frame(
                            egui::Frame::none()
                                .fill(egui::Color32::from_rgb(14, 17, 24))
                                .inner_margin(egui::Margin::same(22.0)),
                        )
                        .show(ctx, |ui| {
                            ui.vertical_centered(|ui| {
                                ui.heading(
                                    egui::RichText::new("PrismDesk v0.3.0 · 零拷贝高刷 4:4:4 远程控制")
                                        .size(26.0)
                                        .color(egui::Color32::WHITE),
                                );
                                ui.label(
                                    egui::RichText::new(
                                        "Apple VideoToolbox 免FFmpeg硬解 · WASAPI 无损音频 · 剪贴板/拖拽传文件 · IPv6 直连 & QUIC 加密穿透",
                                    )
                                    .color(egui::Color32::from_rgb(150, 168, 195)),
                                );
                                ui.add_space(14.0);
                            });

                            egui::ScrollArea::vertical().show(ui, |ui| {
                                // === UU-Remote Style Saved Device Cards ===
                                if !self.saved_devices.is_empty() {
                                    ui.label(
                                        egui::RichText::new("我的设备列表（点击一键秒连）")
                                            .strong()
                                            .color(egui::Color32::from_rgb(200, 215, 235)),
                                    );
                                    ui.add_space(6.0);
                                    ui.horizontal_wrapped(|ui| {
                                        for (idx, dev) in self.saved_devices.iter().enumerate() {
                                            egui::Frame::group(ui.style())
                                                .fill(egui::Color32::from_rgb(26, 32, 46))
                                                .rounding(egui::Rounding::same(10.0))
                                                .inner_margin(egui::Margin::same(12.0))
                                                .show(ui, |ui| {
                                                    ui.set_min_width(220.0);
                                                    ui.horizontal(|ui| {
                                                        ui.strong(
                                                            egui::RichText::new(&dev.name)
                                                                .color(egui::Color32::WHITE),
                                                        );
                                                        ui.with_layout(
                                                            egui::Layout::right_to_left(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                if ui.small_button("×").clicked() {
                                                                    action_delete_card = Some(idx);
                                                                }
                                                            },
                                                        );
                                                    });
                                                    let subtitle = if dev.is_direct {
                                                        dev.direct_addr.clone()
                                                    } else {
                                                        format!("ID: {}", dev.peer_id)
                                                    };
                                                    ui.small(
                                                        egui::RichText::new(subtitle).color(
                                                            egui::Color32::from_rgb(145, 165, 195),
                                                        ),
                                                    );
                                                    ui.small(
                                                        egui::RichText::new(
                                                            dev.codec.display_name(),
                                                        )
                                                        .color(egui::Color32::from_rgb(
                                                            100, 215, 165,
                                                        )),
                                                    );
                                                    ui.add_space(6.0);
                                                    if ui
                                                        .add(
                                                            egui::Button::new(
                                                                egui::RichText::new("一键连接")
                                                                    .color(egui::Color32::WHITE),
                                                            )
                                                            .fill(egui::Color32::from_rgb(
                                                                45, 110, 225,
                                                            )),
                                                        )
                                                        .clicked()
                                                    {
                                                        action_connect_card = Some(idx);
                                                    }
                                                });
                                        }
                                    });
                                    ui.add_space(14.0);
                                }

                                ui.columns(2, |cols| {
                                    // === 左栏：本机被控端 (Windows 原画主机) ===
                                    egui::Frame::group(cols[0].style())
                                        .fill(egui::Color32::from_rgb(22, 26, 36))
                                        .rounding(egui::Rounding::same(12.0))
                                        .inner_margin(egui::Margin::same(16.0))
                                        .show(&mut cols[0], |ui| {
                                            ui.set_min_height(430.0);
                                            ui.heading(
                                                egui::RichText::new("允许被控制（本机主机）")
                                                    .size(17.0)
                                                    .color(egui::Color32::WHITE),
                                            );
                                            ui.separator();

                                            if cfg!(windows) {
                                                let id_display =
                                                    format_peer_id(self.host_cfg.peer_id);
                                                ui.horizontal(|ui| {
                                                    ui.label("设备 ID:");
                                                    ui.strong(
                                                        egui::RichText::new(&id_display)
                                                            .size(21.0)
                                                            .monospace()
                                                            .color(egui::Color32::from_rgb(
                                                                100, 225, 175,
                                                            )),
                                                    );
                                                    if ui.small_button("复制").clicked() {
                                                        ui.output_mut(|o| {
                                                            o.copied_text = id_display.clone()
                                                        });
                                                    }
                                                });

                                                ui.add_space(5.0);
                                                ui.horizontal(|ui| {
                                                    ui.label("固定共享密码:");
                                                    let resp = ui.add_enabled(
                                                        !self.host_mgr.running,
                                                        egui::TextEdit::singleline(
                                                            &mut self.host_cfg.password,
                                                        )
                                                        .desired_width(135.0),
                                                    );
                                                    if resp.changed() {
                                                        action_save_host_cfg = true;
                                                    }
                                                    if ui.small_button("复制").clicked() {
                                                        ui.output_mut(|o| {
                                                            o.copied_text =
                                                                self.host_cfg.password.clone()
                                                        });
                                                    }
                                                });

                                                ui.add_space(5.0);
                                                if let Some(ref ts_ip) = self.host_mgr.tailscale_ip {
                                                    let ts_ep = format!(
                                                        "{}:{}",
                                                        ts_ip, self.host_cfg.bind_port
                                                    );
                                                    ui.horizontal(|ui| {
                                                        ui.colored_label(
                                                            egui::Color32::from_rgb(90, 235, 165),
                                                            "Tailscale 异地直连:",
                                                        );
                                                        ui.strong(
                                                            egui::RichText::new(&ts_ep)
                                                                .monospace()
                                                                .color(egui::Color32::from_rgb(
                                                                    120, 245, 185,
                                                                )),
                                                        );
                                                        if ui.small_button("复制").clicked() {
                                                            ui.output_mut(|o| {
                                                                o.copied_text = ts_ep.clone()
                                                            });
                                                        }
                                                    });
                                                } else {
                                                    ui.horizontal(|ui| {
                                                        ui.weak("Tailscale 异地直连: 未检测到 (登录 Tailscale 后点刷新)");
                                                        if ui.small_button("刷新IP").clicked() {
                                                            action_refresh_ips = true;
                                                        }
                                                    });
                                                }

                                                let primary_lan = self
                                                    .host_mgr
                                                    .lan_ips
                                                    .first()
                                                    .cloned()
                                                    .unwrap_or_else(|| "127.0.0.1".into());
                                                let lan_ep = format!(
                                                    "{}:{}",
                                                    primary_lan, self.host_cfg.bind_port
                                                );
                                                ui.horizontal(|ui| {
                                                    ui.label("局域网 IPv4:");
                                                    ui.monospace(&lan_ep);
                                                    if ui.small_button("复制").clicked() {
                                                        ui.output_mut(|o| {
                                                            o.copied_text = lan_ep.clone()
                                                        });
                                                    }
                                                });

                                                if let Some(ref v6) = self.host_mgr.ipv6_addr {
                                                    let v6_ep = format!(
                                                        "[{}]:{}",
                                                        v6, self.host_cfg.bind_port
                                                    );
                                                    ui.horizontal(|ui| {
                                                        ui.label("公网 IPv6:");
                                                        ui.add(
                                                            egui::Label::new(
                                                                egui::RichText::new(&v6_ep)
                                                                    .monospace()
                                                                    .size(11.0),
                                                            )
                                                            .truncate(),
                                                        );
                                                        if ui.small_button("复制").clicked() {
                                                            ui.output_mut(|o| {
                                                                o.copied_text = v6_ep.clone()
                                                            });
                                                        }
                                                    });
                                                }

                                                ui.add_space(6.0);
                                                ui.add_enabled_ui(!self.host_mgr.running, |ui| {
                                                    if ui
                                                        .checkbox(
                                                            &mut self.host_cfg.auto_start_host,
                                                            "打开 PrismDesk 时自动启动被控服务",
                                                        )
                                                        .changed()
                                                    {
                                                        action_save_host_cfg = true;
                                                    }
                                                    if ui
                                                        .checkbox(
                                                            &mut self.host_cfg.run_local_server,
                                                            "内置信令/中继服 (UDP 19444)",
                                                        )
                                                        .changed()
                                                    {
                                                        action_save_host_cfg = true;
                                                    }
                                                    if !self.host_cfg.run_local_server {
                                                        ui.horizontal(|ui| {
                                                            ui.label("公网信令服:");
                                                            ui.add(
                                                                egui::TextEdit::singleline(
                                                                    &mut self.host_cfg.server_addr,
                                                                )
                                                                .hint_text("1.2.3.4:19444"),
                                                            );
                                                        });
                                                    }
                                                    ui.horizontal(|ui| {
                                                        ui.checkbox(
                                                            &mut self.host_cfg.view_only,
                                                            "仅观看",
                                                        );
                                                        ui.checkbox(
                                                            &mut self.host_cfg.test_pattern,
                                                            "4:4:4 测试图",
                                                        );
                                                    });
                                                });

                                                ui.add_space(10.0);
                                                ui.horizontal_wrapped(|ui| {
                                                    if !self.host_mgr.running {
                                                        if ui
                                                            .add(
                                                                egui::Button::new(
                                                                    egui::RichText::new(
                                                                        "启动原画被控服务",
                                                                    )
                                                                    .size(15.0)
                                                                    .color(egui::Color32::WHITE),
                                                                )
                                                                .fill(egui::Color32::from_rgb(
                                                                    35, 138, 95,
                                                                ))
                                                                .min_size(egui::vec2(155.0, 34.0)),
                                                            )
                                                            .clicked()
                                                        {
                                                            action_start_host = true;
                                                        }
                                                    } else if ui
                                                        .add(
                                                            egui::Button::new(
                                                                egui::RichText::new("停止被控服务")
                                                                    .size(15.0)
                                                                    .color(egui::Color32::WHITE),
                                                            )
                                                            .fill(egui::Color32::from_rgb(
                                                                185, 55, 55,
                                                            ))
                                                            .min_size(egui::vec2(135.0, 34.0)),
                                                        )
                                                        .clicked()
                                                    {
                                                        action_stop_host = true;
                                                    }

                                                    if ui.button("放行防火墙").clicked() {
                                                        action_open_firewall = true;
                                                    }
                                                    if ui
                                                        .button("注册高权限服务(UAC/锁屏)")
                                                        .clicked()
                                                    {
                                                        action_install_service = true;
                                                    }
                                                });

                                                ui.add_space(6.0);
                                                let status_color = if self.host_mgr.running {
                                                    egui::Color32::from_rgb(90, 225, 145)
                                                } else {
                                                    egui::Color32::from_rgb(160, 170, 185)
                                                };
                                                ui.colored_label(
                                                    status_color,
                                                    format!("状态: {}", self.host_mgr.status_text),
                                                );

                                                egui::Frame::dark_canvas(ui.style())
                                                    .inner_margin(egui::Margin::same(8.0))
                                                    .show(ui, |ui| {
                                                        egui::ScrollArea::vertical()
                                                            .id_salt("host_logs")
                                                            .max_height(110.0)
                                                            .stick_to_bottom(true)
                                                            .show(ui, |ui| {
                                                                let logs =
                                                                    self.host_mgr.logs.lock();
                                                                if logs.is_empty() {
                                                                    ui.weak("支持 RTX 4:4:4 硬编、WASAPI 无损音频、剪贴板同步与文件接收。");
                                                                } else {
                                                                    for line in logs.iter() {
                                                                        ui.label(
                                                                            egui::RichText::new(
                                                                                line,
                                                                            )
                                                                            .monospace()
                                                                            .size(11.0),
                                                                        );
                                                                    }
                                                                }
                                                            });
                                                    });
                                            } else {
                                                ui.add_space(14.0);
                                                ui.label(
                                                    "当前运行在 macOS / Linux 原生控制端模式。",
                                                );
                                                ui.add_space(8.0);
                                                ui.colored_label(
                                                    egui::Color32::from_rgb(100, 225, 175),
                                                    "• 已启用 Apple VideoToolbox 硬件解码（免装 FFmpeg）",
                                                );
                                                ui.label(
                                                    "• 支持 Retina 点对点渲染与 ⌘↔Ctrl 键位映射",
                                                );
                                                ui.label("• 支持主机音频回传、双向剪贴板同步");
                                                ui.label(
                                                    "• 连接后直接把 Finder 文件拖进窗口即可传到 Windows 桌面",
                                                );
                                                ui.label(
                                                    "• 支持 IPv4 局域网、公网 IPv6 直连与中继穿透",
                                                );
                                            }
                                        });

                                    // === 右栏：控制远程桌面 (跨平台主控端) ===
                                    egui::Frame::group(cols[1].style())
                                        .fill(egui::Color32::from_rgb(22, 26, 36))
                                        .rounding(egui::Rounding::same(12.0))
                                        .inner_margin(egui::Margin::same(16.0))
                                        .show(&mut cols[1], |ui| {
                                            ui.set_min_height(430.0);
                                            ui.heading(
                                                egui::RichText::new("控制远程桌面（4:4:4 主控端）")
                                                    .size(17.0)
                                                    .color(egui::Color32::WHITE),
                                            );
                                            ui.separator();

                                            ui.horizontal(|ui| {
                                                ui.selectable_value(
                                                    &mut self.form.mode,
                                                    ConnectMode::DirectIp,
                                                    "直连 IPv4 / IPv6",
                                                );
                                                ui.selectable_value(
                                                    &mut self.form.mode,
                                                    ConnectMode::PublicPeerId,
                                                    "公网设备 ID (P2P / 中继)",
                                                );
                                            });
                                            ui.add_space(6.0);

                                            egui::Grid::new("connect_grid")
                                                .num_columns(2)
                                                .spacing([12.0, 9.0])
                                                .show(ui, |ui| {
                                                    ui.label("设备备注名:");
                                                    ui.text_edit_singleline(
                                                        &mut self.form.device_nickname,
                                                    );
                                                    ui.end_row();

                                                    match self.form.mode {
                                                        ConnectMode::PublicPeerId => {
                                                            ui.label("信令/中继服务器:");
                                                            ui.text_edit_singleline(
                                                                &mut self.form.server_addr,
                                                            );
                                                            ui.end_row();

                                                            ui.label("目标设备 ID:");
                                                            ui.text_edit_singleline(
                                                                &mut self.form.peer_id,
                                                            );
                                                            ui.end_row();
                                                        }
                                                        ConnectMode::DirectIp => {
                                                            ui.label("主机 IP:端口:");
                                                            ui.text_edit_singleline(
                                                                &mut self.form.direct_addr,
                                                            );
                                                            ui.end_row();
                                                        }
                                                    }

                                                    ui.label("连接密码:");
                                                    ui.add(
                                                        egui::TextEdit::singleline(
                                                            &mut self.form.password,
                                                        )
                                                        .password(true),
                                                    );
                                                    ui.end_row();

                                                    ui.label("原画编码模式:");
                                                    egui::ComboBox::from_id_salt("init_codec")
                                                        .selected_text(
                                                            self.form.codec.display_name(),
                                                        )
                                                        .show_ui(ui, |ui| {
                                                            for c in [
                                                                VideoCodec::HevcHardware,
                                                                VideoCodec::Hevc444,
                                                                VideoCodec::H264_444,
                                                                VideoCodec::LosslessRgbTile,
                                                            ] {
                                                                ui.selectable_value(
                                                                    &mut self.form.codec,
                                                                    c,
                                                                    c.display_name(),
                                                                );
                                                            }
                                                        });
                                                    ui.end_row();

                                                    ui.label("目标码率 (Mbps):");
                                                    ui.add(egui::Slider::new(
                                                        &mut self.form.bitrate_mbps,
                                                        4..=100,
                                                    ));
                                                    ui.end_row();

                                                    ui.label("目标帧率 (FPS):");
                                                    ui.horizontal(|ui| {
                                                        for fps in [30u16, 60, 120, 144] {
                                                            ui.selectable_value(
                                                                &mut self.form.target_fps,
                                                                fps,
                                                                format!("{fps}"),
                                                            );
                                                        }
                                                    });
                                                    ui.end_row();
                                                });

                                            ui.add_space(6.0);
                                            ui.checkbox(
                                                &mut self.form.swap_cmd_ctrl,
                                                "Mac 键位适配 (⌘ Command ↔ Ctrl)",
                                            );
                                            if self.form.mode == ConnectMode::PublicPeerId {
                                                ui.checkbox(
                                                    &mut self.form.force_relay,
                                                    "强制使用加密中继模式（跳过 P2P 打洞）",
                                                );
                                            }

                                            ui.add_space(12.0);
                                            let is_connecting = matches!(
                                                conn_state,
                                                ConnectionState::Connecting(_)
                                            );
                                            ui.horizontal(|ui| {
                                                if ui
                                                    .add_enabled(
                                                        !is_connecting,
                                                        egui::Button::new(
                                                            egui::RichText::new("连接原画桌面")
                                                                .size(16.0)
                                                                .color(egui::Color32::WHITE),
                                                        )
                                                        .fill(egui::Color32::from_rgb(
                                                            45, 110, 225,
                                                        ))
                                                        .min_size(egui::vec2(170.0, 38.0)),
                                                    )
                                                    .clicked()
                                                {
                                                    action_connect = true;
                                                }
                                                if is_connecting {
                                                    ui.spinner();
                                                    if let ConnectionState::Connecting(ref s) =
                                                        conn_state
                                                    {
                                                        ui.label(s);
                                                    }
                                                }
                                            });

                                            if let Some(ref err) = self.form.error_banner {
                                                ui.add_space(8.0);
                                                ui.colored_label(
                                                    egui::Color32::from_rgb(255, 110, 110),
                                                    err,
                                                );
                                            } else if let ConnectionState::Error(ref err) =
                                                conn_state
                                            {
                                                ui.add_space(8.0);
                                                ui.colored_label(
                                                    egui::Color32::from_rgb(255, 110, 110),
                                                    format!("连接失败: {err}"),
                                                );
                                            }
                                        });
                                });
                            });
                        });
                }
            }
        });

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

        // Execute deferred UI actions
        if let Some(idx) = action_delete_card {
            if idx < self.saved_devices.len() {
                self.saved_devices.remove(idx);
                save_devices(&self.saved_devices);
            }
        }
        if let Some(idx) = action_connect_card {
            if let Some(dev) = self.saved_devices.get(idx).cloned() {
                self.form.apply_saved(&dev);
                action_connect = true;
            }
        }
        if action_connect {
            self.trigger_connect();
        }
        if action_disconnect {
            self.toggle_relative_mouse(false);
            self.form.privacy_screen = false;
            self.shared.disconnect();
            if let Some(ref mut g) = self.gpu {
                g.video_renderer.has_frame = false;
            }
        }
        if action_apply_stream {
            self.shared
                .send_control(ControlMessage::SetStreamConfig(self.form.stream_config()));
        }
        if action_keyframe {
            self.shared.send_control(ControlMessage::RequestKeyFrame);
        }
        if let Some(rel) = action_toggle_rel {
            self.toggle_relative_mouse(rel);
        }
        if action_toggle_fs {
            self.toggle_fullscreen();
        }
        if let Some(mon) = action_switch_monitor {
            self.shared
                .send_control(ControlMessage::SwitchMonitor { monitor_index: mon });
        }
        if let Some((w, h, hz)) = action_set_res {
            self.shared.send_control(ControlMessage::SetDisplayMode {
                width: w,
                height: h,
                refresh_hz: hz,
            });
        }
        if let Some(priv_on) = action_set_privacy {
            self.shared
                .send_control(ControlMessage::SetPrivacyScreen { enabled: priv_on });
        }
        if let Some(muted) = action_set_muted {
            self.shared.set_audio_muted(muted);
        }
        if let Some(combo) = action_combo {
            match combo {
                // Win + D
                1 => self.send_combo(&[(0x5B, true), (0x20, false)]),
                // Ctrl + Shift + Esc
                2 => self.send_combo(&[(0x1D, false), (0x2A, false), (0x01, false)]),
                // Alt + Tab
                3 => self.send_combo(&[(0x38, false), (0x0F, false)]),
                _ => {}
            }
        }
        if action_save_host_cfg {
            self.host_cfg.save();
        }
        if action_refresh_ips {
            self.host_mgr.refresh_network_addrs();
        }
        if action_start_host {
            self.host_mgr.start(&self.host_cfg);
        }
        if action_stop_host {
            self.host_mgr.stop();
        }
        if action_open_firewall {
            #[cfg(windows)]
            self.host_mgr.open_windows_firewall();
        }
        if action_install_service {
            #[cfg(windows)]
            self.host_mgr.install_windows_service(&self.host_cfg);
        }
        // Avoid spinning 100% CPU while idle on host panel; only repaint on UI events or incoming frames!
        if self.host_mgr.running {
            if let Some(ref gpu) = self.gpu {
                gpu.egui_ctx.request_repaint_after(std::time::Duration::from_millis(500));
            }
        }
    }
}

impl ApplicationHandler<UserEvent> for PrismApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gpu.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("PrismDesk v0.3.0 · 4:4:4 原画远程控制")
            .with_inner_size(LogicalSize::new(1280.0, 780.0));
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
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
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

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: UserEvent) {
        if let Some(ref gpu) = self.gpu {
            gpu.window.request_redraw();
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
        let egui_consumed = if let Some(ref mut gpu) = self.gpu {
            let resp = gpu.egui_state.on_window_event(&gpu.window, &event);
            if resp.repaint {
                gpu.window.request_redraw();
            }
            resp.consumed
        } else {
            false
        };

        match event {
            WindowEvent::CloseRequested => {
                self.shared.disconnect();
                self.host_mgr.stop();
                event_loop.exit();
            }
            WindowEvent::DroppedFile(path) => {
                if self.is_connected() && path.is_file() {
                    self.shared.queue_file_upload(path);
                }
            }
            WindowEvent::Resized(new_size) => {
                if let Some(ref mut gpu) = self.gpu {
                    if new_size.width > 0 && new_size.height > 0 {
                        gpu.surface_config.width = new_size.width;
                        gpu.surface_config.height = new_size.height;
                        gpu.surface.configure(&gpu.device, &gpu.surface_config);
                        gpu.window.request_redraw();
                    }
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
                    if code == KeyCode::F9 {
                        self.form.show_hud = !self.form.show_hud;
                        if let Some(ref gpu) = self.gpu {
                            gpu.window.request_redraw();
                        }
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
                if self.is_connected() && !self.form.relative_mouse && !egui_consumed {
                    if let Some(ref gpu) = self.gpu {
                        if let Some((nx, ny)) =
                            gpu.last_viewport
                                .map_pointer(position.x as f32, position.y as f32)
                        {
                            self.shared
                                .send_input(InputEvent::MouseMoveAbs { x: nx, y: ny });
                        }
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
                    let (dx, dy) = match delta {
                        MouseScrollDelta::LineDelta(x, y) => (x, y),
                        MouseScrollDelta::PixelDelta(p) => {
                            ((p.x / 30.0) as f32, (p.y / 30.0) as f32)
                        }
                    };
                    self.shared.send_input(InputEvent::MouseWheel { dx, dy });
                }
            }
            WindowEvent::RedrawRequested => {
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
    const SW_RESTORE: i32 = 9;
    let name: Vec<u16> = "Local\\PrismDeskUnifiedGuiMutex\0".encode_utf16().collect();
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
        if handle == 0 {
            return None;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // Only exit if we actually found an existing visible window on the current desktop;
            // if no window exists on this desktop, allow opening normally so the user is never locked out!
            for title in [
                "PrismDesk v0.3.0 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.2.3 · 4:4:4 原画远程控制\0",
                "PrismDesk v0.2 · 4:4:4 原画远程控制\0",
            ] {
                let wtitle: Vec<u16> = title.encode_utf16().collect();
                let hwnd = FindWindowW(std::ptr::null(), wtitle.as_ptr());
                if hwnd != 0 {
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
    #[cfg(windows)]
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

    let mut app = PrismApp {
        form,
        saved_devices,
        host_cfg,
        host_mgr,
        args,
        shared: SharedSessionState::new(),
        proxy,
        gpu: None,
        auto_connected: false,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}
