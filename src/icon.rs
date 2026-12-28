use image::imageops::FilterType;
use std::sync::Arc;

const LOGO_PNG: &[u8] = include_bytes!("../logo.png");

fn load_logo_rgba(size: u32) -> Option<Vec<u8>> {
    let img = image::load_from_memory(LOGO_PNG).ok()?;
    let resized = img.resize_exact(size, size, FilterType::Lanczos3);
    Some(resized.to_rgba8().into_raw())
}

pub fn egui_icon_data() -> Arc<egui::IconData> {
    let rgba = load_logo_rgba(64).unwrap_or_else(|| vec![0u8; 64 * 64 * 4]);
    Arc::new(egui::IconData {
        rgba,
        width: 64,
        height: 64,
    })
}

pub fn create_tray_icon_image() -> Option<tray_icon::Icon> {
    let rgba = load_logo_rgba(32)?;
    tray_icon::Icon::from_rgba(rgba, 32, 32).ok()
}
