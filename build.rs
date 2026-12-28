use image::imageops::FilterType;
use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=logo.png");

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let ico_path = out_dir.join("lightmix_icon.ico");

    let logo_bytes = include_bytes!("logo.png");
    if let Ok(img) = image::load_from_memory(logo_bytes) {
        let resized = img.resize_exact(64, 64, FilterType::Lanczos3);
        let _ = resized.save_with_format(&ico_path, image::ImageFormat::Ico);
    }

    #[cfg(target_os = "windows")]
    if ico_path.exists() {
        let mut res = winres::WindowsResource::new();
        res.set_icon(ico_path.to_str().unwrap());
        let _ = res.compile();
    }
}
