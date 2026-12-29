#[cfg(all(windows, feature = "gui"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use image::codecs::ico::{IcoEncoder, IcoFrame};
    use image::{ExtendedColorType, imageops::FilterType};
    use std::{env, fs::File, path::PathBuf};

    const LOGO: &str = "assets/tautog-icon-bridge.png";
    println!("cargo:rerun-if-changed={LOGO}");
    println!("cargo:rerun-if-changed=Cargo.toml");
    let source = image::open(LOGO)?;
    assert_eq!(source.width(), source.height(), "应用图标必须为正方形");
    let mut frames = Vec::new();
    for size in [16, 20, 24, 32, 40, 48, 64, 96, 128, 256] {
        let rgba = source
            .resize_exact(size, size, FilterType::Lanczos3)
            .into_rgba8();
        frames.push(IcoFrame::as_png(
            &rgba,
            size,
            size,
            ExtendedColorType::Rgba8,
        )?);
    }
    let icon = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("tautog.ico");
    IcoEncoder::new(File::create(&icon)?).encode_images(&frames)?;
    tauri_winres::WindowsResource::new()
        .set_icon(icon.to_str().unwrap())
        .set("ProductName", "无线终端 Tautog")
        .set("FileDescription", "无线终端")
        .set("OriginalFilename", "tautog-windows-amd64.exe")
        .set("CompanyName", "guanyue91141")
        .compile()?;
    Ok(())
}

#[cfg(not(all(windows, feature = "gui")))]
fn main() {}
