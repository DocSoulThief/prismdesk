//! Commercial-grade dark-glass desktop UI, live desktop screenshot poster cards, and Dynamic Island HUD (PrismDesk v0.7.0).

use crate::devices::{decode_pairing_code, encode_pairing_code, DeviceProbeStatus, SavedDevice};
use crate::host_mgr::{HostServiceManager, HostUiConfig};
use crate::icons;
use crate::network::{
    ConnectionState, DisplayControl, FileTransferProgress, RemoteDirState, TelemetryStats,
};
use crate::renderer::ViewScaleMode;
use crate::theme;
use crate::{ConnectMode, NavTab, UiForm};
use egui::{Align2, Color32, Margin, Pos2, Rect, RichText, Stroke, Vec2};
use prism_proto::{format_peer_id, VideoCodec};
use std::collections::HashMap;

#[derive(Default)]
pub struct UiActions {
    pub connect: bool,
    pub disconnect: bool,
    pub apply_stream: bool,
    pub remember_codec: bool,
    pub keyframe: bool,
    pub toggle_rel: Option<bool>,
    pub toggle_fs: bool,
    pub view_mode: Option<ViewScaleMode>,
    pub zoom_factor: Option<f32>,
    pub start_host: bool,
    pub stop_host: bool,
    pub open_firewall: bool,
    pub install_service: bool,
    pub refresh_ips: bool,
    pub save_host_cfg: bool,
    pub switch_monitor: Option<u32>,
    pub fit_client_res: bool,
    pub set_res: Option<(u32, u32, u32)>,
    pub set_privacy: Option<bool>,
    pub set_muted: Option<bool>,
    pub combo: Option<u8>,
    pub connect_card: Option<usize>,
    pub edit_card: Option<usize>,
    pub delete_card: Option<usize>,
    pub save_card_only: bool,
    pub import_device: Option<SavedDevice>,
    pub cancel_reconnect: bool,
    pub toast_msg: Option<String>,
    pub list_dir: Option<String>,
    pub download_file: Option<String>,
}

pub struct UiViewState<'a> {
    pub form: &'a mut UiForm,
    pub active_tab: &'a mut NavTab,
    pub show_add_device: &'a mut bool,
    pub show_pairing_import: &'a mut bool,
    pub show_host_logs: &'a mut bool,
    pub show_file_mgr: &'a mut bool,
    pub pairing_import_input: &'a mut String,
    pub saved_devices: &'a [SavedDevice],
    pub probe_snapshot: &'a HashMap<String, DeviceProbeStatus>,
    pub device_thumbs: &'a HashMap<String, egui::TextureHandle>,
    pub remote_dir: &'a RemoteDirState,
    pub file_transfer: Option<&'a FileTransferProgress>,
    pub host_cfg: &'a mut HostUiConfig,
    pub host_mgr: &'a HostServiceManager,
    pub conn_state: &'a ConnectionState,
    pub stats: &'a TelemetryStats,
    pub toast: Option<&'a str>,
    pub is_muted: &'a mut bool,
    pub reconnecting_attempt: Option<u8>,
    pub hovered_file_name: Option<&'a str>,
    pub hud_auto_collapsed: bool,
    pub hud_hovered_now: &'a mut bool,
    pub cropped_viewport: Option<(f32, f32, f32, f32)>,
}

pub fn render_ui(ctx: &egui::Context, st: &mut UiViewState<'_>) -> UiActions {
    let mut act = UiActions::default();

    match st.conn_state {
        ConnectionState::Connected {
            host_name,
            transport,
            screen_width,
            screen_height,
            active_codec,
            available_codecs,
            monitors,
            display,
            audio_available,
        } => {
            render_floating_hud(
                ctx,
                st,
                &mut act,
                host_name,
                &transport.to_string(),
                *screen_width,
                *screen_height,
                *active_codec,
                available_codecs,
                monitors,
                display,
                *audio_available,
            );
            if let Some((sx, sy, sw, sh)) = st.cropped_viewport {
                render_minimap(ctx, sx, sy, sw, sh);
            }
            if let Some(fname) = st.hovered_file_name {
                render_file_drop_overlay(ctx, fname);
            }
        }
        ConnectionState::Connecting(status_msg) => {
            render_main_shell(ctx, st, &mut act);
            render_connecting_overlay(ctx, status_msg, &mut act);
        }
        _ => {
            render_main_shell(ctx, st, &mut act);
        }
    }

    // Bottom floating toast notification
    if let Some(msg) = st.toast {
        egui::Area::new(egui::Id::new("prism_toast"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgba_unmultiplied(15, 22, 36, 245))
                    .stroke(Stroke::new(
                        1.0_f32,
                        Color32::from_rgba_unmultiplied(59, 130, 246, 155),
                    ))
                    .rounding(egui::Rounding::same(12.0))
                    .inner_margin(Margin::symmetric(18.0, 10.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (dot_rect, _) =
                                ui.allocate_exact_size(Vec2::new(12.0, 12.0), egui::Sense::hover());
                            theme::paint_status_dot(ui.painter(), dot_rect.center(), true);
                            ui.label(
                                RichText::new(msg)
                                    .size(13.0)
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                            );
                        });
                    });
            });
    }

    act
}

fn refresh_picker(ui: &mut egui::Ui, form: &mut UiForm, stats: Option<&TelemetryStats>) -> bool {
    let previous = (form.adaptive_fps, form.target_fps);
    let current = if form.adaptive_fps {
        match stats {
            Some(s) if s.refresh_supported && s.limit_fps > 0 => format!("动态 · {}", s.limit_fps),
            Some(_) => "跟随屏幕".to_owned(),
            None => "动态帧率".to_owned(),
        }
    } else {
        format!("{} FPS", form.target_fps)
    };
    egui::ComboBox::from_id_salt("stream_refresh")
        .width(if stats.is_some() { 86.0 } else { 180.0 })
        .selected_text(current)
        .show_ui(ui, |ui| {
            if ui.selectable_label(form.adaptive_fps, "动态帧率").clicked() {
                form.adaptive_fps = true;
            }
            ui.weak("跟随本机屏幕，最高 144 FPS");
            if stats.is_some_and(|s| !s.refresh_supported) {
                ui.weak("旧版主机不支持网络调帧");
            } else {
                ui.weak("静止时减少传输，网络拥塞时自动降帧");
            }
            ui.separator();
            ui.weak("手动帧率上限");
            for fps in [30u16, 60, 90, 120, 144] {
                let selected = !form.adaptive_fps && form.target_fps == fps;
                if ui.selectable_label(selected, format!("{fps} FPS")).clicked() {
                    form.target_fps = fps;
                    form.adaptive_fps = false;
                }
            }
        });
    previous != (form.adaptive_fps, form.target_fps)
}

#[allow(clippy::too_many_arguments)]
fn render_floating_hud(
    ctx: &egui::Context,
    st: &mut UiViewState<'_>,
    act: &mut UiActions,
    host_name: &str,
    transport_str: &str,
    screen_width: u32,
    screen_height: u32,
    active_codec: VideoCodec,
    available_codecs: &[VideoCodec],
    monitors: &[prism_proto::MonitorInfo],
    display: &DisplayControl,
    audio_available: bool,
) {
    if st.form.show_hud && !st.hud_auto_collapsed {
        let hud_area = egui::Area::new(egui::Id::new("prism_floating_hud"))
            .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 10.0))
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgba_unmultiplied(24, 26, 32, 242))
                    .stroke(Stroke::new(
                        1.0_f32,
                        Color32::from_rgba_unmultiplied(68, 74, 90, 140),
                    ))
                    .rounding(egui::Rounding::same(20.0))
                    .inner_margin(Margin::symmetric(14.0, 6.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;

                            // Compact UU-style live status: green dot + host name + RTT/FPS
                            let (dot_rect, _) =
                                ui.allocate_exact_size(Vec2::new(10.0, 16.0), egui::Sense::hover());
                            theme::paint_status_dot(ui.painter(), dot_rect.center(), true);
                            ui.label(
                                RichText::new(host_name)
                                    .size(13.0)
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                            );
                            let rtt_color = if st.stats.rtt_ms <= 25.0 {
                                theme::ACCENT_EMERALD
                            } else if st.stats.rtt_ms <= 70.0 {
                                theme::ACCENT_AMBER
                            } else {
                                theme::ACCENT_RED
                            };
                            ui.label(
                                RichText::new(format!(
                                    "{:.0}ms · {:.0}fps",
                                    st.stats.rtt_ms, st.stats.present_fps
                                ))
                                .size(11.5)
                                .monospace()
                                .color(rtt_color),
                            );

                            ui.separator();

                            // UU-style simplified Quality & Display menu (3 human presets + FPS + Scale)
                            ui.menu_button("画质", |ui| {
                                ui.set_min_width(210.0);
                                ui.label(
                                    RichText::new("画面模式")
                                        .size(11.5)
                                        .color(theme::TEXT_SECONDARY),
                                );
                                let pick_444 = available_codecs
                                    .iter()
                                    .copied()
                                    .find(|c| matches!(c, VideoCodec::Hevc444 | VideoCodec::H264_444));

                                if available_codecs.contains(&VideoCodec::HevcHardware) {
                                    let sel = st.form.codec == VideoCodec::HevcHardware;
                                    if ui
                                        .selectable_label(sel, "流畅高刷（推荐 · 硬件低延迟）")
                                        .clicked()
                                    {
                                        st.form.codec = VideoCodec::HevcHardware;
                                        act.remember_codec = true;
                                        act.apply_stream = true;
                                    }
                                }
                                if let Some(c444) = pick_444 {
                                    let sel = matches!(
                                        st.form.codec,
                                        VideoCodec::Hevc444 | VideoCodec::H264_444
                                    );
                                    if ui
                                        .selectable_label(sel, "清晰原画（4:4:4 · 彩色小字锐利）")
                                        .clicked()
                                    {
                                        st.form.codec = c444;
                                        act.remember_codec = true;
                                        act.apply_stream = true;
                                    }
                                }
                                if available_codecs.contains(&VideoCodec::LosslessRgbTile) {
                                    let sel = st.form.codec == VideoCodec::LosslessRgbTile;
                                    if ui
                                        .selectable_label(sel, "无损原色（100% RGB）")
                                        .clicked()
                                    {
                                        st.form.codec = VideoCodec::LosslessRgbTile;
                                        act.remember_codec = true;
                                        act.apply_stream = true;
                                    }
                                }

                                ui.separator();
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("帧率")
                                            .size(12.0)
                                            .color(theme::TEXT_SECONDARY),
                                    );
                                    if refresh_picker(ui, st.form, Some(st.stats)) {
                                        act.apply_stream = true;
                                    }
                                });

                                ui.separator();
                                render_display_menu(ui, act, st.form.view.mode, display);

                                // Tuck all developer telemetry & advanced tuning inside a collapsed section
                                ui.separator();
                                ui.collapsing("详细统计与高级", |ui| {
                                    let actual_w = if st.stats.frame_width > 0 {
                                        st.stats.frame_width
                                    } else {
                                        screen_width
                                    };
                                    let actual_h = if st.stats.frame_height > 0 {
                                        st.stats.frame_height
                                    } else {
                                        screen_height
                                    };
                                    ui.label(format!("{actual_w}×{actual_h} · {transport_str}"));
                                    if !st.stats.pixel_format.is_empty() {
                                        ui.weak(format!(
                                            "{} · {}",
                                            st.stats.pixel_format, st.stats.color_range
                                        ));
                                    }
                                    ui.weak(format!(
                                        "编码 {} · {:.1} Mbps",
                                        active_codec.display_name(),
                                        st.stats.bitrate_kbps as f32 / 1000.0
                                    ));
                                    ui.weak(format!(
                                        "主机 {:.0} · 解码 {:.0} · 显示 {:.0} FPS",
                                        st.stats.host_fps,
                                        st.stats.decode_fps,
                                        st.stats.present_fps
                                    ));
                                    if let Some(s) = st.stats.input_response {
                                        ui.weak(format!(
                                            "响应估计 P50 {:.0} / P95 {:.0} ms",
                                            s.median_ms, s.p95_ms
                                        ));
                                    }
                                    if let Some(ms) = st.stats.decode_to_present_ms {
                                        ui.weak(format!("解码至显示 {ms:.1} ms"));
                                    }
                                    if active_codec != VideoCodec::LosslessRgbTile {
                                        if ui
                                            .add(
                                                egui::Slider::new(&mut st.form.bitrate_mbps, 4..=150)
                                                    .text("码率")
                                                    .suffix(" M"),
                                            )
                                            .drag_stopped()
                                        {
                                            act.apply_stream = true;
                                        }
                                    }
                                    if ui.button("刷新关键帧").clicked() {
                                        act.keyframe = true;
                                        ui.close_menu();
                                    }
                                });
                            });

                            // Clean Control & Monitor menu
                            ui.menu_button("操作", |ui| {
                                if monitors.len() > 1 {
                                    ui.label(
                                        RichText::new("切换屏幕")
                                            .size(11.5)
                                            .color(theme::TEXT_SECONDARY),
                                    );
                                    for m in monitors {
                                        if ui
                                            .selectable_value(
                                                &mut st.form.selected_monitor,
                                                m.index,
                                                &m.name,
                                            )
                                            .changed()
                                        {
                                            act.switch_monitor = Some(m.index);
                                            ui.close_menu();
                                        }
                                    }
                                    ui.separator();
                                }
                                if ui.button("显示桌面 (Win + D)").clicked() {
                                    act.combo = Some(1);
                                    ui.close_menu();
                                }
                                if ui.button("切换窗口 (Alt + Tab)").clicked() {
                                    act.combo = Some(2);
                                    ui.close_menu();
                                }
                                if ui.button("任务管理器").clicked() {
                                    act.combo = Some(3);
                                    ui.close_menu();
                                }
                                if ui.button("锁定远端屏幕").clicked() {
                                    act.combo = Some(6);
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui
                                    .checkbox(&mut st.form.relative_mouse, "游戏鼠标模式")
                                    .changed()
                                {
                                    act.toggle_rel = Some(st.form.relative_mouse);
                                }
                                ui.checkbox(
                                    &mut st.form.hide_local_cursor,
                                    "隐藏本地光标 (F7)",
                                );
                                ui.checkbox(&mut st.form.swap_cmd_ctrl, "Mac 键位 (Cmd ↔ Ctrl)");
                                if ui
                                    .checkbox(&mut st.form.privacy_screen, "防窥黑屏")
                                    .changed()
                                {
                                    act.set_privacy = Some(st.form.privacy_screen);
                                }
                            });

                            if ui
                                .button(if *st.show_file_mgr { "文件 · 开" } else { "文件" })
                                .on_hover_text("双向文件传输")
                                .clicked()
                            {
                                *st.show_file_mgr = !*st.show_file_mgr;
                                if *st.show_file_mgr && st.remote_dir.path.is_empty() {
                                    act.list_dir = Some(String::new());
                                }
                            }

                            if audio_available {
                                let muted = *st.is_muted;
                                if theme::icon_pill_button(
                                    ui,
                                    Vec2::new(28.0, 26.0),
                                    if muted { "取消静音" } else { "静音" },
                                    move |p, r, c| icons::paint_speaker_icon(p, r, c, muted),
                                )
                                .clicked()
                                {
                                    *st.is_muted = !*st.is_muted;
                                    act.set_muted = Some(*st.is_muted);
                                }
                            }

                            let is_fs = st.form.fullscreen;
                            if theme::icon_pill_button(
                                ui,
                                Vec2::new(28.0, 26.0),
                                if is_fs { "退出全屏" } else { "全屏" },
                                move |p, r, c| icons::paint_fullscreen_icon(p, r, c, is_fs),
                            )
                            .clicked()
                            {
                                act.toggle_fs = true;
                            }

                            if ui.add(theme::danger_button("断开", Vec2::new(50.0, 26.0))).clicked() {
                                act.disconnect = true;
                            }
                        });
                    });
            });
        if hud_area.response.hovered() || hud_area.response.contains_pointer() {
            *st.hud_hovered_now = true;
        }
    } else {
        // Ultra-minimal Dynamic Island collapsed handle at top center (auto-expands on hover!)
        let pill = egui::Area::new(egui::Id::new("prism_hud_collapsed"))
            .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 4.0))
            .show(ctx, |ui| {
                let (rect, resp) =
                    ui.allocate_exact_size(Vec2::new(88.0, 14.0), egui::Sense::click());
                let fill = if resp.hovered() {
                    Color32::from_rgba_unmultiplied(59, 130, 246, 210)
                } else {
                    Color32::from_rgba_unmultiplied(15, 22, 36, 195)
                };
                ui.painter().rect_filled(rect, 7.0, fill);
                ui.painter().rect_stroke(
                    rect,
                    7.0,
                    Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(96, 130, 188, 120)),
                );
                let dot_c = Pos2::new(rect.left() + 14.0, rect.center().y);
                ui.painter().circle_filled(dot_c, 3.0, theme::ACCENT_EMERALD);
                ui.painter().text(
                    Pos2::new(rect.center().x + 5.0, rect.center().y),
                    Align2::CENTER_CENTER,
                    format!("{:.0}ms", st.stats.rtt_ms),
                    egui::FontId::proportional(10.0),
                    theme::TEXT_PRIMARY,
                );
                if resp.hovered() || resp.clicked() {
                    *st.hud_hovered_now = true;
                    st.form.show_hud = true;
                }
            });
        if pill.response.hovered() {
            *st.hud_hovered_now = true;
            st.form.show_hud = true;
        }
    }

    // Bidirectional File Manager & Transfer Progress Floating Drawer
    if *st.show_file_mgr {
        render_file_manager_window(ctx, st, act);
    }
}

fn render_display_menu(
    ui: &mut egui::Ui,
    act: &mut UiActions,
    view: ViewScaleMode,
    display: &DisplayControl,
) {
    ui.label("本地画面");
    for (mode, label) in [
        (ViewScaleMode::Fit, "完整显示"),
        (ViewScaleMode::Fill, "铺满窗口（裁切边缘）"),
        (ViewScaleMode::Pixel1To1, "物理像素 1:1  (F8)"),
    ] {
        if ui.selectable_label(view == mode, label).clicked() {
            act.view_mode = Some(mode);
            ui.close_menu();
        }
    }
    ui.horizontal(|ui| {
        if ui.button("缩小").clicked() {
            act.zoom_factor = Some(0.8);
        }
        if ui.button("放大").clicked() {
            act.zoom_factor = Some(1.25);
        }
        if let ViewScaleMode::Zoom(factor) = view {
            ui.label(format!("{}%", (factor * 100.0).round() as u32));
        }
    });
    #[cfg(target_os = "macos")]
    ui.weak("也可用触控板捏合缩放");
    ui.separator();
    match display {
        DisplayControl::Loading => {
            ui.weak("正在读取主机显示模式…");
            return;
        }
        DisplayControl::Ready(options) if options.supported.is_empty() => {
            ui.weak("本次连接仅支持本地缩放");
            return;
        }
        DisplayControl::Ready(options) => {
            ui.label("主机分辨率");
            if ui.button("按本机屏幕比例匹配").clicked() {
                act.fit_client_res = true;
                ui.close_menu();
            }
            egui::ScrollArea::vertical()
                .max_height(175.0)
                .show(ui, |ui| {
                    for &mode in &options.supported {
                        let label =
                            format!("{}×{} · {} Hz", mode.width, mode.height, mode.refresh_hz);
                        if ui
                            .selectable_label(options.current == Some(mode), label)
                            .clicked()
                        {
                            act.set_res = Some((mode.width, mode.height, mode.refresh_hz));
                            ui.close_menu();
                        }
                    }
                });
        }
        DisplayControl::Legacy => {
            ui.weak("旧版主机 · 手动选择分辨率");
            for (width, height, hz) in [
                (2560, 1600, 60),
                (1920, 1200, 60),
                (2560, 1440, 120),
                (1920, 1080, 60),
            ] {
                if ui.button(format!("{width}×{height} · {hz} Hz")).clicked() {
                    act.set_res = Some((width, height, hz));
                    ui.close_menu();
                }
            }
        }
    }
    if ui.button("还原主机原分辨率").clicked() {
        act.set_res = Some((0, 0, 0));
        ui.close_menu();
    }
}

fn render_minimap(ctx: &egui::Context, sx: f32, sy: f32, sw: f32, sh: f32) {
    egui::Area::new(egui::Id::new("prism_1to1_minimap"))
        .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-16.0, -16.0))
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::none()
                .fill(Color32::from_rgba_unmultiplied(10, 14, 23, 210))
                .stroke(Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(59, 130, 246, 120),
                ))
                .rounding(egui::Rounding::same(10.0))
                .inner_margin(Margin::same(8.0))
                .show(ui, |ui| {
                    let map_size = Vec2::new(112.0, 66.0);
                    let (rect, _) = ui.allocate_exact_size(map_size, egui::Sense::hover());
                    ui.painter().rect_filled(
                        rect,
                        4.0,
                        Color32::from_rgba_unmultiplied(22, 29, 44, 230),
                    );
                    let vp_rect = Rect::from_min_size(
                        Pos2::new(
                            rect.left() + sx * rect.width(),
                            rect.top() + sy * rect.height(),
                        ),
                        Vec2::new((sw * rect.width()).max(6.0), (sh * rect.height()).max(6.0)),
                    );
                    ui.painter().rect_filled(
                        vp_rect,
                        3.0,
                        Color32::from_rgba_unmultiplied(59, 130, 246, 95),
                    );
                    ui.painter().rect_stroke(
                        vp_rect,
                        3.0,
                        Stroke::new(1.5_f32, theme::ACCENT_CYAN),
                    );
                    ui.label(
                        RichText::new("移至画面边缘平移")
                            .size(9.5)
                            .color(theme::TEXT_SECONDARY),
                    );
                });
        });
}

fn render_file_drop_overlay(ctx: &egui::Context, file_name: &str) {
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new("prism_file_drop_overlay"))
        .fixed_pos(screen.min)
        .interactable(false)
        .show(ctx, |ui| {
            ui.painter().rect_filled(
                screen,
                0.0,
                Color32::from_rgba_unmultiplied(8, 12, 22, 165),
            );
            let card_rect = Rect::from_center_size(screen.center(), Vec2::new(360.0, 128.0));
            ui.painter().rect_filled(
                card_rect,
                16.0,
                Color32::from_rgba_unmultiplied(15, 23, 40, 245),
            );
            ui.painter().rect_stroke(
                card_rect,
                16.0,
                Stroke::new(2.0_f32, theme::ACCENT_CYAN),
            );
            ui.painter().text(
                Pos2::new(card_rect.center().x, card_rect.center().y - 16.0),
                Align2::CENTER_CENTER,
                "松开鼠标即可发送到远端桌面",
                egui::FontId::proportional(16.0),
                theme::TEXT_PRIMARY,
            );
            ui.painter().text(
                Pos2::new(card_rect.center().x, card_rect.center().y + 16.0),
                Align2::CENTER_CENTER,
                file_name,
                egui::FontId::proportional(12.5),
                theme::ACCENT_CYAN,
            );
        });
}

fn render_connecting_overlay(ctx: &egui::Context, status_msg: &str, act: &mut UiActions) {
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new("prism_connecting_overlay"))
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            ui.painter().rect_filled(
                screen,
                0.0,
                Color32::from_rgba_unmultiplied(6, 9, 16, 175),
            );
            let _ = ui.allocate_exact_size(screen.size(), egui::Sense::hover());
        });
    egui::Area::new(egui::Id::new("prism_connecting_card"))
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            egui::Frame::none()
                .fill(Color32::from_rgba_unmultiplied(15, 20, 32, 248))
                .stroke(Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(59, 130, 246, 120),
                ))
                .rounding(egui::Rounding::same(16.0))
                .inner_margin(Margin::symmetric(28.0, 22.0))
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.spinner();
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new("正在建立加密远控会话")
                                .size(15.5)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(status_msg)
                                .size(12.0)
                                .color(theme::TEXT_SECONDARY),
                        );
                        ui.add_space(12.0);
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("取消连接")
                                        .size(12.5)
                                        .color(theme::TEXT_PRIMARY),
                                )
                                .min_size(Vec2::new(110.0, 30.0)),
                            )
                            .clicked()
                        {
                            act.disconnect = true;
                        }
                    });
                });
        });
}

fn render_file_manager_window(
    ctx: &egui::Context,
    st: &mut UiViewState<'_>,
    act: &mut UiActions,
) {
    let mut open = *st.show_file_mgr;
    egui::Window::new("双向文件传输")
        .open(&mut open)
        .default_width(540.0)
        .default_height(420.0)
        .resizable(true)
        .collapsible(false)
        .frame(
            egui::Frame::none()
                .fill(Color32::from_rgba_unmultiplied(13, 17, 27, 246))
                .stroke(Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(88, 122, 180, 120),
                ))
                .rounding(egui::Rounding::same(16.0))
                .inner_margin(Margin::same(16.0)),
        )
        .show(ctx, |ui| {
            // Top path navigation bar
            ui.horizontal(|ui| {
                if let Some(ref parent) = st.remote_dir.parent_path {
                    if ui
                        .add(theme::ghost_button("上级", Vec2::new(54.0, 28.0)))
                        .clicked()
                    {
                        act.list_dir = Some(parent.clone());
                    }
                }
                if ui
                    .add(theme::ghost_button("桌面", Vec2::new(54.0, 28.0)))
                    .clicked()
                {
                    act.list_dir = Some(String::new());
                }
                if ui
                    .add(theme::ghost_button("主目录", Vec2::new(62.0, 28.0)))
                    .clicked()
                {
                    act.list_dir = Some("~".to_string());
                }
                if ui
                    .add(theme::ghost_button("刷新", Vec2::new(54.0, 28.0)))
                    .clicked()
                {
                    act.list_dir = Some(st.remote_dir.path.clone());
                }
            });

            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    RichText::new(if st.remote_dir.path.is_empty() {
                        "正在加载主机目录..."
                    } else {
                        &st.remote_dir.path
                    })
                    .size(11.5)
                    .monospace()
                    .color(theme::TEXT_SECONDARY),
                )
                .truncate(),
            );

            // Live Transfer Progress Bar
            if let Some(tr) = st.file_transfer {
                ui.add_space(8.0);
                theme::recessed_tile_frame().show(ui, |ui| {
                    let dir_label = if tr.is_upload { "上传至主机" } else { "下载到本机" };
                    let frac = if tr.finished {
                        1.0
                    } else if tr.total_bytes > 0 {
                        (tr.bytes_done as f32 / tr.total_bytes as f32).clamp(0.08, 0.96)
                    } else {
                        0.35
                    };
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("{dir_label} · {}", tr.file_name))
                                .size(12.5)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let status = if tr.finished {
                                format!(
                                    "完成 · {:.2} MB ({:.1} MB/s)",
                                    tr.total_bytes as f64 / (1024.0 * 1024.0),
                                    tr.speed_mbps
                                )
                            } else {
                                format!(
                                    "传输中 · {:.2} MB",
                                    tr.total_bytes as f64 / (1024.0 * 1024.0)
                                )
                            };
                            ui.label(
                                RichText::new(status)
                                    .size(11.5)
                                    .color(if tr.finished {
                                        theme::ACCENT_EMERALD
                                    } else {
                                        theme::ACCENT_CYAN
                                    }),
                            );
                        });
                    });
                    ui.add_space(6.0);
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_height(6.0)
                            .animate(!tr.finished),
                    );
                });
            }

            if let Some(ref err) = st.remote_dir.error {
                ui.add_space(6.0);
                render_error_banner(ui, err);
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            egui::ScrollArea::vertical()
                .max_height(250.0)
                .show(ui, |ui| {
                    if st.remote_dir.loading {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new("正在读取主机目录...").color(theme::TEXT_SECONDARY));
                        });
                    } else if st.remote_dir.entries.is_empty() {
                        ui.label(
                            RichText::new("当前目录为空")
                                .size(12.5)
                                .color(theme::TEXT_MUTED),
                        );
                    } else {
                        for entry in &st.remote_dir.entries {
                            ui.horizontal(|ui| {
                                if entry.is_dir {
                                    theme::pill_badge(
                                        ui,
                                        "目录",
                                        theme::ACCENT_CYAN,
                                        Color32::from_rgba_unmultiplied(14, 48, 72, 210),
                                    );
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new(&entry.name)
                                                    .size(13.0)
                                                    .color(theme::TEXT_PRIMARY),
                                            )
                                            .frame(false),
                                        )
                                        .clicked()
                                    {
                                        act.list_dir = Some(entry.full_path.clone());
                                    }
                                } else {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&entry.name)
                                                .size(13.0)
                                                .color(theme::TEXT_PRIMARY),
                                        )
                                        .truncate(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(theme::ghost_button(
                                                    "下载",
                                                    Vec2::new(54.0, 24.0),
                                                ))
                                                .clicked()
                                            {
                                                act.download_file = Some(entry.full_path.clone());
                                            }
                                            ui.label(
                                                RichText::new(format_file_size(entry.size_bytes))
                                                    .size(11.5)
                                                    .monospace()
                                                    .color(theme::TEXT_MUTED),
                                            );
                                        },
                                    );
                                }
                            });
                            ui.add_space(3.0);
                        }
                    }
                });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ui.label(
                RichText::new("上传文件：直接将本机文件拖入远程桌面窗口，即可极速上传至主机桌面；下载文件默认保存在本机 Downloads/PrismDesk")
                    .size(11.5)
                    .color(theme::TEXT_MUTED),
            );
        });
    *st.show_file_mgr = open;
}

fn format_file_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn render_main_shell(ctx: &egui::Context, st: &mut UiViewState<'_>, act: &mut UiActions) {
    // === Left Sidebar Navigation Rail (UU Remote clean narrow rail) ===
    egui::SidePanel::left("prism_sidebar")
        .resizable(false)
        .exact_width(188.0)
        .frame(
            egui::Frame::none()
                .fill(theme::BG_SIDEBAR)
                .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                .inner_margin(Margin::symmetric(12.0, 18.0)),
        )
        .show(ctx, |ui| {
            // Minimal Brand Header
            ui.horizontal(|ui| {
                let (logo_rect, _) =
                    ui.allocate_exact_size(Vec2::new(28.0, 28.0), egui::Sense::hover());
                icons::paint_prism_logo(ui.painter(), logo_rect);
                ui.add_space(4.0);
                ui.label(
                    RichText::new("PrismDesk")
                        .size(16.5)
                        .strong()
                        .color(Color32::WHITE),
                );
            });

            ui.add_space(22.0);

            if theme::nav_item_vector(
                ui,
                "远程控制",
                *st.active_tab == NavTab::Devices,
                icons::paint_monitor_icon,
            )
            .clicked()
            {
                *st.active_tab = NavTab::Devices;
            }
            ui.add_space(4.0);
            if theme::nav_item_vector(
                ui,
                "本机被控",
                *st.active_tab == NavTab::Host,
                icons::paint_broadcast_icon,
            )
            .clicked()
            {
                *st.active_tab = NavTab::Host;
            }
            ui.add_space(4.0);
            if theme::nav_item_vector(
                ui,
                "偏好设置",
                *st.active_tab == NavTab::Settings,
                icons::paint_sliders_icon,
            )
            .clicked()
            {
                *st.active_tab = NavTab::Settings;
            }

            // Minimal Bottom Host Status Pill
            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                egui::Frame::none()
                    .fill(theme::BG_CARD)
                    .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                    .rounding(egui::Rounding::same(10.0))
                    .inner_margin(Margin::symmetric(10.0, 9.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let online = st.host_mgr.running;
                        let (txt, col) = if online {
                            ("本机可被远控", theme::ACCENT_EMERALD)
                        } else {
                            ("被控未开启", theme::TEXT_MUTED)
                        };
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(
                                Vec2::new(10.0, 14.0),
                                egui::Sense::hover(),
                            );
                            theme::paint_status_dot(ui.painter(), r.center(), online);
                            ui.label(RichText::new(txt).size(12.0).strong().color(col));
                        });
                    });
            });
        });

    // === Main Content Area with atmospheric aurora glow ===
    egui::CentralPanel::default()
        .frame(egui::Frame::none().fill(theme::BG_CANVAS))
        .show(ctx, |ui| {
            theme::paint_canvas_ambient_bg(ui.painter(), ui.max_rect());
            egui::Frame::none()
                .inner_margin(Margin::symmetric(30.0, 26.0))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| match *st.active_tab {
                        NavTab::Devices => render_devices_tab(ui, st, act),
                        NavTab::Host => render_host_tab(ui, st, act),
                        NavTab::Settings => render_settings_tab(ui, st, act),
                    });
                });
        });
}

fn render_devices_tab(ui: &mut egui::Ui, st: &mut UiViewState<'_>, act: &mut UiActions) {
    // Top Header Bar (UU Remote clean header)
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("我的设备")
                .size(22.0)
                .strong()
                .color(Color32::WHITE),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if theme::gradient_cta_button(ui, "+ 添加设备", Vec2::new(108.0, 34.0), false, true)
                .clicked()
            {
                *st.show_add_device = !*st.show_add_device;
                *st.show_pairing_import = false;
            }
            ui.add_space(6.0);
            if ui
                .add(theme::ghost_button("导入配对码", Vec2::new(104.0, 36.0)))
                .clicked()
            {
                *st.show_pairing_import = !*st.show_pairing_import;
                *st.show_add_device = false;
            }
        });
    });

    ui.add_space(18.0);

    // Connecting / Reconnecting / Error status banner
    if let ConnectionState::Connecting(ref msg) = st.conn_state {
        egui::Frame::none()
            .fill(Color32::from_rgba_unmultiplied(19, 34, 62, 235))
            .stroke(Stroke::new(1.0_f32, theme::ACCENT_BLUE))
            .rounding(egui::Rounding::same(14.0))
            .inner_margin(Margin::symmetric(18.0, 12.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(msg)
                            .size(13.5)
                            .strong()
                            .color(Color32::from_rgb(196, 224, 255)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(theme::ghost_button("取消", Vec2::new(64.0, 28.0))).clicked() {
                            act.disconnect = true;
                        }
                    });
                });
            });
        ui.add_space(14.0);
    } else if let Some(attempt) = st.reconnecting_attempt {
        egui::Frame::none()
            .fill(Color32::from_rgba_unmultiplied(48, 34, 15, 235))
            .stroke(Stroke::new(1.0_f32, theme::ACCENT_AMBER))
            .rounding(egui::Rounding::same(14.0))
            .inner_margin(Margin::symmetric(18.0, 12.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(format!("网络波动，正在自动无感重连 ({attempt}/5)..."))
                            .size(13.5)
                            .strong()
                            .color(Color32::from_rgb(253, 224, 150)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(theme::ghost_button("停止重连", Vec2::new(82.0, 28.0)))
                            .clicked()
                        {
                            act.cancel_reconnect = true;
                        }
                    });
                });
            });
        ui.add_space(14.0);
    } else if let Some(ref err) = st.form.error_banner {
        render_error_banner(ui, err);
        ui.add_space(14.0);
    } else if let ConnectionState::Error(ref err) = st.conn_state {
        render_error_banner(ui, &format!("连接失败: {err}"));
        ui.add_space(14.0);
    }

    // One-click Pairing Code Import Drawer
    if *st.show_pairing_import {
        theme::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("粘贴主机生成的配对口令 (PRISM1:...)")
                    .size(14.5)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(st.pairing_import_input)
                        .hint_text("PRISM1:eyJuIjoi...")
                        .desired_width(ui.available_width() - 128.0),
                );
                if ui
                    .add(theme::emerald_button("导入设备", Vec2::new(112.0, 34.0)))
                    .clicked()
                {
                    if let Some(dev) = decode_pairing_code(st.pairing_import_input) {
                        act.import_device = Some(dev);
                        st.pairing_import_input.clear();
                        *st.show_pairing_import = false;
                        act.toast_msg = Some("配对码导入成功，已添加为双线竞速卡片！".into());
                    } else {
                        st.form.error_banner =
                            Some("配对码格式无效，请从 Windows 端重新复制。".into());
                    }
                }
            });
        });
        ui.add_space(16.0);
    }

    // Device Cards Grid — UU-Remote Pro Two-Part Poster Cards with Live Desktop Screenshots
    if st.saved_devices.is_empty() && !*st.show_add_device {
        theme::card_frame().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(34.0);
                let (icon_rect, _) =
                    ui.allocate_exact_size(Vec2::new(42.0, 42.0), egui::Sense::hover());
                icons::paint_monitor_icon(ui.painter(), icon_rect, theme::ACCENT_CYAN);
                ui.add_space(12.0);
                ui.label(
                    RichText::new("还没有已保存的远程主机")
                        .size(17.5)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("点击右上角「导入配对码」或「+ 添加设备」快速绑定你的 Windows 主机")
                        .size(13.0)
                        .color(theme::TEXT_SECONDARY),
                );
                ui.add_space(18.0);
                if theme::gradient_cta_button(
                    ui,
                    "+ 添加第一台主机",
                    Vec2::new(172.0, 40.0),
                    false,
                    true,
                )
                .clicked()
                {
                    *st.show_add_device = true;
                }
                ui.add_space(30.0);
            });
        });
    } else if !st.saved_devices.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(20.0, 20.0);
            for (idx, dev) in st.saved_devices.iter().enumerate() {
                render_poster_device_card(ui, idx, dev, st, act);
            }
        });
    }

    // Collapsible Add / Edit Device Panel
    if *st.show_add_device {
        ui.add_space(20.0);
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("添加 / 编辑远程主机")
                        .size(16.5)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(theme::ghost_button("收起", Vec2::new(56.0, 28.0)))
                        .clicked()
                    {
                        *st.show_add_device = false;
                    }
                });
            });
            ui.add_space(4.0);
            ui.separator();
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.selectable_value(
                    &mut st.form.mode,
                    ConnectMode::DirectIp,
                    "直连 (Tailscale / 局域网)",
                );
                ui.selectable_value(&mut st.form.mode, ConnectMode::PublicPeerId, "公网信令 ID");
            });
            ui.add_space(8.0);

            egui::Grid::new("add_device_grid")
                .num_columns(2)
                .spacing([16.0, 12.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("设备名称").color(theme::TEXT_SECONDARY));
                    ui.add(
                        egui::TextEdit::singleline(&mut st.form.device_nickname)
                            .desired_width(320.0),
                    );
                    ui.end_row();

                    match st.form.mode {
                        ConnectMode::DirectIp => {
                            ui.label(RichText::new("主连接地址").color(theme::TEXT_SECONDARY));
                            ui.add(
                                egui::TextEdit::singleline(&mut st.form.direct_addr)
                                    .hint_text("例如 100.x.y.z:19445")
                                    .desired_width(320.0),
                            );
                            ui.end_row();

                            ui.label(
                                RichText::new("备用直连地址 (可选)").color(theme::TEXT_SECONDARY),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut st.form.backup_addr)
                                    .hint_text("例如局域网 10.x.y.z:19445（自动竞速）")
                                    .desired_width(320.0),
                            );
                            ui.end_row();
                        }
                        ConnectMode::PublicPeerId => {
                            ui.label(RichText::new("信令服务器").color(theme::TEXT_SECONDARY));
                            ui.add(
                                egui::TextEdit::singleline(&mut st.form.server_addr)
                                    .desired_width(320.0),
                            );
                            ui.end_row();
                            ui.label(RichText::new("9 位设备 ID").color(theme::TEXT_SECONDARY));
                            ui.add(
                                egui::TextEdit::singleline(&mut st.form.peer_id)
                                    .desired_width(320.0),
                            );
                            ui.end_row();
                        }
                    }

                    ui.label(RichText::new("连接密码").color(theme::TEXT_SECONDARY));
                    ui.add(
                        egui::TextEdit::singleline(&mut st.form.password)
                            .password(true)
                            .desired_width(320.0),
                    );
                    ui.end_row();

                    ui.label(RichText::new("默认画质").color(theme::TEXT_SECONDARY));
                    egui::ComboBox::from_id_salt("add_codec")
                        .width(220.0)
                        .selected_text(st.form.codec.display_name())
                        .show_ui(ui, |ui| {
                            for c in [
                                VideoCodec::HevcHardware,
                                VideoCodec::Hevc444,
                                VideoCodec::H264_444,
                                VideoCodec::LosslessRgbTile,
                            ] {
                                ui.selectable_value(&mut st.form.codec, c, c.display_name());
                            }
                        });
                    ui.end_row();

                    ui.label(RichText::new("串流帧率").color(theme::TEXT_SECONDARY));
                    refresh_picker(ui, st.form, None);
                    ui.end_row();
                });

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if theme::gradient_cta_button(
                    ui,
                    "保存并立即连接",
                    Vec2::new(158.0, 38.0),
                    true,
                    true,
                )
                .clicked()
                {
                    *st.show_add_device = false;
                    act.connect = true;
                }
                ui.add_space(6.0);
                if ui
                    .add(theme::ghost_button("仅保存卡片", Vec2::new(108.0, 38.0)))
                    .clicked()
                {
                    *st.show_add_device = false;
                    act.save_card_only = true;
                }
            });
        });
    }
}

/// UU-Remote Pro inspired two-part device poster card:
/// Top 144px live desktop screenshot (or rich atmospheric poster fallback) with vignette scrim,
/// glowing status pill & crisp vector edit/delete controls; bottom info + smooth gradient CTA.
fn render_poster_device_card(
    ui: &mut egui::Ui,
    idx: usize,
    dev: &SavedDevice,
    st: &UiViewState<'_>,
    act: &mut UiActions,
) {
    let probe = st.probe_snapshot.get(dev.direct_addr.trim());
    let online = probe.map(|p| p.online).unwrap_or(false);
    let thumb = st.device_thumbs.get(&dev.thumb_key());
    let card_w = 340.0;

    let card_resp = egui::Frame::none()
        .fill(theme::BG_CARD)
        .stroke(Stroke::new(
            1.0_f32,
            if online {
                Color32::from_rgba_unmultiplied(59, 130, 246, 85)
            } else {
                theme::BORDER_SUBTLE
            },
        ))
        .rounding(egui::Rounding::same(16.0))
        .inner_margin(Margin::ZERO)
        .show(ui, |ui| {
            ui.set_width(card_w);
            ui.spacing_mut().item_spacing.y = 0.0;

            // === Part 1: Top 144px Live Screenshot or Atmospheric Poster ===
            let (poster_rect, poster_resp) =
                ui.allocate_exact_size(Vec2::new(card_w, 144.0), egui::Sense::click());

            if let Some(tex) = thumb {
                // Aspect-fill UV crop so any 16:9 / 16:10 / ultrawide desktop fills cleanly without stretching
                let tex_size = tex.size_vec2();
                let tex_aspect = (tex_size.x / tex_size.y.max(1.0)).max(0.1);
                let rect_aspect = poster_rect.width() / poster_rect.height().max(1.0);
                let uv = if tex_aspect > rect_aspect {
                    let frac = rect_aspect / tex_aspect;
                    let pad = (1.0 - frac) * 0.5;
                    Rect::from_min_max(Pos2::new(pad, 0.0), Pos2::new(1.0 - pad, 1.0))
                } else {
                    let frac = tex_aspect / rect_aspect;
                    let pad = (1.0 - frac) * 0.5;
                    Rect::from_min_max(Pos2::new(0.0, pad), Pos2::new(1.0, 1.0 - pad))
                };
                let mut mesh = egui::Mesh::with_texture(tex.id());
                mesh.add_rect_with_uv(poster_rect, uv, Color32::WHITE);
                ui.painter().add(egui::Shape::mesh(mesh));
                theme::paint_poster_scrim(ui.painter(), poster_rect);
            } else {
                icons::paint_device_poster_art(ui.painter(), poster_rect, online);
            }

            // Clicking the poster directly also connects; right-click opens quick actions!
            let is_connecting = matches!(st.conn_state, ConnectionState::Connecting(_));
            if poster_resp.clicked() && !is_connecting {
                act.connect_card = Some(idx);
            }
            poster_resp.context_menu(|ui| {
                if ui.button("立即连接").clicked() && !is_connecting {
                    act.connect_card = Some(idx);
                    ui.close_menu();
                }
                if ui.button("编辑设备配置").clicked() {
                    act.edit_card = Some(idx);
                    ui.close_menu();
                }
                ui.separator();
                if ui.button(RichText::new("删除此卡片").color(theme::ACCENT_RED)).clicked() {
                    act.delete_card = Some(idx);
                    ui.close_menu();
                }
            });

            // Subtle bottom divider separating poster and body
            ui.painter().line_segment(
                [poster_rect.left_bottom(), poster_rect.right_bottom()],
                Stroke::new(1.0_f32, theme::BORDER_SUBTLE),
            );

            // Overlay: Top-Left Frosted Status Pill (color-coded: LAN green / Tailscale blue / IPv6 cyan)
            let status_pos = Pos2::new(poster_rect.left() + 12.0, poster_rect.top() + 12.0);
            let (status_text, status_col) = if let Some(p) = probe {
                if p.online {
                    let is_ts = p
                        .best_addr
                        .as_deref()
                        .map(|a| a.starts_with("100."))
                        .unwrap_or(false)
                        || p.via_label.contains("Tailscale");
                    let is_lan = p.via_label.contains("局域网") || p.via_label.contains("LAN");
                    let col = if is_lan {
                        theme::ACCENT_EMERALD
                    } else if is_ts {
                        theme::ACCENT_BLUE
                    } else {
                        theme::ACCENT_CYAN
                    };
                    (
                        format!("在线 · {:.0}ms · {}", p.rtt_ms.unwrap_or(0.0), p.via_label),
                        col,
                    )
                } else {
                    ("离线".to_string(), theme::TEXT_SECONDARY)
                }
            } else {
                ("探测中".to_string(), theme::TEXT_SECONDARY)
            };
            let galley = ui.painter().layout_no_wrap(
                status_text,
                egui::FontId::proportional(11.5),
                status_col,
            );
            let pill_rect =
                Rect::from_min_size(status_pos, Vec2::new(galley.size().x + 28.0, 23.0));
            ui.painter().rect_filled(
                pill_rect,
                11.5,
                Color32::from_rgba_unmultiplied(9, 13, 22, 215),
            );
            ui.painter().rect_stroke(
                pill_rect,
                11.5,
                Stroke::new(
                    1.0_f32,
                    if online {
                        Color32::from_rgba_unmultiplied(52, 211, 153, 90)
                    } else {
                        Color32::from_rgba_unmultiplied(148, 163, 184, 50)
                    },
                ),
            );
            theme::paint_status_dot(
                ui.painter(),
                Pos2::new(pill_rect.left() + 11.0, pill_rect.center().y),
                online,
            );
            ui.painter().galley(
                Pos2::new(
                    pill_rect.left() + 20.0,
                    pill_rect.center().y - galley.size().y * 0.5,
                ),
                galley,
                status_col,
            );

            // Clean UU-style poster: only keep minimal top-left status dot + top-right edit/delete
            let actions_rect = Rect::from_min_size(
                Pos2::new(poster_rect.right() - 68.0, poster_rect.top() + 11.0),
                Vec2::new(56.0, 26.0),
            );
            ui.allocate_new_ui(egui::UiBuilder::new().max_rect(actions_rect), |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if theme::icon_pill_button(
                        ui,
                        Vec2::new(25.0, 25.0),
                        "删除设备卡片",
                        icons::paint_close_icon,
                    )
                    .clicked()
                    {
                        act.delete_card = Some(idx);
                    }
                    if theme::icon_pill_button(
                        ui,
                        Vec2::new(25.0, 25.0),
                        "编辑设备配置",
                        icons::paint_edit_icon,
                    )
                    .clicked()
                    {
                        act.edit_card = Some(idx);
                    }
                });
            });

            // === Part 2: Ultra-Clean UU Remote Card Footer (Device Name + Enter Desktop CTA) ===
            egui::Frame::none()
                .inner_margin(Margin::symmetric(14.0, 12.0))
                .show(ui, |ui| {
                    let route_tip = if !dev.backup_addr.trim().is_empty() {
                        format!("主地址: {}\n备用地址: {}", dev.direct_addr, dev.backup_addr)
                    } else if dev.is_direct {
                        dev.direct_addr.clone()
                    } else {
                        format!("设备 ID: {}", dev.peer_id)
                    };
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&dev.name)
                                .size(15.5)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .on_hover_text(route_tip);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::gradient_cta_button(
                                ui,
                                "进入桌面",
                                Vec2::new(98.0, 34.0),
                                false,
                                !is_connecting,
                            )
                            .clicked()
                            {
                                act.connect_card = Some(idx);
                            }
                        });
                    });
                });
        });

    // Subtle hover elevation ring around entire card
    if card_resp.response.hovered() {
        ui.painter().rect_stroke(
            card_resp.response.rect,
            16.0,
            Stroke::new(1.2_f32, Color32::from_rgba_unmultiplied(96, 165, 250, 150)),
        );
    }
}

fn render_host_tab(ui: &mut egui::Ui, st: &mut UiViewState<'_>, act: &mut UiActions) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.label(
            RichText::new("本机被控端")
                .size(25.0)
                .strong()
                .color(Color32::WHITE),
        );
        ui.label(
            RichText::new("开启后可通过 Tailscale 或局域网，由 Mac / Windows 远程操控本机")
                .size(13.0)
                .color(theme::TEXT_SECONDARY),
        );
    });
    ui.add_space(18.0);

    if !cfg!(any(windows, target_os = "macos")) {
        theme::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("当前运行在 Linux 主控端模式")
                    .size(16.5)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.add_space(12.0);
            if theme::gradient_cta_button(
                ui,
                "前往「我的设备」开始连接",
                Vec2::new(220.0, 40.0),
                true,
                true,
            )
            .clicked()
            {
                *st.active_tab = NavTab::Devices;
            }
        });
        return;
    }

    if cfg!(target_os = "macos") {
        let (screen_ok, ax_ok) = crate::host_mgr::macos_permission_status();
        egui::Frame::none()
            .fill(if screen_ok && ax_ok {
                Color32::from_rgba_unmultiplied(12, 42, 32, 220)
            } else {
                Color32::from_rgba_unmultiplied(24, 32, 52, 235)
            })
            .stroke(Stroke::new(
                1.0_f32,
                if screen_ok && ax_ok {
                    Color32::from_rgba_unmultiplied(52, 211, 153, 95)
                } else {
                    Color32::from_rgba_unmultiplied(251, 191, 36, 110)
                },
            ))
            .rounding(egui::Rounding::same(14.0))
            .inner_margin(Margin::symmetric(16.0, 12.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("macOS 被控权限状态")
                            .size(13.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    if screen_ok {
                        theme::pill_badge(
                            ui,
                            "屏幕录制 · 已授权",
                            theme::ACCENT_EMERALD,
                            theme::ACCENT_EMERALD_BG,
                        );
                    } else {
                        theme::pill_badge(
                            ui,
                            "屏幕录制 · 未授权",
                            theme::ACCENT_AMBER,
                            Color32::from_rgba_unmultiplied(64, 44, 14, 220),
                        );
                    }
                    if ax_ok {
                        theme::pill_badge(
                            ui,
                            "辅助功能 · 已授权",
                            theme::ACCENT_EMERALD,
                            theme::ACCENT_EMERALD_BG,
                        );
                    } else {
                        theme::pill_badge(
                            ui,
                            "辅助功能 · 未授权",
                            theme::ACCENT_AMBER,
                            Color32::from_rgba_unmultiplied(64, 44, 14, 220),
                        );
                    }
                });
                if !screen_ok || !ax_ok {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("勾选 PrismDesk 后如仍显示未授权，点击右上角「停止服务」再「启动被控服务」或重启一次 PrismDesk 即刻生效。")
                            .size(11.5)
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if !screen_ok
                            && ui
                                .add(theme::emerald_button(
                                    "一键申请屏幕录制权限",
                                    Vec2::new(168.0, 32.0),
                                ))
                                .clicked()
                        {
                            crate::host_mgr::request_macos_screen_permission();
                            act.toast_msg =
                                Some("已打开「屏幕录制」设置，勾选 PrismDesk 即可共享 Mac 桌面！".into());
                        }
                        if !ax_ok
                            && ui
                                .add(theme::ghost_button(
                                    "打开辅助功能设置 (允许鼠键控制)",
                                    Vec2::new(210.0, 32.0),
                                ))
                                .clicked()
                        {
                            crate::host_mgr::open_macos_accessibility_settings();
                            act.toast_msg =
                                Some("已打开「辅助功能」设置，添加并勾选 PrismDesk 即可远程操控！".into());
                        }
                    });
                }
            });
        ui.add_space(14.0);
    }

    // Hero Host Status & Recessed Identity Tiles Card
    theme::card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            let online = st.host_mgr.running;
            let (dot_r, _) = ui.allocate_exact_size(Vec2::new(14.0, 18.0), egui::Sense::hover());
            theme::paint_status_dot(ui.painter(), dot_r.center(), online);

            ui.label(
                RichText::new(if online {
                    "被控服务运行中"
                } else {
                    "被控服务已停止"
                })
                .size(16.0)
                .strong()
                .color(if online {
                    theme::ACCENT_EMERALD
                } else {
                    theme::TEXT_SECONDARY
                }),
            );
            theme::pill_badge(
                ui,
                &format!("UDP {}", st.host_cfg.bind_port),
                theme::TEXT_SECONDARY,
                theme::BG_CARD_ELEVATED,
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if online {
                    if ui
                        .add(theme::danger_button("停止服务", Vec2::new(98.0, 34.0)))
                        .clicked()
                    {
                        act.stop_host = true;
                    }
                } else if ui
                    .add(theme::emerald_button("启动被控服务", Vec2::new(128.0, 34.0)))
                    .clicked()
                {
                    act.start_host = true;
                }
            });
        });

        ui.add_space(16.0);

        // Two sleek side-by-side recessed dark-glass identity tiles (UU-Remote / Linear Pro style)
        let id_display = format_peer_id(st.host_cfg.peer_id);
        let tile_w = ((ui.available_width() - 14.0) * 0.5).max(220.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(14.0, 14.0);

            // Tile 1: Device ID
            theme::recessed_tile_frame().show(ui, |ui| {
                ui.set_width(tile_w - 32.0);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui.label(
                            RichText::new("本机设备 ID")
                                .size(11.5)
                                .color(theme::TEXT_MUTED),
                        );
                        ui.label(
                            RichText::new(&id_display)
                                .size(22.0)
                                .monospace()
                                .strong()
                                .color(theme::ACCENT_EMERALD),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::icon_pill_button(
                            ui,
                            Vec2::new(30.0, 30.0),
                            "复制设备 ID",
                            icons::paint_copy_icon,
                        )
                        .clicked()
                        {
                            ui.output_mut(|o| o.copied_text = id_display.clone());
                            act.toast_msg = Some("已复制设备 ID".into());
                        }
                    });
                });
            });

            // Tile 2: Fixed Password
            theme::recessed_tile_frame().show(ui, |ui| {
                ui.set_width(tile_w - 32.0);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui.label(
                            RichText::new("固定共享密码")
                                .size(11.5)
                                .color(theme::TEXT_MUTED),
                        );
                        let resp = ui.add_enabled(
                            !st.host_mgr.running,
                            egui::TextEdit::singleline(&mut st.host_cfg.password)
                                .font(egui::FontId::monospace(16.0))
                                .desired_width((tile_w - 92.0).max(120.0)),
                        );
                        if resp.changed() {
                            act.save_host_cfg = true;
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::icon_pill_button(
                            ui,
                            Vec2::new(30.0, 30.0),
                            "复制连接密码",
                            icons::paint_copy_icon,
                        )
                        .clicked()
                        {
                            ui.output_mut(|o| o.copied_text = st.host_cfg.password.clone());
                            act.toast_msg = Some("已复制连接密码".into());
                        }
                    });
                });
            });
        });

        ui.add_space(16.0);

        // One-Click Pairing Code Button (packages Tailscale + LAN + Password)
        let ts_ep = st
            .host_mgr
            .tailscale_ip
            .as_ref()
            .map(|ip| format!("{ip}:{}", st.host_cfg.bind_port))
            .unwrap_or_default();
        let lan_ep = st
            .host_mgr
            .lan_ips
            .first()
            .map(|ip| format!("{ip}:{}", st.host_cfg.bind_port))
            .unwrap_or_default();

        ui.horizontal(|ui| {
            if ui
                .add(theme::emerald_button(
                    "复制一键配对码（含 Tailscale + 局域网 + 密码）",
                    Vec2::new(330.0, 38.0),
                ))
                .clicked()
            {
                let host_name = std::env::var("COMPUTERNAME")
                    .or_else(|_| std::env::var("HOSTNAME"))
                    .unwrap_or_else(|_| {
                        if cfg!(target_os = "macos") {
                            "Mac 主机".into()
                        } else {
                            "Windows 主机".into()
                        }
                    });
                let primary = if !ts_ep.is_empty() { &ts_ep } else { &lan_ep };
                let backup = if !ts_ep.is_empty() && !lan_ep.is_empty() {
                    &lan_ep
                } else {
                    ""
                };
                let code = encode_pairing_code(
                    &host_name,
                    primary,
                    backup,
                    &st.host_cfg.password,
                    &id_display,
                );
                ui.output_mut(|o| o.copied_text = code);
                act.toast_msg =
                    Some("已复制一键配对码！在 Mac 端点击「导入配对码」粘贴即可秒连。".into());
            }
            ui.add_space(6.0);
            if ui
                .add(theme::ghost_button("刷新网络地址", Vec2::new(110.0, 38.0)))
                .clicked()
            {
                act.refresh_ips = true;
            }
        });

        ui.add_space(14.0);
        ui.horizontal_wrapped(|ui| {
            if !ts_ep.is_empty() {
                theme::pill_badge(
                    ui,
                    &format!("Tailscale · {ts_ep}"),
                    theme::ACCENT_EMERALD,
                    theme::ACCENT_EMERALD_BG,
                );
            }
            if !lan_ep.is_empty() {
                theme::pill_badge(
                    ui,
                    &format!("局域网 · {lan_ep}"),
                    Color32::from_rgb(147, 197, 253),
                    Color32::from_rgb(20, 34, 58),
                );
            }
        });
    });

    ui.add_space(16.0);

    // Host Behavior & Collapsible Logs Drawer
    theme::card_frame().show(ui, |ui| {
        ui.add_enabled_ui(!st.host_mgr.running, |ui| {
            if theme::setting_toggle_row(
                ui,
                "启动软件时自动开启被控服务",
                "配合开机自启可实现无人值守远程开机直连（关闭窗口自动驻留系统托盘）",
                &mut st.host_cfg.auto_start_host,
            )
            .changed()
            {
                act.save_host_cfg = true;
            }
        });

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            let label = if *st.show_host_logs {
                "收起运行日志"
            } else {
                "查看运行日志"
            };
            if ui
                .add(theme::ghost_button(label, Vec2::new(112.0, 30.0)))
                .clicked()
            {
                *st.show_host_logs = !*st.show_host_logs;
            }
        });

        if *st.show_host_logs {
            ui.add_space(10.0);
            egui::Frame::none()
                .fill(theme::BG_INPUT)
                .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                .rounding(egui::Rounding::same(10.0))
                .inner_margin(Margin::same(12.0))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("host_logs_drawer")
                        .max_height(155.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            let logs = st.host_mgr.logs.lock();
                            if logs.is_empty() {
                                ui.label(
                                    RichText::new("暂无日志。已就绪：RTX GPU 零拷贝硬编、WASAPI 音频与截图剪贴板同步。")
                                        .size(11.5)
                                        .color(theme::TEXT_MUTED),
                                );
                            } else {
                                for line in logs.iter() {
                                    ui.label(
                                        RichText::new(line)
                                            .monospace()
                                            .size(11.0)
                                            .color(theme::TEXT_SECONDARY),
                                    );
                                }
                            }
                        });
                });
        }
    });
}

fn render_settings_tab(ui: &mut egui::Ui, st: &mut UiViewState<'_>, act: &mut UiActions) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.label(
            RichText::new("偏好设置")
                .size(25.0)
                .strong()
                .color(Color32::WHITE),
        );
        ui.label(
            RichText::new("自定义默认画质参数、键鼠操控习惯与系统权限")
                .size(13.0)
                .color(theme::TEXT_SECONDARY),
        );
    });
    ui.add_space(18.0);

    // Card 1: Stream Quality
    theme::card_frame().show(ui, |ui| {
        ui.label(
            RichText::new("默认串流画质")
                .size(15.5)
                .strong()
                .color(Color32::WHITE),
        );
        ui.add_space(12.0);
        egui::Grid::new("settings_stream_grid")
            .num_columns(2)
            .spacing([22.0, 14.0])
            .show(ui, |ui| {
                ui.label(RichText::new("默认编码器").size(13.0).color(theme::TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("set_codec")
                    .width(230.0)
                    .selected_text(st.form.codec.display_name())
                    .show_ui(ui, |ui| {
                        for c in [
                            VideoCodec::HevcHardware,
                            VideoCodec::Hevc444,
                            VideoCodec::H264_444,
                            VideoCodec::LosslessRgbTile,
                        ] {
                            ui.selectable_value(&mut st.form.codec, c, c.display_name());
                        }
                    });
                ui.end_row();

                ui.label(RichText::new("码率上限").size(13.0).color(theme::TEXT_SECONDARY));
                ui.add(egui::Slider::new(&mut st.form.bitrate_mbps, 4..=150).suffix(" Mbps"));
                ui.end_row();

                ui.label(RichText::new("串流帧率").size(13.0).color(theme::TEXT_SECONDARY));
                let mut rate = if st.form.adaptive_fps { 0 } else { st.form.target_fps };
                if theme::segmented_u16(
                    ui,
                    &mut rate,
                    &[(0, "动态"), (30, "30"), (60, "60"), (90, "90"), (120, "120"), (144, "144")],
                ) {
                    st.form.adaptive_fps = rate == 0;
                    if rate != 0 {
                        st.form.target_fps = rate;
                    }
                }
                ui.end_row();
                ui.label("");
                ui.weak("动态模式跟随本机屏幕和网络状况，最高 144 FPS");
                ui.end_row();
            });
    });

    ui.add_space(16.0);

    // Card 2: Interaction & Smart Behavior (macOS pill toggle switches!)
    theme::card_frame().show(ui, |ui| {
        ui.label(
            RichText::new("操控与连接体验")
                .size(15.5)
                .strong()
                .color(Color32::WHITE),
        );
        ui.add_space(12.0);

        theme::setting_toggle_row(
            ui,
            "Mac 键位智能适配 (Command ↔ Ctrl)",
            "在 macOS 上使用 Command+C/V/A/Z 自动映射为 Windows Ctrl 快捷键",
            &mut st.form.swap_cmd_ctrl,
        );
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);

        theme::setting_toggle_row(
            ui,
            "网络抖动自动无感重连",
            "Wi-Fi 切换或短暂断网时自动重试最多 5 次，无需手动重新进入",
            &mut st.form.auto_reconnect,
        );
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);

        theme::setting_toggle_row(
            ui,
            "连接时自动适配本机屏幕分辨率",
            "从主机支持的分辨率中匹配本机屏幕比例，断开后还原。",
            &mut st.form.auto_fit_resolution,
        );
    });

    if cfg!(windows) {
        ui.add_space(16.0);
        theme::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("Windows 系统集成")
                    .size(15.5)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .add(theme::ghost_button(
                        "放行防火墙 (UDP 19444-19445)",
                        Vec2::new(220.0, 36.0),
                    ))
                    .clicked()
                {
                    act.open_firewall = true;
                }
                ui.add_space(6.0);
                if ui
                    .add(theme::ghost_button(
                        "安装开机高权限服务 (支持锁屏/UAC)",
                        Vec2::new(240.0, 36.0),
                    ))
                    .clicked()
                {
                    act.install_service = true;
                }
            });
        });
    }
}

fn render_error_banner(ui: &mut egui::Ui, msg: &str) {
    egui::Frame::none()
        .fill(Color32::from_rgba_unmultiplied(56, 18, 24, 235))
        .stroke(Stroke::new(1.0_f32, theme::ACCENT_RED))
        .rounding(egui::Rounding::same(12.0))
        .inner_margin(Margin::symmetric(16.0, 11.0))
        .show(ui, |ui| {
            ui.label(
                RichText::new(msg)
                    .size(13.0)
                    .color(Color32::from_rgb(254, 190, 190)),
            );
        });
}
