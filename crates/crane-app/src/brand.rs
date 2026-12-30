//! Brand identity for Crane: name and embedded application icon.

use eframe::egui;

pub const NAME: &str = "Crane";
const ICON: &[u8] = include_bytes!("../assets/CraneIcon.ico");

fn icon_rgba() -> image::RgbaImage {
    image::load_from_memory_with_format(ICON, image::ImageFormat::Ico)
        .expect("embedded Crane icon")
        .to_rgba8()
}

/// Window/taskbar icon (64 px, scaled by Windows when needed).
pub fn window_icon() -> Option<winit::window::Icon> {
    let mut rgba = icon_rgba();
    if rgba.width() > 64 || rgba.height() > 64 {
        rgba = image::imageops::resize(&rgba, 64, 64, image::imageops::FilterType::Lanczos3);
    }
    let (w, h) = rgba.dimensions();
    winit::window::Icon::from_rgba(rgba.into_raw(), w, h).ok()
}

/// Texture for the custom title bar mark.
pub fn texture(ctx: &egui::Context) -> egui::TextureHandle {
    let rgba = icon_rgba();
    let (w, h) = rgba.dimensions();
    let image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw());
    ctx.load_texture("crane-brand", image, egui::TextureOptions::LINEAR)
}
