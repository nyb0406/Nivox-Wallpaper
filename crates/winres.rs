use std::{env, fs, path::PathBuf};

fn main() -> std::io::Result<()> {
    let assets =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("Cargo sets the manifest directory"))
            .join("../../assets/brand");
    let icon = assets.join("nivox_app.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let pkg_name = env!("CARGO_PKG_NAME");
        let (description, original_filename) = if pkg_name.contains("daemon") {
            ("Nivox Wallpaper Daemon", "nivox-daemon.exe")
        } else {
            ("Nivox Wallpaper Studio", "nivox-studio.exe")
        };
        let mut resources = winres::WindowsResource::new();
        let rc = env::var_os("PATH")
            .and_then(|paths| env::split_paths(&paths).find(|path| path.join("rc.exe").is_file()))
            .or_else(|| {
                let sdk =
                    PathBuf::from(env::var_os("ProgramFiles(x86)")?).join("Windows Kits/10/bin");
                let mut versions: Vec<_> = fs::read_dir(sdk)
                    .ok()?
                    .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                    .collect();
                versions.sort();
                versions
                    .into_iter()
                    .rev()
                    .map(|version| version.join("x64"))
                    .find(|path| path.join("rc.exe").is_file())
            });
        if let Some(rc) = rc {
            resources.set_toolkit_path(&rc.to_string_lossy());
        }
        resources
            .set_icon(&icon.to_string_lossy())
            .set("ProductName", "Nivox Wallpaper")
            .set("CompanyName", "Nivox")
            .set("LegalCopyright", "Copyright (c) 2026 Nayab")
            .set("FileDescription", description)
            .set("OriginalFilename", original_filename)
            .set("InternalName", original_filename);
        resources.compile()?;
    }
    Ok(())
}
