//! Hand-crafted crisp vector icons drawn via `egui::Painter` (zero ugly OS emojis or missing glyphs).

use egui::{Color32, Pos2, Rect, Stroke, Vec2};

/// Paint the signature PrismDesk geometric prism emblem (cyan -> electric blue -> indigo).
pub fn paint_prism_logo(painter: &egui::Painter, rect: Rect) {
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.46;

    // Soft ambient outer glow
    painter.circle_filled(c, r * 1.18, Color32::from_rgba_unmultiplied(59, 130, 246, 28));

    // Rounded dark-glass badge background
    painter.rect_filled(rect, 9.0, Color32::from_rgb(17, 25, 42));
    painter.rect_stroke(
        rect,
        9.0,
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(110, 175, 255, 115)),
    );

    // Geometric prism triangle (left cyan facet + right electric-indigo facet)
    let top = Pos2::new(c.x, c.y - r * 0.68);
    let bl = Pos2::new(c.x - r * 0.66, c.y + r * 0.56);
    let br = Pos2::new(c.x + r * 0.66, c.y + r * 0.56);
    let mid_b = Pos2::new(c.x, c.y + r * 0.56);

    painter.add(egui::Shape::convex_polygon(
        vec![top, bl, mid_b],
        Color32::from_rgb(56, 189, 248),
        Stroke::NONE,
    ));
    painter.add(egui::Shape::convex_polygon(
        vec![top, mid_b, br],
        Color32::from_rgb(99, 102, 241),
        Stroke::NONE,
    ));
    // Crisp specular highlight ridge
    painter.line_segment(
        [top, mid_b],
        Stroke::new(1.2_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 200)),
    );
}

/// Crisp minimalist monitor icon.
pub fn paint_monitor_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let s = Stroke::new(1.55_f32, color);
    let screen = Rect::from_min_max(
        Pos2::new(rect.left() + 1.5, rect.top() + 2.0),
        Pos2::new(rect.right() - 1.5, rect.bottom() - 5.5),
    );
    painter.rect_stroke(screen, 2.5, s);
    let cx = rect.center().x;
    painter.line_segment(
        [Pos2::new(cx, screen.bottom()), Pos2::new(cx, rect.bottom() - 2.0)],
        s,
    );
    painter.line_segment(
        [
            Pos2::new(cx - rect.width() * 0.25, rect.bottom() - 2.0),
            Pos2::new(cx + rect.width() * 0.25, rect.bottom() - 2.0),
        ],
        s,
    );
}

/// Crisp radar / broadcast icon for Host tab.
pub fn paint_broadcast_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.44;
    let s = Stroke::new(1.5_f32, color);
    painter.circle_filled(c, 2.1, color);
    painter.circle_stroke(
        c,
        r * 0.56,
        Stroke::new(
            1.3_f32,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 190),
        ),
    );
    painter.circle_stroke(c, r, s);
}

/// Crisp sliders / settings icon.
pub fn paint_sliders_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let s = Stroke::new(1.5_f32, color);
    let x1 = rect.left() + 2.0;
    let x2 = rect.right() - 2.0;
    let ys = [
        rect.top() + rect.height() * 0.25,
        rect.center().y,
        rect.bottom() - rect.height() * 0.25,
    ];
    let knobs = [0.35, 0.72, 0.48];
    for (y, k) in ys.into_iter().zip(knobs) {
        painter.line_segment([Pos2::new(x1, y), Pos2::new(x2, y)], s);
        let kx = x1 + (x2 - x1) * k;
        painter.circle_filled(Pos2::new(kx, y), 2.3, color);
    }
}

/// Crisp lightning bolt icon for fast connect buttons.
pub fn paint_bolt_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let w = rect.width();
    let h = rect.height();
    let l = rect.left();
    let t = rect.top();
    let pts = vec![
        Pos2::new(l + w * 0.58, t + h * 0.08),
        Pos2::new(l + w * 0.22, t + h * 0.55),
        Pos2::new(l + w * 0.50, t + h * 0.55),
        Pos2::new(l + w * 0.40, t + h * 0.92),
        Pos2::new(l + w * 0.78, t + h * 0.44),
        Pos2::new(l + w * 0.50, t + h * 0.44),
    ];
    painter.add(egui::Shape::convex_polygon(pts[0..3].to_vec(), color, Stroke::NONE));
    painter.add(egui::Shape::convex_polygon(pts[3..6].to_vec(), color, Stroke::NONE));
}

/// Crisp minimalist pencil / edit icon.
pub fn paint_edit_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let s = Stroke::new(1.4_f32, color);
    let l = rect.left();
    let t = rect.top();
    let w = rect.width();
    let h = rect.height();
    // Diagonal pen body
    painter.line_segment(
        [Pos2::new(l + w * 0.22, t + h * 0.78), Pos2::new(l + w * 0.75, t + h * 0.25)],
        Stroke::new(2.0_f32, color),
    );
    // Tiny nib tip
    painter.circle_filled(Pos2::new(l + w * 0.20, t + h * 0.80), 1.3, color);
    // Subtle baseline
    painter.line_segment(
        [Pos2::new(l + w * 0.45, t + h * 0.84), Pos2::new(l + w * 0.84, t + h * 0.84)],
        s,
    );
}

/// Crisp diagonal X close / delete icon.
pub fn paint_close_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let s = Stroke::new(1.6_f32, color);
    let pad = rect.width() * 0.24;
    painter.line_segment(
        [
            Pos2::new(rect.left() + pad, rect.top() + pad),
            Pos2::new(rect.right() - pad, rect.bottom() - pad),
        ],
        s,
    );
    painter.line_segment(
        [
            Pos2::new(rect.right() - pad, rect.top() + pad),
            Pos2::new(rect.left() + pad, rect.bottom() - pad),
        ],
        s,
    );
}

/// Crisp overlapping-sheets copy icon.
pub fn paint_copy_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let s = Stroke::new(1.4_f32, color);
    let w = rect.width();
    let h = rect.height();
    let back = Rect::from_min_max(
        Pos2::new(rect.left() + w * 0.14, rect.top() + h * 0.14),
        Pos2::new(rect.left() + w * 0.68, rect.top() + h * 0.68),
    );
    let front = Rect::from_min_max(
        Pos2::new(rect.left() + w * 0.34, rect.top() + h * 0.34),
        Pos2::new(rect.right() - w * 0.12, rect.bottom() - h * 0.12),
    );
    painter.rect_stroke(back, 2.0, Stroke::new(1.2_f32, Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 150)));
    painter.rect_stroke(front, 2.0, s);
}

/// Crisp speaker icon (with waves when unmuted, slash when muted).
pub fn paint_speaker_icon(painter: &egui::Painter, rect: Rect, color: Color32, muted: bool) {
    let l = rect.left();
    let t = rect.top();
    let w = rect.width();
    let h = rect.height();
    // Speaker cone polygon
    let cone = vec![
        Pos2::new(l + w * 0.16, t + h * 0.38),
        Pos2::new(l + w * 0.36, t + h * 0.38),
        Pos2::new(l + w * 0.56, t + h * 0.20),
        Pos2::new(l + w * 0.56, t + h * 0.80),
        Pos2::new(l + w * 0.36, t + h * 0.62),
        Pos2::new(l + w * 0.16, t + h * 0.62),
    ];
    painter.add(egui::Shape::convex_polygon(cone, color, Stroke::NONE));

    if muted {
        let s = Stroke::new(1.6_f32, Color32::from_rgb(248, 113, 113));
        painter.line_segment(
            [Pos2::new(l + w * 0.66, t + h * 0.34), Pos2::new(l + w * 0.88, t + h * 0.66)],
            s,
        );
        painter.line_segment(
            [Pos2::new(l + w * 0.88, t + h * 0.34), Pos2::new(l + w * 0.66, t + h * 0.66)],
            s,
        );
    } else {
        let s = Stroke::new(1.4_f32, color);
        painter.line_segment(
            [Pos2::new(l + w * 0.68, t + h * 0.36), Pos2::new(l + w * 0.68, t + h * 0.64)],
            s,
        );
        painter.line_segment(
            [Pos2::new(l + w * 0.82, t + h * 0.25), Pos2::new(l + w * 0.82, t + h * 0.75)],
            s,
        );
    }
}

/// Crisp fullscreen expand / compress corner brackets icon.
pub fn paint_fullscreen_icon(painter: &egui::Painter, rect: Rect, color: Color32, is_fullscreen: bool) {
    let s = Stroke::new(1.5_f32, color);
    let pad = rect.width() * 0.18;
    let len = rect.width() * 0.24;
    let l = rect.left() + pad;
    let r = rect.right() - pad;
    let t = rect.top() + pad;
    let b = rect.bottom() - pad;

    if !is_fullscreen {
        // Outward corner brackets
        painter.line_segment([Pos2::new(l, t + len), Pos2::new(l, t)], s);
        painter.line_segment([Pos2::new(l, t), Pos2::new(l + len, t)], s);

        painter.line_segment([Pos2::new(r - len, t), Pos2::new(r, t)], s);
        painter.line_segment([Pos2::new(r, t), Pos2::new(r, t + len)], s);

        painter.line_segment([Pos2::new(l, b - len), Pos2::new(l, b)], s);
        painter.line_segment([Pos2::new(l, b), Pos2::new(l + len, b)], s);

        painter.line_segment([Pos2::new(r - len, b), Pos2::new(r, b)], s);
        painter.line_segment([Pos2::new(r, b), Pos2::new(r, b - len)], s);
    } else {
        // Inward corner brackets
        painter.line_segment([Pos2::new(l + len, t), Pos2::new(l + len, t + len)], s);
        painter.line_segment([Pos2::new(l, t + len), Pos2::new(l + len, t + len)], s);

        painter.line_segment([Pos2::new(r - len, t), Pos2::new(r - len, t + len)], s);
        painter.line_segment([Pos2::new(r, t + len), Pos2::new(r - len, t + len)], s);

        painter.line_segment([Pos2::new(l + len, b), Pos2::new(l + len, b - len)], s);
        painter.line_segment([Pos2::new(l, b - len), Pos2::new(l + len, b - len)], s);

        painter.line_segment([Pos2::new(r - len, b), Pos2::new(r - len, b - len)], s);
        painter.line_segment([Pos2::new(r, b - len), Pos2::new(r - len, b - len)], s);
    }
}

/// Crisp chevron up/down icon for collapsing HUD.
pub fn paint_chevron_icon(painter: &egui::Painter, rect: Rect, color: Color32, up: bool) {
    let s = Stroke::new(1.6_f32, color);
    let cx = rect.center().x;
    let cy = rect.center().y;
    let dx = rect.width() * 0.26;
    let dy = rect.height() * 0.16;
    let (tip_y, wing_y) = if up { (cy - dy, cy + dy) } else { (cy + dy, cy - dy) };
    painter.line_segment([Pos2::new(cx - dx, wing_y), Pos2::new(cx, tip_y)], s);
    painter.line_segment([Pos2::new(cx, tip_y), Pos2::new(cx + dx, wing_y)], s);
}

/// Paint a rich atmospheric abstract desktop wallpaper poster (fallback when no live screenshot exists yet).
pub fn paint_device_poster_art(painter: &egui::Painter, rect: Rect, online: bool) {
    let tl = if online {
        Color32::from_rgb(16, 36, 72)
    } else {
        Color32::from_rgb(20, 25, 36)
    };
    let tr = if online {
        Color32::from_rgb(30, 28, 68)
    } else {
        Color32::from_rgb(17, 21, 31)
    };
    let bl = Color32::from_rgb(12, 17, 28);
    let br = if online {
        Color32::from_rgb(12, 40, 44)
    } else {
        Color32::from_rgb(14, 18, 26)
    };

    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), tl);
    mesh.colored_vertex(rect.right_top(), tr);
    mesh.colored_vertex(rect.right_bottom(), br);
    mesh.colored_vertex(rect.left_bottom(), bl);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));

    // Subtle geometric perspective grid lines
    let grid_col = if online {
        Color32::from_rgba_unmultiplied(125, 195, 255, 14)
    } else {
        Color32::from_rgba_unmultiplied(148, 163, 184, 9)
    };
    let step = 28.0;
    let mut x = rect.left() + step;
    while x < rect.right() {
        painter.line_segment([Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())], Stroke::new(1.0_f32, grid_col));
        x += step;
    }
    let mut y = rect.top() + step;
    while y < rect.bottom() {
        painter.line_segment([Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)], Stroke::new(1.0_f32, grid_col));
        y += step;
    }

    // Soft dual aurora orbs
    painter.circle_filled(
        Pos2::new(rect.left() + rect.width() * 0.30, rect.center().y - 6.0),
        rect.height() * 0.56,
        if online {
            Color32::from_rgba_unmultiplied(56, 189, 248, 28)
        } else {
            Color32::from_rgba_unmultiplied(100, 116, 139, 14)
        },
    );
    painter.circle_filled(
        Pos2::new(rect.right() - rect.width() * 0.25, rect.center().y + 12.0),
        rect.height() * 0.50,
        if online {
            Color32::from_rgba_unmultiplied(99, 102, 241, 24)
        } else {
            Color32::from_rgba_unmultiplied(71, 85, 105, 12)
        },
    );

    // Stylized floating glass desktop silhouette
    let win_w = (rect.width() * 0.46).min(148.0);
    let win_h = (rect.height() * 0.56).min(76.0);
    let win_rect = Rect::from_center_size(
        Pos2::new(rect.center().x, rect.center().y + 4.0),
        Vec2::new(win_w, win_h),
    );
    painter.rect_filled(win_rect, 7.0, Color32::from_rgba_unmultiplied(10, 14, 24, 210));
    painter.rect_stroke(
        win_rect,
        7.0,
        Stroke::new(
            1.0_f32,
            if online {
                Color32::from_rgba_unmultiplied(96, 165, 250, 110)
            } else {
                Color32::from_rgba_unmultiplied(100, 116, 139, 60)
            },
        ),
    );

    // Titlebar traffic lights + miniature UI skeleton
    let dot_y = win_rect.top() + 9.0;
    for (i, col) in [
        Color32::from_rgba_unmultiplied(248, 113, 113, 195),
        Color32::from_rgba_unmultiplied(251, 191, 36, 195),
        Color32::from_rgba_unmultiplied(52, 211, 153, 195),
    ]
    .into_iter()
    .enumerate()
    {
        painter.circle_filled(Pos2::new(win_rect.left() + 10.0 + i as f32 * 7.5, dot_y), 2.1, col);
    }
    let bar_col = Color32::from_rgba_unmultiplied(148, 163, 184, 58);
    painter.rect_filled(
        Rect::from_min_size(Pos2::new(win_rect.left() + 11.0, win_rect.top() + 22.0), Vec2::new(win_w * 0.48, 5.5)),
        2.5,
        if online { Color32::from_rgba_unmultiplied(56, 189, 248, 115) } else { bar_col },
    );
    painter.rect_filled(
        Rect::from_min_size(Pos2::new(win_rect.left() + 11.0, win_rect.top() + 33.0), Vec2::new(win_w * 0.74, 4.5)),
        2.0,
        bar_col,
    );
    painter.rect_filled(
        Rect::from_min_size(Pos2::new(win_rect.left() + 11.0, win_rect.top() + 44.0), Vec2::new(win_w * 0.58, 4.5)),
        2.0,
        bar_col,
    );
    // Tiny taskbar dock bar at bottom of silhouette
    painter.rect_filled(
        Rect::from_center_size(
            Pos2::new(win_rect.center().x, win_rect.bottom() - 7.0),
            Vec2::new(win_w * 0.36, 3.5),
        ),
        2.0,
        Color32::from_rgba_unmultiplied(148, 163, 184, 85),
    );
}
