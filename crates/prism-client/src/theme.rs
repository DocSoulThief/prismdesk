//! Commercial-grade dark glass visual design system (Linear / Apple / UU-Remote Pro inspired).

use crate::icons;
use egui::{Color32, Margin, Pos2, Rect, Response, RichText, Sense, Stroke, Ui, Vec2};

pub const BG_CANVAS: Color32 = Color32::from_rgb(9, 11, 16);
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(12, 15, 22);
pub const BG_CARD: Color32 = Color32::from_rgb(16, 20, 30);
pub const BG_CARD_ELEVATED: Color32 = Color32::from_rgb(23, 29, 43);
pub const BG_INPUT: Color32 = Color32::from_rgb(10, 13, 20);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(32, 40, 56);
pub const BORDER_HIGHLIGHT: Color32 = Color32::from_rgb(56, 70, 98);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(244, 247, 254);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(148, 163, 188);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(94, 108, 134);

pub const ACCENT_BLUE: Color32 = Color32::from_rgb(59, 130, 246);
pub const ACCENT_INDIGO: Color32 = Color32::from_rgb(79, 70, 229);
pub const ACCENT_CYAN: Color32 = Color32::from_rgb(56, 189, 248);
pub const ACCENT_EMERALD: Color32 = Color32::from_rgb(52, 211, 153);
pub const ACCENT_EMERALD_BG: Color32 = Color32::from_rgba_premultiplied(12, 48, 36, 220);
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(251, 191, 36);
pub const ACCENT_RED: Color32 = Color32::from_rgb(248, 113, 113);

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
    v.window_rounding = egui::Rounding::same(14.0);
    v.menu_rounding = egui::Rounding::same(12.0);
    v.popup_shadow = egui::epaint::Shadow {
        offset: Vec2::new(0.0, 10.0),
        blur: 24.0,
        spread: 0.0,
        color: Color32::from_rgba_unmultiplied(0, 0, 0, 155),
    };

    v.widgets.noninteractive.bg_fill = BG_CARD;
    v.widgets.noninteractive.weak_bg_fill = BG_CARD;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.noninteractive.rounding = egui::Rounding::same(9.0);

    v.widgets.inactive.bg_fill = BG_CARD_ELEVATED;
    v.widgets.inactive.weak_bg_fill = BG_CARD_ELEVATED;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.inactive.rounding = egui::Rounding::same(9.0);

    v.widgets.hovered.bg_fill = Color32::from_rgb(31, 40, 60);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(31, 40, 60);
    v.widgets.hovered.fg_stroke = Stroke::new(1.2_f32, Color32::WHITE);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_HIGHLIGHT);
    v.widgets.hovered.rounding = egui::Rounding::same(9.0);

    v.widgets.active.bg_fill = Color32::from_rgb(37, 99, 235);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(37, 99, 235);
    v.widgets.active.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    v.widgets.active.rounding = egui::Rounding::same(9.0);

    v.selection.bg_fill = Color32::from_rgba_unmultiplied(59, 130, 246, 75);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_BLUE);

    style.visuals = v;
    ctx.set_style(style);
}

/// Paint subtle atmospheric top ambient mesh glow across the main canvas.
pub fn paint_canvas_ambient_bg(painter: &egui::Painter, rect: Rect) {
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), Color32::from_rgb(13, 21, 36));
    mesh.colored_vertex(rect.right_top(), Color32::from_rgb(15, 18, 32));
    mesh.colored_vertex(rect.right_bottom(), BG_CANVAS);
    mesh.colored_vertex(rect.left_bottom(), BG_CANVAS);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));

    // Soft dual aurora glow behind top header
    painter.circle_filled(
        Pos2::new(rect.left() + rect.width() * 0.22, rect.top() - 45.0),
        260.0,
        Color32::from_rgba_unmultiplied(37, 99, 235, 18),
    );
    painter.circle_filled(
        Pos2::new(rect.right() - rect.width() * 0.18, rect.top() - 25.0),
        220.0,
        Color32::from_rgba_unmultiplied(16, 185, 129, 12),
    );
}

/// Paint a smooth dark vignette scrim over a real desktop screenshot poster so top/bottom badges pop.
pub fn paint_poster_scrim(painter: &egui::Painter, rect: Rect) {
    // Top subtle shadow for status pills
    let top_h = rect.height() * 0.42;
    let top_rect = Rect::from_min_size(rect.left_top(), Vec2::new(rect.width(), top_h));
    let mut top_mesh = egui::Mesh::default();
    top_mesh.colored_vertex(top_rect.left_top(), Color32::from_rgba_unmultiplied(8, 11, 18, 145));
    top_mesh.colored_vertex(top_rect.right_top(), Color32::from_rgba_unmultiplied(8, 11, 18, 145));
    top_mesh.colored_vertex(top_rect.right_bottom(), Color32::TRANSPARENT);
    top_mesh.colored_vertex(top_rect.left_bottom(), Color32::TRANSPARENT);
    top_mesh.add_triangle(0, 1, 2);
    top_mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(top_mesh));

    // Bottom smooth fade into card surface
    let bot_h = rect.height() * 0.48;
    let bot_rect = Rect::from_min_max(
        Pos2::new(rect.left(), rect.bottom() - bot_h),
        rect.right_bottom(),
    );
    let mut bot_mesh = egui::Mesh::default();
    bot_mesh.colored_vertex(bot_rect.left_top(), Color32::TRANSPARENT);
    bot_mesh.colored_vertex(bot_rect.right_top(), Color32::TRANSPARENT);
    bot_mesh.colored_vertex(bot_rect.right_bottom(), Color32::from_rgba_unmultiplied(16, 20, 30, 225));
    bot_mesh.colored_vertex(bot_rect.left_bottom(), Color32::from_rgba_unmultiplied(16, 20, 30, 225));
    bot_mesh.add_triangle(0, 1, 2);
    bot_mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(bot_mesh));
}

pub fn card_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(egui::Rounding::same(16.0))
        .inner_margin(Margin::same(20.0))
}

pub fn recessed_tile_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(BG_INPUT)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(egui::Rounding::same(12.0))
        .inner_margin(Margin::symmetric(16.0, 13.0))
}

pub fn pill_badge(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) {
    egui::Frame::none()
        .fill(bg)
        .stroke(Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 45),
        ))
        .rounding(egui::Rounding::same(12.0))
        .inner_margin(Margin::symmetric(9.0, 3.0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.5).strong().color(fg));
        });
}

/// Paint a crisp glowing status dot (emerald online pulse or muted offline).
pub fn paint_status_dot(painter: &egui::Painter, center: Pos2, online: bool) {
    if online {
        painter.circle_filled(center, 6.8, Color32::from_rgba_unmultiplied(52, 211, 153, 48));
        painter.circle_filled(center, 3.6, ACCENT_EMERALD);
    } else {
        painter.circle_filled(center, 3.4, TEXT_MUTED);
    }
}

/// True smooth vertex-gradient CTA button (electric blue -> indigo) with glass specular top edge + hover glow.
pub fn gradient_cta_button(ui: &mut Ui, label: &str, size: Vec2, with_bolt: bool, enabled: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let painter = ui.painter();

    let (c_left, c_right) = if !enabled {
        (Color32::from_rgb(34, 42, 60), Color32::from_rgb(34, 42, 60))
    } else if resp.is_pointer_button_down_on() {
        (Color32::from_rgb(29, 78, 216), Color32::from_rgb(67, 56, 202))
    } else if resp.hovered() {
        (Color32::from_rgb(66, 153, 255), Color32::from_rgb(108, 102, 248))
    } else {
        (ACCENT_BLUE, ACCENT_INDIGO)
    };

    // Subtle outer glow on hover
    if enabled && resp.hovered() {
        painter.rect_filled(
            rect.expand(2.5),
            12.0,
            Color32::from_rgba_unmultiplied(59, 130, 246, 42),
        );
    }

    // Rounded base + smooth horizontal vertex-colored gradient inset
    painter.rect_filled(rect, 10.0, c_left);
    let inner = rect.shrink(1.0);
    let mut grad = egui::Mesh::default();
    grad.colored_vertex(inner.left_top(), c_left);
    grad.colored_vertex(inner.right_top(), c_right);
    grad.colored_vertex(inner.right_bottom(), c_right);
    grad.colored_vertex(inner.left_bottom(), c_left);
    grad.add_triangle(0, 1, 2);
    grad.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(grad));

    // Top inner specular highlight bar (glassy bevel feel)
    if enabled {
        painter.line_segment(
            [
                Pos2::new(rect.left() + 10.0, rect.top() + 1.0),
                Pos2::new(rect.right() - 10.0, rect.top() + 1.0),
            ],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 78)),
        );
    }

    painter.rect_stroke(
        rect,
        10.0,
        Stroke::new(
            1.0_f32,
            if resp.hovered() && enabled {
                Color32::from_rgba_unmultiplied(191, 219, 254, 155)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 42)
            },
        ),
    );

    let text_col = if enabled { Color32::WHITE } else { TEXT_MUTED };
    let galley = painter.layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(14.0),
        text_col,
    );
    let icon_w = if with_bolt { 16.0 } else { 0.0 };
    let gap = if with_bolt { 5.0 } else { 0.0 };
    let total_w = icon_w + gap + galley.size().x;
    let start_x = rect.center().x - total_w * 0.5;

    if with_bolt {
        let icon_rect = Rect::from_min_size(
            Pos2::new(start_x, rect.center().y - 7.5),
            Vec2::new(15.0, 15.0),
        );
        icons::paint_bolt_icon(painter, icon_rect, text_col);
    }

    painter.galley(
        Pos2::new(start_x + icon_w + gap, rect.center().y - galley.size().y * 0.5),
        galley,
        text_col,
    );

    resp
}

/// Sleek frosted icon-only pill button (for poster overlays, HUD actions, copy buttons).
pub fn icon_pill_button(
    ui: &mut Ui,
    size: Vec2,
    tooltip: &str,
    paint_icon: impl Fn(&egui::Painter, Rect, Color32),
) -> Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let painter = ui.painter();
    let bg = if resp.is_pointer_button_down_on() {
        Color32::from_rgba_unmultiplied(59, 130, 246, 110)
    } else if resp.hovered() {
        Color32::from_rgba_unmultiplied(30, 41, 62, 235)
    } else {
        Color32::from_rgba_unmultiplied(10, 14, 24, 198)
    };
    let fg = if resp.hovered() {
        Color32::WHITE
    } else {
        TEXT_SECONDARY
    };
    painter.rect_filled(rect, 7.0, bg);
    painter.rect_stroke(
        rect,
        7.0,
        Stroke::new(
            1.0_f32,
            if resp.hovered() {
                Color32::from_rgba_unmultiplied(147, 197, 253, 120)
            } else {
                Color32::from_rgba_unmultiplied(148, 163, 184, 52)
            },
        ),
    );
    let icon_rect = rect.shrink(4.5);
    paint_icon(painter, icon_rect, fg);
    resp.on_hover_text(tooltip)
}

pub fn emerald_button(label: &str, min_size: Vec2) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).size(13.5).strong().color(Color32::WHITE))
        .fill(Color32::from_rgb(16, 155, 92))
        .stroke(Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(110, 231, 183, 80),
        ))
        .rounding(egui::Rounding::same(10.0))
        .min_size(min_size)
}

pub fn ghost_button(label: &str, min_size: Vec2) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).size(13.0).color(TEXT_PRIMARY))
        .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 11))
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(egui::Rounding::same(9.0))
        .min_size(min_size)
}

pub fn danger_button(label: &str, min_size: Vec2) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).size(12.5).strong().color(Color32::WHITE))
        .fill(Color32::from_rgb(190, 42, 52))
        .stroke(Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(252, 165, 165, 65),
        ))
        .rounding(egui::Rounding::same(9.0))
        .min_size(min_size)
}

/// iOS / macOS-style smooth pill toggle switch.
pub fn toggle_switch(ui: &mut Ui, on: &mut bool) -> Response {
    let desired = Vec2::new(42.0, 24.0);
    let (rect, mut resp) = ui.allocate_exact_size(desired, Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let how_on = ui.ctx().animate_bool(resp.id, *on);
    let painter = ui.painter();
    let radius = rect.height() * 0.5;
    let track_bg = Color32::from_rgb(
        (36.0 + (59.0 - 36.0) * how_on) as u8,
        (44.0 + (130.0 - 44.0) * how_on) as u8,
        (62.0 + (246.0 - 62.0) * how_on) as u8,
    );
    painter.rect_filled(rect, radius, track_bg);
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(
            1.0_f32,
            if *on {
                Color32::from_rgba_unmultiplied(147, 197, 253, 125)
            } else {
                BORDER_HIGHLIGHT
            },
        ),
    );
    let thumb_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
    painter.circle_filled(Pos2::new(thumb_x, rect.center().y), radius - 3.0, Color32::WHITE);
    resp
}

/// Settings row with title, subtitle, and right-aligned macOS toggle switch.
pub fn setting_toggle_row(ui: &mut Ui, title: &str, subtitle: &str, value: &mut bool) -> Response {
    let mut toggle_resp = None;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).size(13.5).strong().color(TEXT_PRIMARY));
            ui.label(RichText::new(subtitle).size(11.5).color(TEXT_MUTED));
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            toggle_resp = Some(toggle_switch(ui, value));
        });
    });
    toggle_resp.unwrap()
}

/// Apple-style recessed segmented control for crisp option switching.
pub fn segmented_u16(ui: &mut Ui, current: &mut u16, options: &[(u16, &str)]) -> bool {
    let mut changed = false;
    egui::Frame::none()
        .fill(BG_INPUT)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(egui::Rounding::same(10.0))
        .inner_margin(Margin::same(3.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                for &(val, label) in options {
                    let active = *current == val;
                    let fill = if active {
                        Color32::from_rgb(38, 52, 82)
                    } else {
                        Color32::TRANSPARENT
                    };
                    let fg = if active { Color32::WHITE } else { TEXT_SECONDARY };
                    let stroke = if active {
                        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(96, 165, 250, 120))
                    } else {
                        Stroke::NONE
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(label).size(12.5).strong().color(fg))
                                .fill(fill)
                                .stroke(stroke)
                                .rounding(egui::Rounding::same(7.0))
                                .min_size(Vec2::new(58.0, 28.0)),
                        )
                        .clicked()
                    {
                        if *current != val {
                            *current = val;
                            changed = true;
                        }
                    }
                }
            });
        });
    changed
}

/// Sleek sidebar navigation item with custom crisp vector icon + glowing left active accent bar.
pub fn nav_item_vector(
    ui: &mut Ui,
    label: &str,
    active: bool,
    paint_icon: impl Fn(&egui::Painter, Rect, Color32),
) -> Response {
    let size = Vec2::new(ui.available_width(), 40.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let painter = ui.painter();

    let bg = if active {
        Color32::from_rgba_unmultiplied(59, 130, 246, 28)
    } else if resp.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 9)
    } else {
        Color32::TRANSPARENT
    };
    let fg = if active {
        Color32::from_rgb(226, 238, 255)
    } else if resp.hovered() {
        TEXT_PRIMARY
    } else {
        TEXT_SECONDARY
    };
    let icon_col = if active { ACCENT_CYAN } else { fg };

    painter.rect_filled(rect, 10.0, bg);
    if active {
        painter.rect_stroke(
            rect,
            10.0,
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(59, 130, 246, 72)),
        );
        let bar = Rect::from_min_size(
            Pos2::new(rect.left() + 3.0, rect.top() + 9.0),
            Vec2::new(3.0, rect.height() - 18.0),
        );
        painter.rect_filled(bar, 1.5, ACCENT_CYAN);
    }

    let icon_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 14.0, rect.center().y - 8.5),
        Vec2::new(17.0, 17.0),
    );
    paint_icon(painter, icon_rect, icon_col);

    let galley = painter.layout_no_wrap(label.to_string(), egui::FontId::proportional(14.0), fg);
    painter.galley(
        Pos2::new(rect.left() + 40.0, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );

    resp
}
