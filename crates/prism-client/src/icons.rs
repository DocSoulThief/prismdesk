//! Hand-crafted crisp vector icons drawn via `egui::Painter` (zero ugly OS emojis or missing glyphs).

use egui::{Color32, Pos2, Rect, Stroke, Vec2};

/// Paint the signature PrismDesk geometric prism emblem (cyan -> electric blue -> violet).
pub fn paint_prism_logo(painter: &egui::Painter, rect: Rect) {
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.46;

    // Soft outer glow
    painter.circle_filled(c, r * 1.12, Color32::from_rgba_unmultiplied(59, 130, 246, 26));

    // Rounded dark-glass badge background
    painter.rect_filled(rect, 8.0, Color32::from_rgb(19, 27, 45));
    painter.rect_stroke(
        rect,
        8.0,
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(99, 162, 255, 110)),
    );

    // Geometric prism triangle (left cyan facet + right blue/indigo facet)
    let top = Pos2::new(c.x, c.y - r * 0.68);
    let bl = Pos2::new(c.x - r * 0.66, c.y + r * 0.56);
    let br = Pos2::new(c.x + r * 0.66, c.y + r * 0.56);
    let mid_b = Pos2::new(c.x, c.y + r * 0.56);

    painter.add(egui::Shape::convex_polygon(
        vec![top, bl, mid_b],
        Color32::from_rgb(56, 189, 248), // sky cyan
        Stroke::NONE,
    ));
    painter.add(egui::Shape::convex_polygon(
        vec![top, mid_b, br],
        Color32::from_rgb(99, 102, 241), // indigo violet
        Stroke::NONE,
    ));
    // Crisp specular highlight ridge
    painter.line_segment(
        [top, mid_b],
        Stroke::new(1.2_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 190)),
    );
}

/// Crisp minimalist monitor icon.
pub fn paint_monitor_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let s = Stroke::new(1.6_f32, color);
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
            Pos2::new(cx - rect.width() * 0.24, rect.bottom() - 2.0),
            Pos2::new(cx + rect.width() * 0.24, rect.bottom() - 2.0),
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
    painter.circle_stroke(c, r * 0.56, Stroke::new(1.3_f32, Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 190)));
    painter.circle_stroke(c, r, s);
}

/// Crisp sliders / settings icon.
pub fn paint_sliders_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let s = Stroke::new(1.5_f32, color);
    let x1 = rect.left() + 2.0;
    let x2 = rect.right() - 2.0;
    let ys = [
        rect.top() + rect.height() * 0.26,
        rect.center().y,
        rect.bottom() - rect.height() * 0.26,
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

/// Paint a decorative desktop preview poster header for UU-Remote-style device cards.
pub fn paint_device_poster_art(painter: &egui::Painter, rect: Rect, online: bool) {
    // Rich diagonal gradient mesh background (deep midnight -> subtle indigo/emerald accent)
    let tl = if online {
        Color32::from_rgb(17, 34, 64)
    } else {
        Color32::from_rgb(20, 24, 34)
    };
    let tr = if online {
        Color32::from_rgb(24, 29, 58)
    } else {
        Color32::from_rgb(17, 21, 30)
    };
    let bl = Color32::from_rgb(14, 19, 30);
    let br = if online {
        Color32::from_rgb(13, 35, 38)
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

    // Subtle decorative ambient glow circle in poster center
    let glow_col = if online {
        Color32::from_rgba_unmultiplied(56, 189, 248, 22)
    } else {
        Color32::from_rgba_unmultiplied(100, 116, 139, 14)
    };
    painter.circle_filled(
        Pos2::new(rect.center().x, rect.center().y + 4.0),
        rect.height() * 0.58,
        glow_col,
    );

    // Minimalist stylized floating desktop silhouette inside poster
    let win_w = (rect.width() * 0.44).min(130.0);
    let win_h = (rect.height() * 0.56).min(64.0);
    let win_rect = Rect::from_center_size(
        Pos2::new(rect.center().x, rect.center().y + 4.0),
        Vec2::new(win_w, win_h),
    );
    painter.rect_filled(
        win_rect,
        6.0,
        Color32::from_rgba_unmultiplied(11, 15, 25, 195),
    );
    painter.rect_stroke(
        win_rect,
        6.0,
        Stroke::new(
            1.0_f32,
            if online {
                Color32::from_rgba_unmultiplied(96, 165, 250, 95)
            } else {
                Color32::from_rgba_unmultiplied(100, 116, 139, 55)
            },
        ),
    );

    // Tiny decorative titlebar dots + abstract code/UI bars inside miniature desktop
    let dot_y = win_rect.top() + 8.0;
    for (i, col) in [
        Color32::from_rgba_unmultiplied(248, 113, 113, 180),
        Color32::from_rgba_unmultiplied(251, 191, 36, 180),
        Color32::from_rgba_unmultiplied(52, 211, 153, 180),
    ]
    .into_iter()
    .enumerate()
    {
        painter.circle_filled(Pos2::new(win_rect.left() + 9.0 + i as f32 * 7.0, dot_y), 2.0, col);
    }
    let bar_col = Color32::from_rgba_unmultiplied(148, 163, 184, 55);
    painter.rect_filled(
        Rect::from_min_size(
            Pos2::new(win_rect.left() + 10.0, win_rect.top() + 19.0),
            Vec2::new(win_w * 0.45, 5.0),
        ),
        2.5,
        if online {
            Color32::from_rgba_unmultiplied(56, 189, 248, 95)
        } else {
            bar_col
        },
    );
    painter.rect_filled(
        Rect::from_min_size(
            Pos2::new(win_rect.left() + 10.0, win_rect.top() + 29.0),
            Vec2::new(win_w * 0.72, 4.0),
        ),
        2.0,
        bar_col,
    );
    painter.rect_filled(
        Rect::from_min_size(
            Pos2::new(win_rect.left() + 10.0, win_rect.top() + 38.0),
            Vec2::new(win_w * 0.56, 4.0),
        ),
        2.0,
        bar_col,
    );
}
