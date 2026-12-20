use std::{env, path::PathBuf};

const REQUIRED_BRAND_ASSETS: [&str; 5] = [
    "nivox_logo_512.png",
    "nivox_mark_512.png",
    "nivox_tray.png",
    "nivox_app.ico",
    "discord_icon.png",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Committed files under assets/brand/ are the source of truth; build.rs never writes into the repo tree.
    let brand = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../../assets/brand");
    for name in REQUIRED_BRAND_ASSETS {
        let asset = brand.join(name);
        println!("cargo:rerun-if-changed={}", asset.display());
        if !asset.is_file() {
            return Err(format!("Missing committed brand asset: {}", asset.display()).into());
        }
    }
    Ok(())
}
