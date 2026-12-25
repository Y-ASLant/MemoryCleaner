use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;

use image::{ImageFormat, Rgba, RgbaImage, imageops};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=App.ico");
    println!("cargo:rerun-if-changed=App.png");
    println!("cargo:rerun-if-changed=Cargo.toml");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
    let png = fs::read("App.png")?;
    let source = match image::load_from_memory_with_format(&png, ImageFormat::Png) {
        Ok(img) => img
            .resize(32, 32, imageops::FilterType::Lanczos3)
            .into_rgba8(),
        Err(_) => fallback_icon_rgba(),
    };

    // 托盘只需要四帧小图，不把原图和缩放逻辑带入可执行文件。
    let mut frames = File::create(out_dir.join("tray.rgba"))?;
    frames.write_all(&source)?;
    frames.write_all(&imageops::rotate90(&source))?;
    frames.write_all(&imageops::rotate180(&source))?;
    frames.write_all(&imageops::rotate270(&source))?;

    winres::WindowsResource::new()
        .set_icon("App.ico")
        .compile()?;
    Ok(())
}

fn fallback_icon_rgba() -> RgbaImage {
    RgbaImage::from_fn(16, 16, |x, y| {
        let dx = x as f32 - 7.5;
        let dy = y as f32 - 7.5;
        if dx * dx + dy * dy < 49.0 {
            Rgba([39, 174, 96, 255])
        } else {
            Rgba([0; 4])
        }
    })
}
