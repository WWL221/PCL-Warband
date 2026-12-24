//! 视觉风格：PCL 战团版蓝白配色、卡片、圆角与中文字体。

use std::sync::Arc;

use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, FontId, Frame, Margin, Stroke, TextStyle,
};

pub const HEADER: Color32 = Color32::from_rgb(22, 104, 214);
pub const HEADER_DEEP: Color32 = Color32::from_rgb(16, 72, 158);
pub const BG: Color32 = Color32::from_rgb(235, 242, 251);
pub const CARD: Color32 = Color32::from_rgb(255, 255, 255);
pub const SIDEBAR: Color32 = Color32::from_rgb(247, 250, 255);
pub const BORDER: Color32 = Color32::from_rgb(218, 227, 239);
pub const TEXT: Color32 = Color32::from_rgb(28, 39, 56);
pub const SUBTEXT: Color32 = Color32::from_rgb(106, 120, 139);
pub const ACCENT: Color32 = Color32::from_rgb(22, 104, 214);
pub const ACCENT_DARK: Color32 = Color32::from_rgb(14, 82, 178);
pub const ACCENT_LIGHT: Color32 = Color32::from_rgb(228, 239, 255);
pub const OK: Color32 = Color32::from_rgb(40, 150, 92);
pub const WARN: Color32 = Color32::from_rgb(204, 137, 24);
pub const ERROR: Color32 = Color32::from_rgb(206, 63, 60);

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Light);
    install_cjk_fonts(ctx);

    let mut style = (*ctx.style_of(egui::Theme::Light)).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 7.0);
    style.spacing.button_padding = egui::vec2(11.0, 6.0);
    style.spacing.interact_size.y = 28.0;
    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(24.0, FontFamily::Proportional),
    );
    style
        .text_styles
        .insert(TextStyle::Body, FontId::new(14.0, FontFamily::Proportional));
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(13.5, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Small,
        FontId::new(12.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(12.5, FontFamily::Monospace),
    );

    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = BG;
    visuals.window_fill = CARD;
    visuals.override_text_color = Some(TEXT);
    visuals.extreme_bg_color = Color32::from_rgb(250, 252, 255);
    visuals.faint_bg_color = Color32::from_rgb(242, 246, 252);
    visuals.selection.bg_fill = Color32::from_rgb(203, 226, 255);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT);
    visuals.hyperlink_color = ACCENT;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(205, 218, 235));
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, ACCENT);
    style.visuals = visuals;
    ctx.set_global_style(style);
}

fn install_cjk_fonts(ctx: &egui::Context) {
    const CANDIDATES: [&str; 7] = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\msyhbd.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\NotoSansSC-VF.ttf",
    ];
    for path in CANDIDATES {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mut fonts = FontDefinitions::default();
        // `.ttc`（如微软雅黑）是字体集合，index 0 是常规体。
        let data = FontData::from_owned(bytes);
        fonts.font_data.insert("cjk".to_owned(), Arc::new(data));
        if let Some(list) = fonts.families.get_mut(&FontFamily::Proportional) {
            list.insert(0, "cjk".to_owned());
        }
        if let Some(list) = fonts.families.get_mut(&FontFamily::Monospace) {
            list.push("cjk".to_owned());
        }
        ctx.set_fonts(fonts);
        return;
    }
}

pub fn card_frame() -> Frame {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(12)
        .inner_margin(Margin::same(16))
}

pub fn pill_frame(selected: bool) -> Frame {
    if selected {
        Frame::new()
            .fill(Color32::WHITE)
            .corner_radius(18)
            .inner_margin(Margin::symmetric(18, 6))
    } else {
        Frame::new()
            .fill(Color32::TRANSPARENT)
            .corner_radius(18)
            .inner_margin(Margin::symmetric(18, 6))
    }
}

pub fn level_color(level: crate::warband::CheckLevel) -> Color32 {
    match level {
        crate::warband::CheckLevel::Ok => OK,
        crate::warband::CheckLevel::Warn => WARN,
        crate::warband::CheckLevel::Fail => ERROR,
    }
}
