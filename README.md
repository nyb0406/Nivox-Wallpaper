<div align="center">

<img src="assets/brand/nivox_logo_512.png" width="160" alt="Nivox Wallpaper Logo">

# Nivox Wallpaper

**Lightweight pure-Rust live wallpaper studio for Windows**

[![Release](https://img.shields.io/badge/Download-Latest%20Release-7C3AED)](https://github.com/nyb0406/Nivox-Wallpaper/releases/latest)
[![Discord](https://img.shields.io/badge/Discord-Join%20Community-5865F2?logo=discord&logoColor=white)](https://discord.gg/QkyzcuVEx)
[![License: MIT](https://img.shields.io/badge/License-MIT-7C3AED.svg)](LICENSE)

<img src="assets/screenshots/nivox-studio.png" width="880" alt="Nivox Wallpaper Studio">

</div>

---

## Features

- **Pure Rust Windows Engine:** Built with `eframe`/`egui`, `wgpu` (DX12), Windows Media Foundation, and strictly-lazy WebView2 — zero Electron, Node.js, or Python runtimes. Runs at **`~4.6 MB` idle daemon RAM** and **`0%` idle GPU**, with a **`1920 × 1080` render cap** to avoid unnecessary 4K overhead.
- **Video Wallpapers (`MP4` / `WebM` / `MKV`):** Hardware-accelerated Windows Media Foundation playback with exact D3D11 textured quad-blit scaling (**Fill**, **Fit**, **Stretch**, **Span**), volume/mute control, FPS limiting (`Auto`, `30 FPS`, `60 FPS`), and crisp `640 × 360` auto-generated thumbnails.
- **Native `WGSL` & `HLSL` Shaders:** Run custom GPU shaders with configurable **Shader Scale** (`0.5x`, `0.75x`, `1.0x`), animation **Speed**, **Tint** color, and optional **Audio Reactive** frequency response.
- **Strictly-Lazy HTML / Lively Web Wallpapers:** Uses the OS Microsoft Edge WebView2 runtime on demand when a Web wallpaper is active and shuts down WebView2 child processes completely when switching away, pausing, or clearing. Includes a dynamic **`Customise`** panel reading `LivelyProperties.json` controls (coat dropdowns, sliders, checkboxes, colors, labels) with live `livelyPropertyListener` updates and persistent overrides.
- **Universal WinUI-Style Color Picker:** Shared across Cursor Effects, Web `Customise` color properties, and Shader Tint — featuring a 2D Hue × Saturation spectrum, Brightness/Value slider, `RGB` / `HSV` numeric channels, `#RRGGBB` hex input, and a screen **Eyedropper**.
- **10 + 1 Procedural Cursor Effects:** Decoupled from wallpaper sources (works over any wallpaper or none at all), with **`Desktop Only`** vs **`Everywhere`** overlay scope, live preview box, system tray quick toggle, and **`None`** mode releasing the GDI/DIBSurface buffer and stopping tracking completely:
  - `Glow Trail` (Catmull-Rom spline ribbon), `Stardust Sparkles`, `Ripple Rings`, `Pulse Halo`, `Floating Orbs`, `Mini Constellation`, `Magnetic Orbit`, `Electric Arc`, `Petal Drift`, and `Aurora Mist`.
- **Optional Auto-Change Wallpaper:** Strictly opt-in (`Off` by default) in **Settings**, supporting presets (`5 min`, `15 min`, `30 min`, `1 hr`), custom intervals (`10s` – `7d` in Seconds/Minutes/Hours), **Shuffle order** without immediate self-repeats, **Favorites only**, and **Next now**.
- **Smart Auto-Pause:** Automatically pauses playback when fullscreen apps/games are active, on battery power (optional), or when the desktop is occluded.

---

## Quick Start & Custom Wallpapers

1. Download and extract the latest Windows release (`Nivox-Wallpaper-v0.1.5-win64.zip`) from [GitHub Releases](https://github.com/nyb0406/Nivox-Wallpaper/releases/latest).
2. Double-click **`nivox-studio.exe`** (it automatically launches and connects to `nivox-daemon.exe` and stays accessible from the system tray).
3. Add your own wallpapers either by:
   - Clicking **`+ Add Wallpaper`** in Studio (`MP4`, `WebM`, `MKV`, `WGSL`, `HLSL`, or `HTML/Lively`), **or**
   - Dropping video files or Lively HTML wallpaper folders into the **`wallpapers/`** directory next to `nivox-studio.exe` (automatically discovered on startup).
4. Configuration, library metadata, logs, and web property overrides are stored under `%APPDATA%\Nivox\`.

> **Note:** Interactive HTML/Lively wallpapers require the standard Microsoft Edge WebView2 Runtime (pre-installed on Windows 11 and most Windows 10 systems). Video, shader, and cursor features work even without WebView2.

---

## Build from Source

**Requirements:**
- Windows 10 / 11 (x64)
- Rust toolchain (`1.95+`, MSVC target `x86_64-pc-windows-msvc`)
- Visual Studio Build Tools with C++ desktop workload & Windows 10/11 SDK (`rc.exe`)

```powershell
cargo build --workspace --release
```

Compiled release binaries are output to:
- `target\release\nivox-studio.exe`
- `target\release\nivox-daemon.exe`

---

## Community & License

- **Discord:** [Join the Nivox Community](https://discord.gg/QkyzcuVEx)
- **License:** MIT — see [LICENSE](LICENSE).
