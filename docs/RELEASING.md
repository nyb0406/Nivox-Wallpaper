# Releasing Nivox Wallpaper

Repeatable checklist for building, packaging, and publishing a Windows release (`vX.Y.Z`).

## 1. Version Bump

Update the version string (`X.Y.Z`) across:
1. `Cargo.toml` (`[workspace.package].version`)
2. `installer/Nivox-Wallpaper.iss` (`#define AppVersion "X.Y.Z"`)
3. `installer/README.txt` and `README.md` (download / portable `.zip` filename references)
4. Verify `crates/winres.rs` reads the Cargo package version automatically via `winres` (`ProductVersion`).

## 2. Verification & Release Build (MSVC x64)

Run inside a Visual Studio Build Tools environment (`vcvars64.bat`):

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace --release
```

## 3. Build Windows Installer (`Nivox-Wallpaper-Setup.exe`)

Compile `installer/Nivox-Wallpaper.iss` with Inno Setup (`ISCC.exe`):

```powershell
ISCC.exe installer\Nivox-Wallpaper.iss
```

- Output filename **must remain unversioned** (`Nivox-Wallpaper-Setup.exe`) so the built-in self-updater in `crates/shared/src/updater.rs` can locate it on GitHub Releases.
- Ensure `LICENSE` and `THIRD-PARTY-NOTICES.txt` are packaged alongside `nivox-studio.exe`, `nivox-daemon.exe`, and `README.txt`.

## 4. Build Portable Zip (`Nivox-Wallpaper-vX.Y.Z-win64.zip`)

Stage a clean folder containing:
- `target\release\nivox-studio.exe`
- `target\release\nivox-daemon.exe`
- `installer\README.txt` (as `README.txt`)
- `LICENSE`
- `THIRD-PARTY-NOTICES.txt`
- An empty `wallpapers\` directory

Compress into `Nivox-Wallpaper-vX.Y.Z-win64.zip` with no duplicate directory entries.

## 5. Generate `SHA256SUMS.txt`

Generate the lowercase SHA-256 digest matching `updater::parse_sha256sums`:

```powershell
$hash = (Get-FileHash "dist\Nivox-Wallpaper-Setup.exe" -Algorithm SHA256).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText("dist\SHA256SUMS.txt", "$hash *Nivox-Wallpaper-Setup.exe`n", (New-Object System.Text.UTF8Encoding($false)))
```

Format required: `<64-char lowercase hex> *Nivox-Wallpaper-Setup.exe`.

## 6. Publish & Post-Release Smoke Check

1. Create GitHub Release tag `vX.Y.Z` and upload all **3** assets:
   - `Nivox-Wallpaper-Setup.exe`
   - `Nivox-Wallpaper-vX.Y.Z-win64.zip`
   - `SHA256SUMS.txt`
2. Smoke-test on Windows:
   - Run `Nivox-Wallpaper-Setup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART`, launch installed `nivox-studio.exe`, confirm `nivox-daemon.exe` starts, then uninstall cleanly (`unins000.exe /VERYSILENT`) and confirm `wallpapers\` and `%APPDATA%\Nivox\` are preserved.
3. Verify `SHA256SUMS.txt` matches the uploaded `Nivox-Wallpaper-Setup.exe`.
4. Confirm the uploaded zip's `THIRD-PARTY-NOTICES.txt` matches `main` and that all 3 asset timestamps are newer than the final docs commit.
