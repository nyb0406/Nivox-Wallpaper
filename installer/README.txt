Nivox Wallpaper v0.1.10 (Windows x64)
=====================================

How to Run
----------
1. Keep nivox-studio.exe and nivox-daemon.exe together in this folder.
2. Double-click nivox-studio.exe to launch Nivox Wallpaper Studio.
   (It automatically starts and connects to nivox-daemon.exe and stays accessible in the system tray.)

Adding Custom Wallpapers
------------------------
- Sleepy Cat (HTML/Lively) is included as a built-in default wallpaper under "wallpapers\sleepy-cat\"
  and is automatically copied into your managed library on first launch.
- Use "+ Add Wallpaper" or drag-and-drop files/folders into Studio to import MP4, WebM, MKV,
  WGSL, HLSL, or HTML/Lively wallpapers (auto-copied into %LOCALAPPDATA%\Nivox\wallpapers\).
- Your configuration, thumbnails, logs, and Lively customisations are stored in:
  %APPDATA%\Nivox\

Requirements & Optional Features
--------------------------------
- Windows 10 / 11 (64-bit)
- Microsoft Edge WebView2 Runtime is only needed when running interactive HTML/Lively
  wallpapers (pre-installed on Windows 11 and most Windows 10 PCs). Video, shader, and
  cursor effect features work without WebView2.
- WGSL shaders work built-in. Optional HLSL shader compilation requires Microsoft's
  dxc.exe (with dxcompiler.dll and dxil.dll) on PATH, in the Windows SDK, or placed
  under tools\dxc\dxc.exe.

License & Attribution
---------------------
See LICENSE and THIRD-PARTY-NOTICES.txt included in this folder.

Community Discord: https://discord.gg/QkyzcuVEx
