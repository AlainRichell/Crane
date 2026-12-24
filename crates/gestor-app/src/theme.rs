//! Light, dense, classic-tool look: neutral greys, white work surface, one
//! steel-blue accent, Segoe UI for text and Consolas for data.

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Shadow, Stroke, Vec2,
};
use gestor_core::DriverKind;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub struct Palette {
    pub panel: Color32,
    pub chrome: Color32,
    pub surface: Color32,
    pub window: Color32,
    pub control: Color32,
    pub control_hover: Color32,
    pub control_active: Color32,
    pub hover: Color32,
    pub selected: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub error: Color32,
}

pub fn palette() -> Palette {
    Palette {
        panel: Color32::from_rgb(0xF2, 0xF2, 0xF2),
        chrome: Color32::from_rgb(0xE8, 0xE8, 0xE8),
        surface: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        window: Color32::from_rgb(0xF6, 0xF6, 0xF6),
        control: Color32::from_rgb(0xEC, 0xEC, 0xEC),
        control_hover: Color32::from_rgb(0xE7, 0xF0, 0xFA),
        control_active: Color32::from_rgb(0xCF, 0xE0, 0xF3),
        hover: Color32::from_rgb(0xEA, 0xF2, 0xFB),
        selected: Color32::from_rgb(0xD3, 0xE4, 0xF6),
        border: Color32::from_rgb(0xC9, 0xC9, 0xC9),
        border_strong: Color32::from_rgb(0xA8, 0xA8, 0xA8),
        text: Color32::from_rgb(0x1C, 0x1C, 0x1C),
        muted: Color32::from_rgb(0x6A, 0x6A, 0x6A),
        accent: Color32::from_rgb(0x2F, 0x6F, 0xB5),
        error: Color32::from_rgb(0xB0, 0x2A, 0x2A),
    }
}

pub fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

pub fn bold_font(size: f32) -> FontId {
    FontId::new(size, semibold())
}

pub fn mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

pub fn engine_color(kind: DriverKind) -> Color32 {
    match kind {
        DriverKind::MySql => Color32::from_rgb(0x1F, 0x7A, 0x8C),
        DriverKind::PostgreSql => Color32::from_rgb(0x3D, 0x5A, 0x80),
        DriverKind::Sqlite => Color32::from_rgb(0x4F, 0x7A, 0x2E),
        DriverKind::SqlServer => Color32::from_rgb(0xA4, 0x4A, 0x2E),
    }
}

pub fn engine_code(kind: DriverKind) -> &'static str {
    match kind {
        DriverKind::MySql => "MY",
        DriverKind::PostgreSql => "PG",
        DriverKind::Sqlite => "SL",
        DriverKind::SqlServer => "MS",
    }
}

pub fn install(ctx: &egui::Context) {
    install_fonts(ctx);
    let p = palette();

    let mut v = egui::Visuals::light();
    v.panel_fill = p.panel;
    v.window_fill = p.window;
    v.window_stroke = Stroke::new(1.0, p.border_strong);
    v.window_corner_radius = CornerRadius::same(5);
    v.menu_corner_radius = CornerRadius::same(2);
    v.window_shadow = Shadow {
        offset: [0, 4],
        blur: 18,
        spread: 0,
        color: Color32::from_black_alpha(60),
    };
    v.popup_shadow = Shadow {
        offset: [0, 2],
        blur: 10,
        spread: 0,
        color: Color32::from_black_alpha(45),
    };
    v.extreme_bg_color = p.surface;
    v.faint_bg_color = p.panel;
    v.override_text_color = None;
    v.selection.bg_fill = p.selected;
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.hyperlink_color = p.accent;
    v.error_fg_color = p.error;

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = p.panel;
    w.noninteractive.weak_bg_fill = p.panel;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    w.noninteractive.corner_radius = CornerRadius::same(2);
    w.noninteractive.expansion = 0.0;

    w.inactive.bg_fill = p.control;
    w.inactive.weak_bg_fill = p.control;
    w.inactive.bg_stroke = Stroke::new(1.0, p.border_strong);
    w.inactive.fg_stroke = Stroke::new(1.0, p.text);
    w.inactive.corner_radius = CornerRadius::same(3);
    w.inactive.expansion = 0.0;

    w.hovered.bg_fill = p.control_hover;
    w.hovered.weak_bg_fill = p.control_hover;
    w.hovered.bg_stroke = Stroke::new(1.0, p.accent);
    w.hovered.fg_stroke = Stroke::new(1.0, p.text);
    w.hovered.corner_radius = CornerRadius::same(3);
    w.hovered.expansion = 0.0;

    w.active.bg_fill = p.control_active;
    w.active.weak_bg_fill = p.control_active;
    w.active.bg_stroke = Stroke::new(1.0, p.accent);
    w.active.fg_stroke = Stroke::new(1.0, p.text);
    w.active.corner_radius = CornerRadius::same(3);
    w.active.expansion = 0.0;

    w.open.bg_fill = p.control_hover;
    w.open.weak_bg_fill = p.control_hover;
    w.open.bg_stroke = Stroke::new(1.0, p.accent);
    w.open.fg_stroke = Stroke::new(1.0, p.text);
    w.open.corner_radius = CornerRadius::same(3);
    w.open.expansion = 0.0;

    ctx.set_theme(egui::Theme::Light);
    ctx.set_visuals_of(egui::Theme::Light, v.clone());
    // Keep the same palette if the toolkit ever flips the theme.
    ctx.set_visuals_of(egui::Theme::Dark, v);

    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = Vec2::new(6.0, 4.0);
        s.spacing.button_padding = Vec2::new(10.0, 4.0);
        s.spacing.interact_size = Vec2::new(40.0, 24.0);
        s.spacing.combo_width = 120.0;
        s.spacing.text_edit_width = 140.0;
        s.spacing.window_margin = egui::Margin::same(12);
        s.spacing.menu_margin = egui::Margin::same(4);
        // Zero every egui animation: hovers, popups, scrollbars and widget
        // state changes must apply on the same frame.
        s.animation_time = 0.0;
        // Snappy, classic wheel scroll: no animated glide.
        s.scroll_animation = egui::style::ScrollAnimation::none();
        // No edge fade gradients over scrolled content: they washed out the
        // pinned row-number gutter and the grid header while scrolling.
        s.spacing.scroll.fade.strength = 0.0;
        // Hard stop at the scroll limits: no rubber-band overscroll/bounce.
        s.spacing.scroll.kinetic.rubber_band = false;
        s.text_styles
            .insert(egui::TextStyle::Body, font(12.5));
        s.text_styles
            .insert(egui::TextStyle::Button, font(12.5));
        s.text_styles
            .insert(egui::TextStyle::Small, font(11.0));
        s.text_styles
            .insert(egui::TextStyle::Heading, bold_font(13.0));
        s.text_styles
            .insert(egui::TextStyle::Monospace, FontId::new(12.0, FontFamily::Monospace));
    });
}

fn install_fonts(ctx: &egui::Context) {
    let dir = std::path::Path::new(r"C:\Windows\Fonts");
    let mut defs = FontDefinitions::default();

    if let Ok(bytes) = std::fs::read(dir.join("segoeui.ttf")) {
        defs.font_data
            .insert("segoe-ui".into(), Arc::new(FontData::from_owned(bytes)));
        defs.families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe-ui".into());
    }
    if let Ok(bytes) = std::fs::read(dir.join("seguisb.ttf")) {
        defs.font_data
            .insert("segoe-ui-semibold".into(), Arc::new(FontData::from_owned(bytes)));
        let mut stack = vec!["segoe-ui-semibold".to_owned()];
        stack.extend(
            defs.families
                .get(&FontFamily::Proportional)
                .cloned()
                .unwrap_or_default(),
        );
        defs.families.insert(semibold(), stack);
    }
    if let Ok(bytes) = std::fs::read(dir.join("consola.ttf")) {
        defs.font_data
            .insert("consolas".into(), Arc::new(FontData::from_owned(bytes)));
        defs.families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "consolas".into());
    }

    ctx.set_fonts(defs);
}
