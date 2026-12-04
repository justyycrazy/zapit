use std::sync::Arc;

use eframe::egui;

pub const WINDOW_BG: egui::Color32 = egui::Color32::from_rgb(0x03, 0x08, 0x0D);
pub const PANEL_BG: egui::Color32 = egui::Color32::from_rgb(0x08, 0x11, 0x1A);
pub const SURFACE: egui::Color32 = egui::Color32::from_rgb(0x10, 0x23, 0x34);
pub const HOVER: egui::Color32 = egui::Color32::from_rgb(0x13, 0x2C, 0x40);
pub const SELECTED: egui::Color32 = egui::Color32::from_rgb(0x10, 0x27, 0x3A);
pub const BORDER: egui::Color32 = egui::Color32::from_rgb(0x1B, 0x33, 0x43);
pub const TEXT: egui::Color32 = egui::Color32::from_rgb(0xDC, 0xE9, 0xEF);
pub const MUTED: egui::Color32 = egui::Color32::from_rgb(0x80, 0x9A, 0xA8);
pub const DIM: egui::Color32 = egui::Color32::from_rgb(0x52, 0x6F, 0x7E);
pub const ACCENT: egui::Color32 = egui::Color32::from_rgb(0x82, 0xB4, 0xF0);
pub const ERROR: egui::Color32 = egui::Color32::from_rgb(0xDF, 0x91, 0x91);

pub fn apply(ctx: &egui::Context) {
    install_system_fonts(ctx);

    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style
        .text_styles
        .insert(egui::TextStyle::Body, egui::FontId::proportional(13.0));
    style
        .text_styles
        .insert(egui::TextStyle::Button, egui::FontId::proportional(13.0));
    style
        .text_styles
        .insert(egui::TextStyle::Small, egui::FontId::proportional(12.0));
    style
        .text_styles
        .insert(egui::TextStyle::Heading, egui::FontId::proportional(20.0));
    style
        .text_styles
        .insert(egui::TextStyle::Monospace, egui::FontId::monospace(12.0));
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    style.spacing.interact_size = egui::vec2(40.0, 30.0);
    style.spacing.menu_margin = egui::Margin::same(10);
    style.spacing.scroll.bar_width = 6.0;

    let mut visuals = egui::Visuals::dark();
    visuals.override_text_color = Some(TEXT);
    visuals.weak_text_color = Some(MUTED);
    visuals.panel_fill = WINDOW_BG;
    visuals.window_fill = PANEL_BG;
    visuals.extreme_bg_color = WINDOW_BG;
    visuals.faint_bg_color = SURFACE;
    visuals.hyperlink_color = ACCENT;
    visuals.warn_fg_color = ACCENT;
    visuals.error_fg_color = ERROR;
    visuals.selection = egui::style::Selection {
        bg_fill: SELECTED,
        stroke: egui::Stroke::new(1.0, TEXT),
    };
    visuals.widgets.noninteractive.bg_fill = PANEL_BG;
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT);
    visuals.widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
    visuals.widgets.inactive.bg_fill = SURFACE;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, BORDER);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT);
    visuals.widgets.hovered.weak_bg_fill = HOVER;
    visuals.widgets.hovered.bg_fill = HOVER;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.5, TEXT);
    visuals.widgets.active.weak_bg_fill = SELECTED;
    visuals.widgets.active.bg_fill = SELECTED;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.5, ACCENT);
    visuals.widgets.open.weak_bg_fill = SELECTED;
    visuals.widgets.open.bg_fill = SELECTED;
    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.corner_radius = egui::CornerRadius::same(4);
        widget.expansion = 0.0;
    }
    style.visuals = visuals;
    ctx.set_style_of(egui::Theme::Dark, style);
    ctx.set_theme(egui::Theme::Dark);
}

pub fn action_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_owned())
            .size(14.0)
            .strong()
            .color(ACCENT),
    )
    .fill(SURFACE)
    .corner_radius(egui::CornerRadius::same(1))
}

pub fn modal_frame() -> egui::Frame {
    egui::Frame::default()
        .fill(PANEL_BG)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(egui::CornerRadius::same(4))
        .inner_margin(egui::Margin::same(22))
}

fn install_system_fonts(ctx: &egui::Context) {
    let mut definitions = egui::FontDefinitions::default();
    let proportional = definitions
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default();
    // 系统字体目录由 %WINDIR% 给出（不假定装在 C:\Windows）。读取失败只
    // 影响对应字形回退，记一条告警即可。
    let fonts_dir = std::env::var_os("WINDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    for (name, file) in [
        ("zapit-microsoft-yahei", "msyh.ttc"),
        ("zapit-segoe-ui", "segoeui.ttf"),
    ] {
        let path = fonts_dir.join(file);
        match std::fs::read(&path) {
            Ok(bytes) => {
                definitions
                    .font_data
                    .insert(name.into(), Arc::new(egui::FontData::from_owned(bytes)));
                proportional.insert(0, name.into());
            }
            Err(e) => diagnostics::diag_warn!("读取系统字体失败 {}: {e}", path.display()),
        }
    }
    ctx.set_fonts(definitions);
}
