use std::path::PathBuf;

use image::imageops::{FilterType, resize, rotate90};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=App.ico");
    println!("cargo:rerun-if-changed=App.png");
    println!("cargo:rerun-if-changed=Cargo.toml");

    let mut res = winresource::WindowsResource::new();
    res.set_icon("App.ico");

    // 资源 1 是应用图标。托盘四帧在构建期生成，避免把图片解码器链接进 exe。
    let out = PathBuf::from(std::env::var("OUT_DIR")?);
    let source = image::open("App.png")?.into_rgba8();
    let mut frame = resize(&source, 32, 32, FilterType::CatmullRom);
    for pixel in frame.pixels_mut() {
        // 保持原有二值透明边缘，避免小尺寸托盘图标出现黑角。
        if pixel[3] < 128 {
            pixel.0 = [0; 4];
        } else {
            pixel[3] = 255;
        }
    }
    for id in 2..=5 {
        if id > 2 {
            frame = rotate90(&frame);
        }
        let path = out.join(format!("tray-{id}.ico"));
        frame.save(&path)?;
        res.set_icon_with_id(&path.to_string_lossy(), &id.to_string());
    }
    res.compile()?;
    Ok(())
}
