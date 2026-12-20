use std::{env, fs, io::Cursor, path::PathBuf};

use image::{
    DynamicImage, ImageFormat, Rgba, RgbaImage,
    imageops::{self, FilterType},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let brand = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../../assets/brand");
    let logo_src = brand.join("nivox_logo.png");
    let discord_ico = brand.join("discord.ico");
    println!("cargo:rerun-if-changed={}", logo_src.display());
    println!("cargo:rerun-if-changed={}", discord_ico.display());

    let img = image::open(&logo_src)?;
    let (w, h) = (img.width(), img.height());

    // 1. Full official logo badge (512x512, keeps wordmark for large splash/README/empty state).
    let pad_x = (w as f32 * 0.088).round() as u32;
    let pad_y = (h as f32 * 0.088).round() as u32;
    let badge_w = w.saturating_sub(pad_x * 2).max(1);
    let badge_h = h.saturating_sub(pad_y * 2).max(1);
    let badge_crop = img.crop_imm(pad_x, pad_y, badge_w, badge_h);
    let logo_512 = badge_crop.resize_exact(512, 512, FilterType::Lanczos3);
    write_if_changed(brand.join("nivox_logo_512.png"), &encode_png(&logo_512)?)?;

    // 2. Emblem-only mark (512x512): tightly cropped to central folded N + orbit + sparkle (zero wordmark).
    let crop_x = (w as f32 * 0.195).round() as u32;
    let crop_y = (h as f32 * 0.175).round() as u32;
    let crop_w = (w as f32 * 0.61).round() as u32;
    let crop_h = (h as f32 * 0.445).round() as u32;
    let emblem = img.crop_imm(
        crop_x,
        crop_y,
        crop_w.min(w - crop_x),
        crop_h.min(h - crop_y),
    );
    let side = emblem.width().max(emblem.height());
    let mut square = RgbaImage::from_pixel(side, side, Rgba([12, 9, 20, 255]));
    let off_x = (side - emblem.width()) / 2;
    let off_y = (side - emblem.height()) / 2;
    imageops::overlay(
        &mut square,
        &emblem.to_rgba8(),
        i64::from(off_x),
        i64::from(off_y),
    );
    let emblem_sq = DynamicImage::ImageRgba8(square);

    let mut mark_512 = emblem_sq
        .resize_exact(512, 512, FilterType::Lanczos3)
        .to_rgba8();
    apply_rounded_corners(&mut mark_512, 96.0);
    write_if_changed(
        brand.join("nivox_mark_512.png"),
        &encode_png(&DynamicImage::ImageRgba8(mark_512))?,
    )?;

    // 3. System tray icon (32x32) from emblem-only mark.
    let mut tray_32 = emblem_sq
        .resize_exact(32, 32, FilterType::Lanczos3)
        .to_rgba8();
    apply_rounded_corners(&mut tray_32, 6.5);
    write_if_changed(
        brand.join("nivox_tray.png"),
        &encode_png(&DynamicImage::ImageRgba8(tray_32))?,
    )?;

    // 4. Multi-size Windows ICO: sharp emblem-only N mark for small sizes (16..48), full badge for large (64..256).
    let mut directory = ico::IconDir::new(ico::ResourceType::Icon);
    for size in [16u32, 24, 32, 48] {
        let mut small = emblem_sq
            .resize_exact(size, size, FilterType::Lanczos3)
            .to_rgba8();
        apply_rounded_corners(&mut small, (size as f32) * 0.20);
        let png_bytes = encode_png(&DynamicImage::ImageRgba8(small))?;
        let icon_img = ico::IconImage::read_png(Cursor::new(png_bytes))?;
        directory.add_entry(ico::IconDirEntry::encode(&icon_img)?);
    }
    for size in [64u32, 128, 256] {
        let large = badge_crop.resize_exact(size, size, FilterType::Lanczos3);
        let png_bytes = encode_png(&large)?;
        let icon_img = ico::IconImage::read_png(Cursor::new(png_bytes))?;
        directory.add_entry(ico::IconDirEntry::encode(&icon_img)?);
    }
    let mut ico_bytes = Vec::new();
    directory.write(&mut ico_bytes)?;
    write_if_changed(brand.join("nivox_app.ico"), &ico_bytes)?;

    // 5. Extract and Lanczos3-upscale custom Discord icon (discord.ico -> discord_icon.png 128x128).
    if discord_ico.is_file() {
        let icon_dir = ico::IconDir::read(fs::File::open(&discord_ico)?)?;
        if let Some(best) = icon_dir.entries().iter().max_by_key(|e| e.width()) {
            let decoded = best.decode()?;
            let rgba = RgbaImage::from_raw(
                decoded.width(),
                decoded.height(),
                decoded.rgba_data().to_vec(),
            )
            .ok_or("Invalid RGBA dimensions in discord.ico")?;
            let scaled = DynamicImage::ImageRgba8(rgba).resize_exact(128, 128, FilterType::Lanczos3);
            write_if_changed(brand.join("discord_icon.png"), &encode_png(&scaled)?)?;
        }
    }

    Ok(())
}

fn apply_rounded_corners(img: &mut RgbaImage, radius: f32) {
    let w = img.width() as f32;
    let h = img.height() as f32;
    let half_w = w * 0.5;
    let half_h = h * 0.5;
    for y in 0..img.height() {
        for x in 0..img.width() {
            let px = (x as f32 + 0.5 - half_w).abs() - (half_w - radius);
            let py = (y as f32 + 0.5 - half_h).abs() - (half_h - radius);
            let outside = (px.max(0.0).powi(2) + py.max(0.0).powi(2)).sqrt() - radius;
            if outside > 0.0 {
                let cov = (1.0 - outside).clamp(0.0, 1.0);
                let p = img.get_pixel_mut(x, y);
                p[3] = ((p[3] as f32) * cov).round() as u8;
            }
        }
    }
}

fn encode_png(img: &DynamicImage) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut bytes), ImageFormat::Png)?;
    Ok(bytes)
}

fn write_if_changed(path: PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    if fs::read(&path).ok().as_deref() != Some(bytes) {
        fs::write(path, bytes)?;
    }
    Ok(())
}
