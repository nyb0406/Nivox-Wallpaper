# Contributing to Nivox Wallpaper

Thank you for helping improve **Nivox Wallpaper**!

## Scope

Nivox Wallpaper focuses exclusively on a lightweight, pure-Rust **Windows 10 / 11 (x64)** desktop experience (`eframe`/`egui`, `wgpu`, Windows Media Foundation, Win32, and strictly-lazy WebView2). Please keep changes Windows-focused and avoid introducing heavy embedded browser runtimes or large media assets into Git history.

## Reporting Bugs

Before opening an issue on [GitHub Issues](https://github.com/nyb0406/Nivox-Wallpaper/issues), please include:

1. **Windows version & build** (e.g., Windows 11 24H2 x64) and **GPU** model/driver.
2. **Wallpaper type** (`MP4` / `WebM` / `MKV`, `WGSL` / `HLSL`, or `HTML/Lively`) or **Cursor Effect** active when the issue occurred.
3. **Steps to reproduce** and expected vs actual behavior.
4. **Relevant log lines** from `%APPDATA%\Nivox\logs\daemon.log` (or `studio.log`). Please redact any personal usernames, folder paths, or private media filenames before posting.

## Pull Requests & Local Checks

Before submitting a pull request, run the workspace checks locally inside an MSVC environment (`x86_64-pc-windows-msvc`):

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Keep commits focused, descriptive, and free of generated artifacts (`target/`, `*.exe`, `*.zip`, `*.log`, or local `wallpapers/` media).

Maintainers preparing a release should follow the checklist in [docs/RELEASING.md](docs/RELEASING.md).
