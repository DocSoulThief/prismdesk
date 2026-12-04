//! Modern UU-Remote-grade 3-tab desktop UI and floating top capsule HUD for PrismDesk v0.4.0.

use crate::devices::{decode_pairing_code, encode_pairing_code, DeviceProbeStatus, SavedDevice};
use crate::host_mgr::{HostServiceManager, HostUiConfig};
use crate::network::{ConnectionState, TelemetryStats};
use crate::theme;
use crate::{ConnectMode, NavTab, UiForm};
use egui::{Align2, Color32, Margin, RichText, Stroke, Vec2};
use prism_proto::{format_peer_id, VideoCodec};
use std::collections::HashMap;

#[derive(Default)]
pub struct UiActions {
    pub connect: bool,
    pub disconnect: bool,
    pub apply_stream: bool,
    pub keyframe: bool,
    pub toggle_rel: Option<bool>,
    pub toggle_fs: bool,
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
}

pub struct UiViewState<'a> {
    pub form: &'a mut UiForm,
    pub active_tab: &'a mut NavTab,
    pub show_add_device: &'a mut bool,
    pub show_pairing_import: &'a mut bool,
    pub show_host_logs: &'a mut bool,
    pub pairing_import_input: &'a mut String,
    pub saved_devices: &'a [SavedDevice],
    pub probe_snapshot: &'a HashMap<String, DeviceProbeStatus>,
    pub host_cfg: &'a mut HostUiConfig,
    pub host_mgr: &'a HostServiceManager,
    pub conn_state: &'a ConnectionState,
    pub stats: &'a TelemetryStats,
    pub toast: Option<&'a str>,
    pub is_muted: &'a mut bool,
    pub reconnecting_attempt: Option<u8>,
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
                *audio_available,
            );
        }
        _ => {
            render_main_shell(ctx, st, &mut act);
        }
    }

    // Bottom floating toast notification (works in both home shell and remote desktop)
    if let Some(msg) = st.toast {
        egui::Area::new(egui::Id::new("prism_toast"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -22.0))
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgba_unmultiplied(18, 24, 36, 242))
                    .stroke(Stroke::new(1.0_f32, theme::BORDER_ACCENT))
                    .rounding(egui::Rounding::same(10.0))
                    .inner_margin(Margin::symmetric(18.0, 9.0))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(msg)
                                .size(13.0)
                                .strong()
                                .color(Color32::from_rgb(125, 240, 180)),
                        );
                    });
            });
    }

    act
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
    audio_available: bool,
) {
    if st.form.show_hud {
        egui::Area::new(egui::Id::new("prism_floating_hud"))
            .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 10.0))
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgba_unmultiplied(14, 18, 28, 236))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(48, 60, 86)))
                    .rounding(egui::Rounding::same(16.0))
                    .inner_margin(Margin::symmetric(14.0, 7.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;

                            // Green dot + host name
                            ui.label(
                                RichText::new(format!("● {host_name}"))
                                    .size(13.0)
                                    .strong()
                                    .color(theme::ACCENT_EMERALD),
                            );

                            // Live telemetry compact badges
                            let rtt_color = if st.stats.rtt_ms <= 25.0 {
                                theme::ACCENT_EMERALD
                            } else if st.stats.rtt_ms <= 70.0 {
                                theme::ACCENT_AMBER
                            } else {
                                theme::ACCENT_RED
                            };
                            theme::pill_badge(
                                ui,
                                &format!("{:.0}ms", st.stats.rtt_ms),
                                rtt_color,
                                Color32::from_rgb(22, 30, 44),
                            );
                            theme::pill_badge(
                                ui,
                                &format!("{:.0} FPS", st.stats.decode_fps),
                                theme::TEXT_PRIMARY,
                                Color32::from_rgb(22, 30, 44),
                            );
                            theme::pill_badge(
                                ui,
                                &format!("{:.1}M · 编{:.1}ms", st.stats.bitrate_kbps as f32 / 1000.0, st.stats.encode_ms),
                                theme::TEXT_SECONDARY,
                                Color32::from_rgb(22, 30, 44),
                            );

                            ui.separator();

                            // Live FPS switcher
                            egui::ComboBox::from_id_salt("hud_fps")
                                .width(66.0)
                                .selected_text(format!("{}Hz", st.form.target_fps))
                                .show_ui(ui, |ui| {
                                    for fps in [30u16, 60, 120, 144] {
                                        if ui
                                            .selectable_value(
                                                &mut st.form.target_fps,
                                                fps,
                                                format!("{fps} FPS"),
                                            )
                                            .changed()
                                        {
                                            act.apply_stream = true;
                                        }
                                    }
                                });

                            // Quality / Codec / Bitrate popup menu
                            ui.menu_button("画质", |ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{screen_width}×{screen_height} · {transport_str}"
                                    ))
                                    .size(11.5)
                                    .color(theme::TEXT_SECONDARY),
                                );
                                ui.separator();
                                for &c in available_codecs {
                                    if ui
                                        .selectable_value(
                                            &mut st.form.codec,
                                            c,
                                            c.display_name(),
                                        )
                                        .changed()
                                    {
                                        act.apply_stream = true;
                                    }
                                }
                                if active_codec != VideoCodec::LosslessRgbTile {
                                    ui.separator();
                                    ui.label("码率上限 (Mbps)");
                                    if ui
                                        .add(
                                            egui::Slider::new(&mut st.form.bitrate_mbps, 4..=100)
                                                .suffix(" M"),
                                        )
                                        .drag_stopped()
                                    {
                                        act.apply_stream = true;
                                    }
                                }
                                ui.separator();
                                if ui.button("刷新关键帧 (IDR)").clicked() {
                                    act.keyframe = true;
                                    ui.close_menu();
                                }
                            });

                            // Display / Monitor / Resolution menu
                            ui.menu_button("显示", |ui| {
                                if monitors.len() > 1 {
                                    ui.label(
                                        RichText::new("切换显示器")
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
                                if ui.button("✨ 适配本机屏幕比例（无黑边铺满）").clicked() {
                                    act.fit_client_res = true;
                                    ui.close_menu();
                                }
                                if ui.button("还原主机原分辨率").clicked() {
                                    act.set_res = Some((0, 0, 0));
                                    ui.close_menu();
                                }
                                ui.separator();
                                for (label, w, h, hz) in [
                                    ("Mac 16:10 (2560×1600)", 2560, 1600, 60),
                                    ("Mac 16:10 (1920×1200)", 1920, 1200, 60),
                                    ("2K 高刷 (2560×1440)", 2560, 1440, 120),
                                    ("1080p 流畅 (1920×1080)", 1920, 1080, 60),
                                ] {
                                    if ui.button(label).clicked() {
                                        act.set_res = Some((w, h, hz));
                                        ui.close_menu();
                                    }
                                }
                            });

                            // Hotkeys & Control menu
                            ui.menu_button("操控", |ui| {
                                if ui.button("显示桌面 (Win + D)").clicked() {
                                    act.combo = Some(1);
                                    ui.close_menu();
                                }
                                if ui.button("切换窗口 (Alt + Tab)").clicked() {
                                    act.combo = Some(2);
                                    ui.close_menu();
                                }
                                if ui.button("任务管理器 (Ctrl+Shift+Esc)").clicked() {
                                    act.combo = Some(3);
                                    ui.close_menu();
                                }
                                if ui.button("多任务视图 (Win + Tab)").clicked() {
                                    act.combo = Some(4);
                                    ui.close_menu();
                                }
                                if ui.button("系统截屏 (Win + Shift + S)").clicked() {
                                    act.combo = Some(5);
                                    ui.close_menu();
                                }
                                if ui.button("锁定主机 (Win + L)").clicked() {
                                    act.combo = Some(6);
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui
                                    .checkbox(&mut st.form.relative_mouse, "游戏鼠标模式 (锁定光标)")
                                    .changed()
                                {
                                    act.toggle_rel = Some(st.form.relative_mouse);
                                }
                                ui.checkbox(&mut st.form.swap_cmd_ctrl, "Mac 键位 (⌘ ↔ Ctrl)");
                                if ui
                                    .checkbox(&mut st.form.privacy_screen, "主机防窥黑屏")
                                    .changed()
                                {
                                    act.set_privacy = Some(st.form.privacy_screen);
                                }
                            });

                            if audio_available {
                                let icon = if *st.is_muted { "🔇" } else { "🔊" };
                                if ui.button(icon).on_hover_text("开关主机声音").clicked() {
                                    *st.is_muted = !*st.is_muted;
                                    act.set_muted = Some(*st.is_muted);
                                }
                            }

                            let fs_label = if st.form.fullscreen { "退出全屏" } else { "全屏" };
                            if ui.button(fs_label).clicked() {
                                act.toggle_fs = true;
                            }

                            if ui
                                .button("▴")
                                .on_hover_text("收起悬浮条 (F9)")
                                .clicked()
                            {
                                st.form.show_hud = false;
                            }

                            if ui.add(theme::danger_button("断开", Vec2::new(50.0, 26.0))).clicked() {
                                act.disconnect = true;
                            }
                        });
                    });
            });
    } else {
        // Ultra-minimal collapsed floating pill handle at top center (UU Remote style!)
        egui::Area::new(egui::Id::new("prism_hud_pill_collapsed"))
            .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 4.0))
            .show(ctx, |ui| {
                let pill_text = format!(
                    "● {:.0}ms · {:.0}fps  ▾",
                    st.stats.rtt_ms, st.stats.decode_fps
                );
                let resp = ui.add(
                    egui::Button::new(
                        RichText::new(pill_text)
                            .size(11.5)
                            .color(Color32::from_rgba_unmultiplied(220, 232, 248, 220)),
                    )
                    .fill(Color32::from_rgba_unmultiplied(15, 20, 30, 175))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(70, 90, 125, 140)))
                    .rounding(egui::Rounding::same(12.0)),
                );
                if resp.on_hover_text("展开控制条 (F9)").clicked() {
                    st.form.show_hud = true;
                }
            });
    }
}

fn render_main_shell(ctx: &egui::Context, st: &mut UiViewState<'_>, act: &mut UiActions) {
    // === Left Sidebar Navigation Rail ===
    egui::SidePanel::left("prism_sidebar")
        .resizable(false)
        .exact_width(196.0)
        .frame(
            egui::Frame::none()
                .fill(theme::BG_SIDEBAR)
                .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                .inner_margin(Margin::symmetric(14.0, 18.0)),
        )
        .show(ctx, |ui| {
            // Brand Logo + Version Pill
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("PrismDesk")
                        .size(20.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                theme::pill_badge(
                    ui,
                    "v0.5",
                    theme::ACCENT_EMERALD,
                    theme::ACCENT_EMERALD_BG,
                );
            });
            ui.label(
                RichText::new("超低延迟 4:4:4 远程桌面")
                    .size(11.5)
                    .color(theme::TEXT_MUTED),
            );
            ui.add_space(20.0);

            if theme::nav_item(ui, "🖥   我的设备", *st.active_tab == NavTab::Devices).clicked() {
                *st.active_tab = NavTab::Devices;
            }
            ui.add_space(4.0);
            if theme::nav_item(ui, "📡   本机被控", *st.active_tab == NavTab::Host).clicked() {
                *st.active_tab = NavTab::Host;
            }
            ui.add_space(4.0);
            if theme::nav_item(ui, "⚙   偏好设置", *st.active_tab == NavTab::Settings).clicked() {
                *st.active_tab = NavTab::Settings;
            }

            // Bottom status badge inside sidebar
            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                egui::Frame::none()
                    .fill(theme::BG_CARD)
                    .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                    .rounding(egui::Rounding::same(10.0))
                    .inner_margin(Margin::same(10.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if cfg!(windows) {
                            let (dot, txt, col) = if st.host_mgr.running {
                                ("●", "被控服务运行中", theme::ACCENT_EMERALD)
                            } else {
                                ("○", "被控服务未启动", theme::TEXT_MUTED)
                            };
                            ui.label(RichText::new(format!("{dot} {txt}")).size(12.0).strong().color(col));
                            if let Some(ref ts) = st.host_mgr.tailscale_ip {
                                ui.label(
                                    RichText::new(format!("TS: {ts}"))
                                        .size(11.0)
                                        .monospace()
                                        .color(theme::TEXT_SECONDARY),
                                );
                            }
                        } else {
                            ui.label(
                                RichText::new("● Apple VideoToolbox")
                                    .size(12.0)
                                    .strong()
                                    .color(theme::ACCENT_EMERALD),
                            );
                            ui.label(
                                RichText::new("Metal 硬件解码就绪")
                                    .size(11.0)
                                    .color(theme::TEXT_SECONDARY),
                            );
                        }
                    });
            });
        });

    // === Main Content Area ===
    egui::CentralPanel::default()
        .frame(
            egui::Frame::none()
                .fill(theme::BG_CANVAS)
                .inner_margin(Margin::same(26.0)),
        )
        .show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| match *st.active_tab {
                NavTab::Devices => render_devices_tab(ui, st, act),
                NavTab::Host => render_host_tab(ui, st, act),
                NavTab::Settings => render_settings_tab(ui, st, act),
            });
        });
}

fn render_devices_tab(ui: &mut egui::Ui, st: &mut UiViewState<'_>, act: &mut UiActions) {
    // Top Header Bar
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(
                RichText::new("我的设备")
                    .size(24.0)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.label(
                RichText::new("点击设备卡片自动竞速选择最快线路（局域网 / Tailscale），一秒进入桌面")
                    .size(12.5)
                    .color(theme::TEXT_SECONDARY),
            );
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(theme::primary_button("+ 添加设备", Vec2::new(108.0, 34.0)))
                .clicked()
            {
                *st.show_add_device = !*st.show_add_device;
                *st.show_pairing_import = false;
            }
            if ui
                .add(
                    egui::Button::new(RichText::new("📋 导入配对码").size(13.0))
                        .min_size(Vec2::new(112.0, 34.0)),
                )
                .clicked()
            {
                *st.show_pairing_import = !*st.show_pairing_import;
                *st.show_add_device = false;
            }
        });
    });

    ui.add_space(14.0);

    // Connecting / Reconnecting / Error status banner
    if let ConnectionState::Connecting(ref msg) = st.conn_state {
        egui::Frame::none()
            .fill(Color32::from_rgb(20, 34, 58))
            .stroke(Stroke::new(1.0_f32, theme::ACCENT_BLUE))
            .rounding(egui::Rounding::same(12.0))
            .inner_margin(Margin::symmetric(16.0, 12.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(msg)
                            .size(13.5)
                            .strong()
                            .color(Color32::from_rgb(186, 218, 255)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("取消").clicked() {
                            act.disconnect = true;
                        }
                    });
                });
            });
        ui.add_space(12.0);
    } else if let Some(attempt) = st.reconnecting_attempt {
        egui::Frame::none()
            .fill(Color32::from_rgb(45, 34, 16))
            .stroke(Stroke::new(1.0_f32, theme::ACCENT_AMBER))
            .rounding(egui::Rounding::same(12.0))
            .inner_margin(Margin::symmetric(16.0, 12.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(format!("网络波动，正在自动重连 ({attempt}/5)..."))
                            .size(13.5)
                            .strong()
                            .color(Color32::from_rgb(253, 224, 150)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("停止重连").clicked() {
                            act.cancel_reconnect = true;
                        }
                    });
                });
            });
        ui.add_space(12.0);
    } else if let Some(ref err) = st.form.error_banner {
        render_error_banner(ui, err);
        ui.add_space(12.0);
    } else if let ConnectionState::Error(ref err) = st.conn_state {
        render_error_banner(ui, &format!("连接失败: {err}"));
        ui.add_space(12.0);
    }

    // One-click Pairing Code Import Drawer
    if *st.show_pairing_import {
        theme::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("粘贴 Windows 端生成的配对口令 (PRISM1:...)")
                    .size(14.0)
                    .strong(),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(st.pairing_import_input)
                        .hint_text("PRISM1:eyJuIjoi...")
                        .desired_width(ui.available_width() - 130.0),
                );
                if ui
                    .add(theme::emerald_button("导入设备", Vec2::new(110.0, 32.0)))
                    .clicked()
                {
                    if let Some(dev) = decode_pairing_code(st.pairing_import_input) {
                        act.import_device = Some(dev);
                        st.pairing_import_input.clear();
                        *st.show_pairing_import = false;
                        act.toast_msg = Some("配对码导入成功，已添加为双线路自动竞速卡片！".into());
                    } else {
                        st.form.error_banner = Some("配对码格式无效，请从 Windows 端重新复制。".into());
                    }
                }
            });
        });
        ui.add_space(14.0);
    }

    // Device Cards Grid (UU-Remote style)
    if st.saved_devices.is_empty() && !*st.show_add_device {
        theme::card_frame().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(28.0);
                ui.label(
                    RichText::new("还没有已保存的远程设备")
                        .size(17.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("点击右上角「📋 导入配对码」或「+ 添加设备」快速绑定你的 Windows 主机")
                        .color(theme::TEXT_SECONDARY),
                );
                ui.add_space(16.0);
                if ui
                    .add(theme::primary_button("+ 添加第一台主机", Vec2::new(160.0, 38.0)))
                    .clicked()
                {
                    *st.show_add_device = true;
                }
                ui.add_space(24.0);
            });
        });
    } else if !st.saved_devices.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(16.0, 16.0);
            for (idx, dev) in st.saved_devices.iter().enumerate() {
                let probe = st.probe_snapshot.get(dev.direct_addr.trim());
                theme::card_frame().show(ui, |ui| {
                    ui.set_width(296.0);

                    // Row 1: Title + Online Status Pill + Edit/Delete
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&dev.name)
                                .size(15.5)
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("×")
                                .on_hover_text("删除卡片")
                                .clicked()
                            {
                                act.delete_card = Some(idx);
                            }
                            if ui
                                .small_button("✎")
                                .on_hover_text("编辑设备")
                                .clicked()
                            {
                                act.edit_card = Some(idx);
                            }
                        });
                    });

                    ui.add_space(4.0);

                    // Row 2: Live Online Green Dot + RTT + Route badge
                    ui.horizontal(|ui| {
                        if let Some(p) = probe {
                            if p.online {
                                let rtt = p.rtt_ms.unwrap_or(0.0);
                                theme::pill_badge(
                                    ui,
                                    &format!("● 在线 · {:.0}ms ({})", rtt, p.via_label),
                                    theme::ACCENT_EMERALD,
                                    theme::ACCENT_EMERALD_BG,
                                );
                            } else {
                                theme::pill_badge(
                                    ui,
                                    "○ 离线 / 等待唤醒",
                                    theme::TEXT_MUTED,
                                    Color32::from_rgb(28, 34, 46),
                                );
                            }
                        } else {
                            theme::pill_badge(
                                ui,
                                "◌ 探测中...",
                                theme::TEXT_SECONDARY,
                                Color32::from_rgb(28, 34, 46),
                            );
                        }

                        theme::pill_badge(
                            ui,
                            &format!("{} FPS · {}M", dev.target_fps, dev.bitrate_mbps),
                            Color32::from_rgb(147, 197, 253),
                            Color32::from_rgb(22, 36, 62),
                        );
                    });

                    ui.add_space(10.0);

                    // Row 3: Endpoint subtitle (shows dual-route if backup_addr is set)
                    let route_text = if !dev.backup_addr.trim().is_empty() {
                        format!("双线智能选路 · {} / {}", dev.direct_addr, dev.backup_addr)
                    } else if dev.is_direct {
                        dev.direct_addr.clone()
                    } else {
                        format!("设备 ID: {}", dev.peer_id)
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(route_text)
                                .size(11.5)
                                .monospace()
                                .color(theme::TEXT_SECONDARY),
                        )
                        .truncate(),
                    );
                    ui.label(
                        RichText::new(dev.codec.display_name())
                            .size(11.5)
                            .color(theme::TEXT_MUTED),
                    );

                    ui.add_space(12.0);

                    // Row 4: Full-width Primary Connect Button
                    let is_connecting = matches!(st.conn_state, ConnectionState::Connecting(_));
                    if ui
                        .add_enabled(
                            !is_connecting,
                            theme::primary_button("进入桌面", Vec2::new(ui.available_width(), 38.0)),
                        )
                        .clicked()
                    {
                        act.connect_card = Some(idx);
                    }
                });
            }
        });
    }

    // Collapsible Add / Edit Device Panel
    if *st.show_add_device {
        ui.add_space(18.0);
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("添加 / 编辑远程设备")
                        .size(16.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("收起").clicked() {
                        *st.show_add_device = false;
                    }
                });
            });
            ui.separator();

            ui.horizontal(|ui| {
                ui.selectable_value(&mut st.form.mode, ConnectMode::DirectIp, "直连 (Tailscale / 局域网)");
                ui.selectable_value(&mut st.form.mode, ConnectMode::PublicPeerId, "公网信令 ID");
            });
            ui.add_space(6.0);

            egui::Grid::new("add_device_grid")
                .num_columns(2)
                .spacing([14.0, 10.0])
                .show(ui, |ui| {
                    ui.label("设备名称:");
                    ui.add(egui::TextEdit::singleline(&mut st.form.device_nickname).desired_width(300.0));
                    ui.end_row();

                    match st.form.mode {
                        ConnectMode::DirectIp => {
                            ui.label("主连接地址:");
                            ui.add(
                                egui::TextEdit::singleline(&mut st.form.direct_addr)
                                    .hint_text("如 100.x.y.z:19445")
                                    .desired_width(300.0),
                            );
                            ui.end_row();

                            ui.label("备用直连地址 (可选):");
                            ui.add(
                                egui::TextEdit::singleline(&mut st.form.backup_addr)
                                    .hint_text("如局域网 10.x.y.z:19445（自动竞速）")
                                    .desired_width(300.0),
                            );
                            ui.end_row();
                        }
                        ConnectMode::PublicPeerId => {
                            ui.label("信令服务器:");
                            ui.add(egui::TextEdit::singleline(&mut st.form.server_addr).desired_width(300.0));
                            ui.end_row();
                            ui.label("9 位设备 ID:");
                            ui.add(egui::TextEdit::singleline(&mut st.form.peer_id).desired_width(300.0));
                            ui.end_row();
                        }
                    }

                    ui.label("连接密码:");
                    ui.add(
                        egui::TextEdit::singleline(&mut st.form.password)
                            .password(true)
                            .desired_width(300.0),
                    );
                    ui.end_row();

                    ui.label("画质与帧率:");
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("add_codec")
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
                        for fps in [60u16, 120, 144] {
                            ui.selectable_value(&mut st.form.target_fps, fps, format!("{fps}Hz"));
                        }
                    });
                    ui.end_row();
                });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .add(theme::primary_button("保存并立即连接", Vec2::new(150.0, 36.0)))
                    .clicked()
                {
                    *st.show_add_device = false;
                    act.connect = true;
                }
                if ui
                    .add(egui::Button::new("仅保存卡片").min_size(Vec2::new(100.0, 36.0)))
                    .clicked()
                {
                    *st.show_add_device = false;
                    act.save_card_only = true;
                }
            });
        });
    }
}

fn render_host_tab(ui: &mut egui::Ui, st: &mut UiViewState<'_>, act: &mut UiActions) {
    ui.label(
        RichText::new("本机被控端")
            .size(24.0)
            .strong()
            .color(Color32::WHITE),
    );
    ui.label(
        RichText::new("开启后可使用另一台设备（Mac / Windows）通过 Tailscale 或局域网远程控制本机")
            .size(12.5)
            .color(theme::TEXT_SECONDARY),
    );
    ui.add_space(16.0);

    if !cfg!(windows) {
        theme::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("当前运行在 macOS / Linux 主控端模式")
                    .size(16.0)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.add_space(8.0);
            ui.label(RichText::new("• Apple VideoToolbox 原生硬件解码 (RealTime 零缓冲)").color(theme::ACCENT_EMERALD));
            ui.label(RichText::new("• 0ms 本地硬件光标同步 + 60/120/144 FPS 高刷支持").color(theme::TEXT_SECONDARY));
            ui.label(RichText::new("• 支持主机音频回传、双向剪贴板与拖拽文件传输").color(theme::TEXT_SECONDARY));
            ui.add_space(12.0);
            if ui
                .add(theme::primary_button("前往「我的设备」开始连接", Vec2::new(210.0, 36.0)))
                .clicked()
            {
                *st.active_tab = NavTab::Devices;
            }
        });
        return;
    }

    // Hero Host Status & Quick Pairing Card
    theme::card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            if st.host_mgr.running {
                theme::pill_badge(
                    ui,
                    "● 被控服务运行中",
                    theme::ACCENT_EMERALD,
                    theme::ACCENT_EMERALD_BG,
                );
            } else {
                theme::pill_badge(
                    ui,
                    "○ 未启动",
                    theme::TEXT_MUTED,
                    Color32::from_rgb(30, 36, 48),
                );
            }
            ui.label(
                RichText::new(format!("端口 UDP {}", st.host_cfg.bind_port))
                    .size(12.5)
                    .color(theme::TEXT_SECONDARY),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if st.host_mgr.running {
                    if ui.add(theme::danger_button("停止服务", Vec2::new(96.0, 34.0))).clicked() {
                        act.stop_host = true;
                    }
                } else if ui
                    .add(theme::emerald_button("启动被控服务", Vec2::new(124.0, 34.0)))
                    .clicked()
                {
                    act.start_host = true;
                }
            });
        });

        ui.add_space(14.0);
        ui.separator();
        ui.add_space(12.0);

        // Big ID & Fixed Password Grid
        let id_display = format_peer_id(st.host_cfg.peer_id);
        egui::Grid::new("host_identity_grid")
            .num_columns(3)
            .spacing([14.0, 12.0])
            .show(ui, |ui| {
                ui.label(RichText::new("本机设备 ID").color(theme::TEXT_SECONDARY));
                ui.label(
                    RichText::new(&id_display)
                        .size(20.0)
                        .monospace()
                        .strong()
                        .color(theme::ACCENT_EMERALD),
                );
                if ui.small_button("复制").clicked() {
                    ui.output_mut(|o| o.copied_text = id_display.clone());
                    act.toast_msg = Some("已复制设备 ID".into());
                }
                ui.end_row();

                ui.label(RichText::new("固定共享密码").color(theme::TEXT_SECONDARY));
                let resp = ui.add_enabled(
                    !st.host_mgr.running,
                    egui::TextEdit::singleline(&mut st.host_cfg.password).desired_width(180.0),
                );
                if resp.changed() {
                    act.save_host_cfg = true;
                }
                if ui.small_button("复制").clicked() {
                    ui.output_mut(|o| o.copied_text = st.host_cfg.password.clone());
                    act.toast_msg = Some("已复制连接密码".into());
                }
                ui.end_row();
            });

        ui.add_space(14.0);

        // One-Click Pairing Code Button (packages Tailscale + LAN + Password!)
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
                    "📋 复制一键配对码（含 Tailscale + 局域网 + 密码）",
                    Vec2::new(340.0, 38.0),
                ))
                .clicked()
            {
                let host_name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows 主机".into());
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
                act.toast_msg = Some("已复制一键配对码！在 Mac 端点击「导入配对码」粘贴即可秒连。".into());
            }
            if ui.button("刷新网络地址").clicked() {
                act.refresh_ips = true;
            }
        });

        ui.add_space(12.0);
        ui.horizontal_wrapped(|ui| {
            if !ts_ep.is_empty() {
                theme::pill_badge(
                    ui,
                    &format!("Tailscale: {ts_ep}"),
                    theme::ACCENT_EMERALD,
                    theme::ACCENT_EMERALD_BG,
                );
            }
            if !lan_ep.is_empty() {
                theme::pill_badge(
                    ui,
                    &format!("局域网: {lan_ep}"),
                    Color32::from_rgb(147, 197, 253),
                    Color32::from_rgb(22, 36, 62),
                );
            }
        });
    });

    ui.add_space(14.0);

    // Collapsible Logs Drawer (keeps main UI ultra-clean!)
    theme::card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            let arrow = if *st.show_host_logs { "▾" } else { "▸" };
            if ui
                .button(format!("{arrow} 运行日志与高级选项"))
                .clicked()
            {
                *st.show_host_logs = !*st.show_host_logs;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(!st.host_mgr.running, |ui| {
                    if ui
                        .checkbox(&mut st.host_cfg.auto_start_host, "打开软件自动启动被控")
                        .changed()
                    {
                        act.save_host_cfg = true;
                    }
                });
            });
        });

        if *st.show_host_logs {
            ui.add_space(8.0);
            egui::Frame::none()
                .fill(theme::BG_INPUT)
                .rounding(egui::Rounding::same(8.0))
                .inner_margin(Margin::same(10.0))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("host_logs_drawer")
                        .max_height(150.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            let logs = st.host_mgr.logs.lock();
                            if logs.is_empty() {
                                ui.label(
                                    RichText::new("暂无日志。支持 RTX GPU 零拷贝硬编、WASAPI 无损音频与剪贴板同步。")
                                        .size(11.5)
                                        .color(theme::TEXT_MUTED),
                                );
                            } else {
                                for line in logs.iter() {
                                    ui.label(RichText::new(line).monospace().size(11.0).color(theme::TEXT_SECONDARY));
                                }
                            }
                        });
                });
        }
    });
}

fn render_settings_tab(ui: &mut egui::Ui, st: &mut UiViewState<'_>, act: &mut UiActions) {
    ui.label(
        RichText::new("偏好设置")
            .size(24.0)
            .strong()
            .color(Color32::WHITE),
    );
    ui.label(
        RichText::new("自定义画质默认参数、操控习惯与系统权限")
            .size(12.5)
            .color(theme::TEXT_SECONDARY),
    );
    ui.add_space(16.0);

    theme::card_frame().show(ui, |ui| {
        ui.label(RichText::new("默认串流画质").size(15.5).strong().color(Color32::WHITE));
        ui.add_space(8.0);
        egui::Grid::new("settings_stream_grid")
            .num_columns(2)
            .spacing([18.0, 12.0])
            .show(ui, |ui| {
                ui.label("默认编码器:");
                egui::ComboBox::from_id_salt("set_codec")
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

                ui.label("目标码率上限 (Mbps):");
                ui.add(egui::Slider::new(&mut st.form.bitrate_mbps, 4..=100).suffix(" Mbps"));
                ui.end_row();

                ui.label("目标刷新率 (FPS):");
                ui.horizontal(|ui| {
                    for fps in [30u16, 60, 120, 144] {
                        ui.selectable_value(&mut st.form.target_fps, fps, format!("{fps} FPS"));
                    }
                });
                ui.end_row();
            });

        ui.add_space(12.0);
        ui.separator();
        ui.add_space(10.0);

        ui.checkbox(&mut st.form.swap_cmd_ctrl, "Mac 键位适配 (⌘ Command ↔ Ctrl)");
        ui.checkbox(&mut st.form.auto_reconnect, "网络抖动断线后自动无感重连（最多 5 次）");
        ui.checkbox(&mut st.form.auto_fit_resolution, "连接时自动适配本机屏幕分辨率（断开自动还原）");
    });

    if cfg!(windows) {
        ui.add_space(14.0);
        theme::card_frame().show(ui, |ui| {
            ui.label(RichText::new("Windows 系统集成").size(15.5).strong().color(Color32::WHITE));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("放行 Windows 防火墙 (UDP 19444-19445)").clicked() {
                    act.open_firewall = true;
                }
                if ui.button("安装开机高权限服务 (支持锁屏/UAC)").clicked() {
                    act.install_service = true;
                }
            });
        });
    }
}

fn render_error_banner(ui: &mut egui::Ui, msg: &str) {
    egui::Frame::none()
        .fill(Color32::from_rgb(52, 20, 24))
        .stroke(Stroke::new(1.0_f32, theme::ACCENT_RED))
        .rounding(egui::Rounding::same(10.0))
        .inner_margin(Margin::symmetric(14.0, 10.0))
        .show(ui, |ui| {
            ui.label(RichText::new(msg).size(13.0).color(Color32::from_rgb(254, 180, 180)));
        });
}
