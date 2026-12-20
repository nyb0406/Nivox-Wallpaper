<div align="center">

<img src="assets/brand/nivox_logo_512.png" alt="Nivox Wallpaper" width="110" />

<h1>Nivox Wallpaper</h1>

<p><strong>Native, lightweight live wallpaper studio for Windows.</strong></p>

<p>Play videos, GPU shaders, or interactive HTML/Lively wallpapers right behind your desktop icons with minimal idle CPU, RAM, and GPU overhead.</p>

<p>
  <img src="https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-7C3AED?style=for-the-badge&logo=windows11&logoColor=white" alt="Windows 10 / 11 x64" />
  <img src="https://img.shields.io/badge/Built%20With-Rust-27272A?style=for-the-badge&logo=rust&logoColor=white" alt="Built With Rust" />
  <a href="https://github.com/nyb0406/Nivox-Wallpaper/releases/latest">
    <img src="https://img.shields.io/github/v/release/nyb0406/Nivox-Wallpaper?style=for-the-badge&color=8B5CF6&label=Release" alt="Latest Release" />
  </a>
  <a href="https://github.com/nyb0406/Nivox-Wallpaper/stargazers">
    <img src="https://img.shields.io/github/stars/nyb0406/Nivox-Wallpaper?style=for-the-badge&color=6D28D9" alt="GitHub Stars" />
  </a>
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/License-MIT-4C1D95?style=for-the-badge" alt="MIT License" />
  </a>
</p>

<p>
  <a href="https://github.com/nyb0406/Nivox-Wallpaper/releases/latest">Download Latest</a> ·
  <a href="#features">Features</a> ·
  <a href="https://discord.gg/QkyzcuVEx">Discord</a> ·
  <a href="https://github.com/nyb0406/Nivox-Wallpaper/issues">Report a Bug</a>
</p>

<br />

<img src="assets/screenshots/nivox-studio.png" alt="Nivox Wallpaper Studio" width="900" />

</div>

---

## Features

Built in pure Rust (`eframe`/`egui`, `wgpu` DX12, Windows Media Foundation, and strictly-lazy WebView2) with no Electron, Node.js, or Python runtimes:

| Feature | Details |
| :--- | :--- |
| **Native Video Playback** | Hardware-accelerated `MP4`, `WebM`, and `MKV` playback with exact D3D11 quad-blit scaling (`Fill`, `Fit`, `Stretch`, `Span`), `1920 × 1080` cap, FPS limiter (`Auto`, `30 FPS`, `60 FPS`), volume/mute, and auto `640×360` thumbnails. |
| **GPU Shaders (`WGSL` / `HLSL`)** | Run custom shaders with live `Render Scale` (`0.5x` / `0.75x` / `1.0x`), `Speed`, `Tint`, and optional Audio Reactive controls. |
| **Lazy HTML / Lively Web Wallpapers** | Uses the OS Microsoft Edge WebView2 runtime only while a Web wallpaper is active (exits cleanly when switching away or pausing) and provides a dynamic **`Customise`** drawer for `LivelyProperties.json`. |
| **Universal Color Picker** | WinUI-style 2D Hue × Saturation spectrum, brightness slider, `RGB` / `HSV` toggle, `#RRGGBB` hex input, and screen **Eyedropper** shared across Cursor Effects, Web `Customise`, and Shader Tint. |
| **10 + 1 Cursor Effects** | `Glow Trail`, `Stardust Sparkles`, `Ripple Rings`, `Pulse Halo`, `Floating Orbs`, `Mini Constellation`, `Magnetic Orbit`, `Electric Arc`, `Petal Drift`, and `Aurora Mist`, plus `None` (drops buffer & tracking completely), with `Desktop Only` / `Everywhere` scope and tray quick toggle. |
| **Optional Auto-Change Wallpaper** | Strictly opt-in (`Off` by default); configurable presets or custom interval (`10s–7d`), `Shuffle`, `Favorites only`, and `Next now`. |
| **Smart Auto-Pause & Lightweight Idle** | Automatically pauses for fullscreen apps/games, battery mode, and desktop occlusion — idling at `~4.6 MB` daemon RAM and `0%` GPU. |

---

## Installation

Download your preferred package from [GitHub Releases](https://github.com/nyb0406/Nivox-Wallpaper/releases/latest):

- **`Nivox-Wallpaper-v0.1.5-Setup.exe` (Recommended · 9.97 MB):** Per-user Windows installer — no extraction or admin rights required. Installs cleanly to `%LOCALAPPDATA%\Programs\Nivox Wallpaper` with a Start Menu shortcut, optional Desktop shortcut, and clean uninstall (preserves your `wallpapers/` folder and settings).
- **`Nivox-Wallpaper-v0.1.5-win64.zip` (Portable · ~10.9 MB):** Extract to any folder and double-click `nivox-studio.exe` — no installation needed (`nivox-daemon.exe` starts automatically alongside it).

Add your own wallpapers by clicking **`+ Add Wallpaper`** in Studio, or by placing `.mp4`/`.webm`/`.mkv` videos, `.wgsl`/`.hlsl` shaders, or Lively HTML folders inside the **`wallpapers/`** directory next to `nivox-studio.exe`. User settings, thumbnails, logs, and Lively customisations live under `%APPDATA%\Nivox\`.

<details>
<summary>Notes on Windows SmartScreen & Edge WebView2</summary>

- **Windows SmartScreen:** Because local releases are not Authenticode code-signed yet, Windows may show a SmartScreen prompt on first launch — click **More info → Run anyway** if you want to proceed, or build directly from source below.
- **Microsoft Edge WebView2 Runtime:** Required only when playing interactive HTML/Lively Web wallpapers (already pre-installed on Windows 11 and most Windows 10 systems). Video, shader, and cursor effect features work without WebView2.

</details>

---

## Build from Source

**Requirements:** Windows 10 / 11 (x64), Rust toolchain (`1.95+`, `x86_64-pc-windows-msvc`), and Visual Studio Build Tools (C++ desktop workload + Windows SDK `rc.exe`).

```powershell
git clone https://github.com/nyb0406/Nivox-Wallpaper.git
cd Nivox-Wallpaper
cargo build --workspace --release
```

Compiled release binaries are written to `target\release\nivox-studio.exe` and `target\release\nivox-daemon.exe`.

---

## Contributing & License

- Pull requests and bug reports are welcome — please see [CONTRIBUTING.md](CONTRIBUTING.md) and [GitHub Issues](https://github.com/nyb0406/Nivox-Wallpaper/issues).
- Licensed under **MIT** — see [LICENSE](LICENSE) and [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

<hr />

<p align="center">
  <strong>Built by <a href="https://github.com/nyb0406">Nayab</a></strong><br />
  <a href="https://github.com/nyb0406">GitHub</a> · <a href="https://discord.gg/QkyzcuVEx">Discord</a> · <a href="https://github.com/nyb0406/Nivox-Wallpaper/issues">Issues</a>
</p>
