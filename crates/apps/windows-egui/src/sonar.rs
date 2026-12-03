use eframe::egui;
use hls_player::MediaInfo;
use windows_egui::playback::Phase;

use crate::theme;

pub fn paint_background(ui: &mut egui::Ui, rect: egui::Rect) {
    let painter = ui.painter();
    for index in 0..48 {
        let t = index as f32 / 47.0;
        let y = rect.top() + rect.height() * index as f32 / 48.0;
        let strip = egui::Rect::from_min_max(
            egui::pos2(rect.left(), y),
            egui::pos2(
                rect.right(),
                rect.top() + rect.height() * (index + 1) as f32 / 48.0 + 1.0,
            ),
        );
        painter.rect_filled(
            strip,
            0.0,
            egui::Color32::from_rgb(
                (6.0 - 4.0 * t) as u8,
                (21.0 - 14.0 * t) as u8,
                (34.0 - 22.0 * t) as u8,
            ),
        );
    }

    let grid_stroke =
        egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(74, 123, 145, 14));
    for index in 1..12 {
        let x = rect.left() + rect.width() * index as f32 / 12.0;
        painter.line_segment(
            [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
            grid_stroke,
        );
    }
    for index in 1..8 {
        let y = rect.top() + rect.height() * index as f32 / 8.0;
        painter.line_segment(
            [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
            grid_stroke,
        );
    }

    let center = egui::pos2(
        rect.right() - rect.width() * 0.12,
        rect.bottom() + rect.height() * 0.08,
    );
    let arc_stroke =
        egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(72, 117, 139, 38));
    for radius_factor in [0.13, 0.23, 0.34, 0.46] {
        painter.circle_stroke(
            center,
            rect.width().max(rect.height()) * radius_factor,
            arc_stroke,
        );
    }

    let sweep = egui::Shape::convex_polygon(
        vec![
            center,
            egui::pos2(
                rect.right() - rect.width() * 0.08,
                rect.top() + rect.height() * 0.18,
            ),
            egui::pos2(
                rect.right() - rect.width() * 0.18,
                rect.bottom() - rect.height() * 0.05,
            ),
        ],
        egui::Color32::from_rgba_unmultiplied(103, 155, 183, 8),
        egui::Stroke::NONE,
    );
    painter.add(sweep);

    for (path_index, alpha) in [(0, 90), (1, 65), (2, 45)] {
        let y = rect.top() + rect.height() * (0.64 + path_index as f32 * 0.045);
        let points = (0..=12)
            .map(|step| {
                let x = rect.left() + rect.width() * step as f32 / 12.0;
                let wave = ((step as f32 * 0.9 + path_index as f32).sin() * 24.0)
                    + ((step as f32 * 0.31).cos() * 14.0);
                egui::pos2(x, y + wave)
            })
            .collect::<Vec<_>>();
        painter.add(egui::Shape::line(
            points,
            egui::Stroke::new(
                1.0,
                egui::Color32::from_rgba_unmultiplied(49, 92, 115, alpha),
            ),
        ));
    }

    let target = egui::pos2(
        rect.left() + rect.width() * 0.38,
        rect.top() + rect.height() * 0.38,
    );
    let target_stroke = egui::Stroke::new(
        1.0,
        egui::Color32::from_rgba_unmultiplied(106, 157, 183, 120),
    );
    painter.add(egui::Shape::closed_line(
        vec![
            target + egui::vec2(0.0, -12.0),
            target + egui::vec2(12.0, 0.0),
            target + egui::vec2(0.0, 12.0),
            target + egui::vec2(-12.0, 0.0),
        ],
        target_stroke,
    ));
    painter.circle_stroke(target, 25.0, target_stroke);
    painter.line_segment(
        [
            target + egui::vec2(-35.0, 0.0),
            target + egui::vec2(-18.0, 0.0),
        ],
        target_stroke,
    );
    painter.line_segment(
        [
            target + egui::vec2(18.0, 0.0),
            target + egui::vec2(35.0, 0.0),
        ],
        target_stroke,
    );
    painter.line_segment(
        [
            target + egui::vec2(0.0, -35.0),
            target + egui::vec2(0.0, -18.0),
        ],
        target_stroke,
    );
    painter.line_segment(
        [
            target + egui::vec2(0.0, 18.0),
            target + egui::vec2(0.0, 35.0),
        ],
        target_stroke,
    );
    painter.text(
        target + egui::vec2(-38.0, 48.0),
        egui::Align2::LEFT_CENTER,
        "CONTACT 03",
        egui::FontId::monospace(10.0),
        egui::Color32::from_rgba_unmultiplied(96, 137, 158, 120),
    );

    paint_rov(
        painter,
        egui::pos2(
            rect.left() + rect.width() * 0.70,
            rect.top() + rect.height() * 0.43,
        ),
    );
    paint_particles(painter, rect);
    paint_viewfinder(painter, rect);
}

fn paint_rov(painter: &egui::Painter, center: egui::Pos2) {
    let body = egui::Rect::from_center_size(center, egui::vec2(92.0, 44.0));
    painter.rect_filled(
        body,
        4.0,
        egui::Color32::from_rgba_unmultiplied(10, 28, 40, 230),
    );
    painter.rect_stroke(
        body,
        4.0,
        egui::Stroke::new(
            1.2,
            egui::Color32::from_rgba_unmultiplied(71, 119, 142, 180),
        ),
        egui::StrokeKind::Inside,
    );
    let sensor =
        egui::Rect::from_min_size(body.min + egui::vec2(13.0, -17.0), egui::vec2(52.0, 16.0));
    painter.rect_filled(
        sensor,
        2.0,
        egui::Color32::from_rgba_unmultiplied(11, 32, 45, 240),
    );
    painter.rect_stroke(
        sensor,
        2.0,
        egui::Stroke::new(
            1.0,
            egui::Color32::from_rgba_unmultiplied(63, 108, 131, 170),
        ),
        egui::StrokeKind::Inside,
    );

    for (offset, beam_end) in [(-4.0, -150.0), (48.0, -72.0)] {
        let start = body.min + egui::vec2(offset + 28.0, 34.0);
        let end = body.min + egui::vec2(beam_end, 168.0);
        painter.line_segment(
            [start, end],
            egui::Stroke::new(
                11.0,
                egui::Color32::from_rgba_unmultiplied(95, 148, 175, 24),
            ),
        );
        painter.line_segment(
            [start, end],
            egui::Stroke::new(
                1.0,
                egui::Color32::from_rgba_unmultiplied(141, 189, 210, 32),
            ),
        );
    }

    for x in [body.left() + 16.0, body.right() - 18.0] {
        painter.circle_filled(
            egui::pos2(x, body.center().y),
            4.5,
            egui::Color32::from_rgba_unmultiplied(135, 184, 208, 210),
        );
    }
    painter.text(
        body.min + egui::vec2(16.0, 62.0),
        egui::Align2::LEFT_CENTER,
        "ROV-07",
        egui::FontId::monospace(10.0),
        egui::Color32::from_rgba_unmultiplied(94, 133, 153, 170),
    );
}

fn paint_particles(painter: &egui::Painter, rect: egui::Rect) {
    let points = [
        (0.14, 0.23),
        (0.20, 0.55),
        (0.32, 0.36),
        (0.40, 0.80),
        (0.52, 0.24),
        (0.62, 0.51),
        (0.74, 0.28),
        (0.83, 0.68),
        (0.92, 0.39),
        (0.47, 0.56),
        (0.26, 0.83),
        (0.68, 0.81),
    ];
    for (index, (x, y)) in points.iter().enumerate() {
        let alpha = 26 + (index % 4) * 8;
        painter.circle_filled(
            egui::pos2(
                rect.left() + rect.width() * x,
                rect.top() + rect.height() * y,
            ),
            0.8 + (index % 3) as f32 * 0.2,
            egui::Color32::from_rgba_unmultiplied(159, 196, 210, alpha as u8),
        );
    }
}

fn paint_viewfinder(painter: &egui::Painter, rect: egui::Rect) {
    let inset = 26.0;
    let length = 36.0;
    let stroke = egui::Stroke::new(
        1.2,
        egui::Color32::from_rgba_unmultiplied(81, 127, 148, 110),
    );
    for (x, x_direction) in [(rect.left() + inset, 1.0), (rect.right() - inset, -1.0)] {
        for (y, y_direction) in [(rect.top() + inset, 1.0), (rect.bottom() - inset, -1.0)] {
            painter.line_segment(
                [egui::pos2(x, y), egui::pos2(x + length * x_direction, y)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(x, y), egui::pos2(x, y + length * y_direction)],
                stroke,
            );
        }
    }
}

pub struct OverlayContent<'a> {
    pub channel_number: Option<u32>,
    pub channel_name: &'a str,
    pub protocol: &'a str,
    pub source_index: usize,
    pub media: Option<MediaInfo>,
    pub phase: Phase,
    pub has_error: bool,
}

pub fn paint_overlay(ui: &mut egui::Ui, rect: egui::Rect, content: OverlayContent<'_>) {
    let OverlayContent {
        channel_number,
        channel_name,
        protocol,
        source_index,
        media,
        phase,
        has_error,
    } = content;
    let painter = ui.painter();
    paint_scrim(painter, rect);
    let top_left = rect.min + egui::vec2(32.0, 28.0);
    let id = channel_number.map_or_else(|| "CH ---".to_owned(), |number| format!("CH {number:03}"));
    shadow_text(
        painter,
        top_left,
        egui::Align2::LEFT_TOP,
        format!("{id} - {channel_name}"),
        egui::FontId::monospace(11.0),
        theme::ACCENT,
    );
    let spec = media.map_or_else(
        || "等待媒体参数".to_owned(),
        |info| {
            let raw_codec = info.video_codec.as_deref().unwrap_or("--");
            let codec =
                if raw_codec.contains("264") || raw_codec.to_ascii_lowercase().contains("avc") {
                    "H.264"
                } else {
                    raw_codec
                };
            let mut parts = vec![codec.to_owned()];
            if let (Some(width), Some(height)) = (info.video_width, info.video_height) {
                parts.push(format!("{width}×{height}"));
            }
            if let Some(fps) = info.video_fps {
                parts.push(format!("{fps:.3} fps"));
            }
            parts.join("  ")
        },
    );
    shadow_text(
        painter,
        top_left + egui::vec2(0.0, 22.0),
        egui::Align2::LEFT_TOP,
        spec,
        egui::FontId::monospace(11.0),
        theme::MUTED,
    );

    let status = match (phase, has_error) {
        (Phase::Playing, _) => "PLAYING",
        (_, true) => "NO SIGNAL",
        (Phase::Idle, _) => "STANDBY",
        _ => "LINKING",
    };
    shadow_text(
        painter,
        rect.max - egui::vec2(30.0, 34.0),
        egui::Align2::RIGHT_BOTTOM,
        format!("{status}   SRC {:02}   {protocol}", source_index + 1),
        egui::FontId::monospace(10.0),
        theme::MUTED,
    );
}

fn paint_scrim(painter: &egui::Painter, rect: egui::Rect) {
    gradient_rect(
        painter,
        egui::Rect::from_min_max(rect.min, egui::pos2(rect.right(), rect.top() + 160.0)),
        egui::Color32::from_black_alpha(170),
        egui::Color32::TRANSPARENT,
    );
    gradient_rect(
        painter,
        egui::Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - 96.0), rect.max),
        egui::Color32::TRANSPARENT,
        egui::Color32::from_black_alpha(110),
    );
}

fn gradient_rect(
    painter: &egui::Painter,
    rect: egui::Rect,
    top: egui::Color32,
    bottom: egui::Color32,
) {
    let mut mesh = egui::epaint::Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
}

fn shadow_text(
    painter: &egui::Painter,
    position: egui::Pos2,
    align: egui::Align2,
    text: impl ToString,
    font: egui::FontId,
    color: egui::Color32,
) {
    let text = text.to_string();
    painter.text(
        position + egui::vec2(1.0, 1.0),
        align,
        text.clone(),
        font.clone(),
        egui::Color32::from_black_alpha(200),
    );
    painter.text(position, align, text, font, color);
}
