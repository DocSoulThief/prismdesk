//! Modern UU-Remote-inspired dark glass visual design system for PrismDesk.

use egui::{Color32, Margin, RichText, Stroke, Vec2};

pub const BG_CANVAS: Color32 = Color32::from_rgb(11, 14, 20);
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(15, 19, 28);
pub const BG_CARD: Color32 = Color32::from_rgb(20, 26, 38);
pub const BG_CARD_ELEVATED: Color32 = Color32::from_rgb(26, 33, 49);
pub const BG_INPUT: Color32 = Color32::from_rgb(13, 17, 25);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(38, 48, 68);
pub const BORDER_ACCENT: Color32 = Color32::from_rgb(59, 130, 246);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(241, 245, 252);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(148, 163, 188);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(98, 112, 138);

pub const ACCENT_BLUE: Color32 = Color32::from_rgb(59, 130, 246);
pub const ACCENT_BLUE_HOVER: Color32 = Color32::from_rgb(37, 99, 235);
pub const ACCENT_EMERALD: Color32 = Color32::from_rgb(34, 197, 94);
pub const ACCENT_EMERALD_BG: Color32 = Color32::from_rgb(18, 52, 36);
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
pub const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68);

pub fn apply_prism_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(10.0, 10.0);
    style.spacing.button_padding = Vec2::new(14.0, 8.0);
    style.spacing.window_margin = Margin::same(16.0);
    style.spacing.interact_size.y = 32.0;

    let mut v = egui::Visuals::dark();
    v.dark_mode = true;
    v.panel_fill = BG_CANVAS;
    v.window_fill = BG_CARD;
    v.extreme_bg_color = BG_INPUT;
    v.faint_bg_color = BG_CARD_ELEVATED;
    v.window_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.window_rounding = egui::Rounding::same(12.0);
    v.menu_rounding = egui::Rounding::same(10.0);

    v.widgets.noninteractive.bg_fill = BG_CARD;
    v.widgets.noninteractive.weak_bg_fill = BG_CARD;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.noninteractive.rounding = egui::Rounding::same(8.0);

    v.widgets.inactive.bg_fill = BG_CARD_ELEVATED;
    v.widgets.inactive.weak_bg_fill = BG_CARD_ELEVATED;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.inactive.rounding = egui::Rounding::same(8.0);

    v.widgets.hovered.bg_fill = Color32::from_rgb(35, 45, 66);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(35, 45, 66);
    v.widgets.hovered.fg_stroke = Stroke::new(1.2_f32, Color32::WHITE);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_ACCENT);
    v.widgets.hovered.rounding = egui::Rounding::same(8.0);

    v.widgets.active.bg_fill = ACCENT_BLUE_HOVER;
    v.widgets.active.weak_bg_fill = ACCENT_BLUE_HOVER;
    v.widgets.active.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    v.widgets.active.rounding = egui::Rounding::same(8.0);

    v.selection.bg_fill = Color32::from_rgba_unmultiplied(59, 130, 246, 85);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_BLUE);

    style.visuals = v;
    ctx.set_style(style);
}

pub fn card_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(egui::Rounding::same(14.0))
        .inner_margin(Margin::same(18.0))
}

pub fn pill_badge(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    egui::Frame::none()
        .fill(bg)
        .rounding(egui::Rounding::same(10.0))
        .inner_margin(Margin::symmetric(9.0, 3.0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.5).strong().color(fg));
        });
}

pub fn primary_button(label: &str, min_size: Vec2) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).size(14.0).strong().color(Color32::WHITE))
        .fill(ACCENT_BLUE)
        .stroke(Stroke::NONE)
        .rounding(egui::Rounding::same(9.0))
        .min_size(min_size)
}

pub fn emerald_button(label: &str, min_size: Vec2) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).size(13.5).strong().color(Color32::WHITE))
        .fill(Color32::from_rgb(22, 163, 74))
        .stroke(Stroke::NONE)
        .rounding(egui::Rounding::same(9.0))
        .min_size(min_size)
}

pub fn danger_button(label: &str, min_size: Vec2) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).size(13.0).strong().color(Color32::WHITE))
        .fill(Color32::from_rgb(190, 42, 48))
        .stroke(Stroke::NONE)
        .rounding(egui::Rounding::same(8.0))
        .min_size(min_size)
}

pub fn nav_item(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
    let bg = if active {
        Color32::from_rgba_unmultiplied(59, 130, 246, 38)
    } else {
        Color32::TRANSPARENT
    };
    let fg = if active {
        Color32::from_rgb(147, 197, 253)
    } else {
        TEXT_SECONDARY
    };
    let stroke = if active {
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(59, 130, 246, 110))
    } else {
        Stroke::NONE
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(14.0).strong().color(fg))
            .fill(bg)
            .stroke(stroke)
            .rounding(egui::Rounding::same(9.0))
            .min_size(Vec2::new(ui.available_width(), 38.0)),
    )
}
