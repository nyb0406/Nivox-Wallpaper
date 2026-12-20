use std::{ptr::null_mut, time::Instant};

use anyhow::{Context, Result};
use nivox_shared::{
    CursorEffectKind, CursorSettings, OverlayScope,
    effects::{Canvas, EffectEngine},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
            CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
            GetDC, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO,
            MonitorFromWindow, ReleaseDC, SelectObject,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON},
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, PCWSTR, w},
};

const OVERLAY_CLASS: PCWSTR = w!("NivoxCursorOverlay");

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

struct DibSurface {
    hdc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u32,
    width: i32,
    height: i32,
}

impl DibSurface {
    fn new(width: i32, height: i32) -> Result<Self> {
        let w = width.max(1);
        let h = height.max(1);
        // SAFETY: Creates a 32-bit top-down ARGB DIBSection compatible with the screen DC.
        unsafe {
            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            ReleaseDC(None, screen_dc);
            if mem_dc.is_invalid() {
                anyhow::bail!("CreateCompatibleDC failed");
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits: *mut std::ffi::c_void = null_mut();
            let bitmap = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .context("CreateDIBSection failed")?;
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                anyhow::bail!("CreateDIBSection returned null bits");
            }

            let old_obj = SelectObject(mem_dc, bitmap.into());
            Ok(Self {
                hdc: mem_dc,
                bitmap,
                old_obj,
                bits: bits.cast(),
                width: w,
                height: h,
            })
        }
    }

    fn copy_from(&mut self, pixels: &[u32]) {
        let expected = (self.width as usize) * (self.height as usize);
        if pixels.len() >= expected && !self.bits.is_null() {
            // SAFETY: DIB buffer is allocated with `expected` u32 pixels.
            unsafe {
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), self.bits, expected);
            }
        }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        // SAFETY: Releases GDI objects owned by this DibSurface.
        unsafe {
            if !self.old_obj.is_invalid() {
                let _ = SelectObject(self.hdc, self.old_obj);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap.into());
            }
            if !self.hdc.is_invalid() {
                let _ = DeleteDC(self.hdc);
            }
        }
    }
}

pub struct CursorOverlay {
    hwnd: HWND,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
    canvas: Canvas,
    dib: Option<DibSurface>,
    engine: EffectEngine,
    last_tick: Instant,
    last_cursor: Option<(i32, i32)>,
    was_lbutton_down: bool,
    was_rbutton_down: bool,
    visible: bool,
    cleared_while_idle: bool,
    last_env_check: Instant,
    paused_by_env: bool,
    fast_mode: bool,
}

impl CursorOverlay {
    pub fn new() -> Result<Self> {
        // SAFETY: Registers overlay window class and creates a click-through layered window.
        unsafe {
            let hinst = GetModuleHandleW(None)?;
            let wc = WNDCLASSW {
                lpfnWndProc: Some(overlay_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: OVERLAY_CLASS,
                ..Default::default()
            };
            RegisterClassW(&wc);

            let (vx, vy, vw, vh) = virtual_screen_rect();
            let ex_style =
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            let hwnd = CreateWindowExW(
                ex_style,
                OVERLAY_CLASS,
                w!("Nivox Cursor Overlay"),
                WS_POPUP,
                vx,
                vy,
                vw,
                vh,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .context("CreateWindowExW for cursor overlay failed")?;

            Ok(Self {
                hwnd,
                vx,
                vy,
                vw,
                vh,
                canvas: Canvas::new(1, 1),
                dib: None,
                engine: EffectEngine::new(0xA7C5_912B_4401_D3EF),
                last_tick: Instant::now(),
                last_cursor: None,
                was_lbutton_down: false,
                was_rbutton_down: false,
                visible: false,
                cleared_while_idle: true,
                last_env_check: Instant::now(),
                paused_by_env: false,
                fast_mode: false,
            })
        }
    }

    pub fn is_fast_mode(&self) -> bool {
        self.fast_mode
    }

    pub fn apply_settings(&mut self, settings: &CursorSettings) {
        if settings.effect == CursorEffectKind::None {
            self.release_and_hide();
            return;
        }
        self.sync_bounds();
        self.canvas.resize(self.vw, self.vh);
        self.position_window(settings.scope);
        self.last_tick = Instant::now();
        self.cleared_while_idle = false;
    }

    /// Completely hides the overlay, releases the DIBSurface + pixel buffer, and stops tracking.
    pub fn release_and_hide(&mut self) {
        self.hide();
        self.engine.clear();
        self.dib = None;
        self.canvas.release_memory();
        self.last_cursor = None;
        self.fast_mode = false;
    }

    pub fn hide(&mut self) {
        if self.visible {
            // SAFETY: Valid overlay HWND owned by this thread.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
        self.fast_mode = false;
    }

    pub fn sync_bounds(&mut self) {
        let (vx, vy, vw, vh) = virtual_screen_rect();
        if vx != self.vx || vy != self.vy || vw != self.vw || vh != self.vh {
            self.vx = vx;
            self.vy = vy;
            self.vw = vw;
            self.vh = vh;
            if self.visible {
                self.canvas.resize(vw, vh);
            }
            self.dib = None;
            // SAFETY: Updates overlay window position/size to match virtual screen.
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    vx,
                    vy,
                    vw,
                    vh,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }

    fn position_window(&mut self, scope: OverlayScope) {
        // SAFETY: Updates Z-order using valid top-level window handles without activating.
        unsafe {
            let insert_after = match scope {
                OverlayScope::Everywhere => HWND_TOPMOST,
                OverlayScope::DesktopOnly => {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(HWND_NOTOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                    desktop_insert_after(self.hwnd)
                }
            };
            let _ = SetWindowPos(
                self.hwnd,
                Some(insert_after),
                self.vx,
                self.vy,
                self.vw,
                self.vh,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            self.visible = true;
        }
    }

    /// Advances the overlay by one tick; returns `true` when 60 FPS ticking should stay active.
    pub fn tick(&mut self, settings: &CursorSettings) -> bool {
        if settings.effect == CursorEffectKind::None {
            if self.visible || self.dib.is_some() {
                self.release_and_hide();
            }
            return false;
        }

        let now = Instant::now();
        let dt = (now - self.last_tick).as_secs_f32().clamp(0.001, 0.05);
        self.last_tick = now;

        if now.duration_since(self.last_env_check).as_millis() >= 200 {
            self.last_env_check = now;
            let fullscreen = settings.pause_on_fullscreen && is_fullscreen_app_active();
            let blocked_by_scope =
                settings.scope == OverlayScope::DesktopOnly && !is_desktop_foreground();
            let should_pause = fullscreen || blocked_by_scope;
            if should_pause != self.paused_by_env {
                self.paused_by_env = should_pause;
                if should_pause {
                    self.engine.clear();
                    self.clear_surface();
                    self.hide();
                } else {
                    self.canvas.resize(self.vw, self.vh);
                    self.position_window(settings.scope);
                }
            }
        }

        if self.paused_by_env {
            self.fast_mode = false;
            return false;
        }

        let mut pt = POINT::default();
        // SAFETY: Valid POINT pointer.
        if unsafe { GetCursorPos(&mut pt) }.is_ok() {
            let moved = self
                .last_cursor
                .is_none_or(|(lx, ly)| lx != pt.x || ly != pt.y);
            self.last_cursor = Some((pt.x, pt.y));
            let fx = (pt.x - self.vx) as f32;
            let fy = (pt.y - self.vy) as f32;
            if moved {
                self.engine.on_pointer_move(fx, fy, settings);
            }

            // SAFETY: Reads async mouse button state without installing a global hook.
            let l_down = unsafe { (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16) & 0x8000 != 0 };
            let r_down = unsafe { (GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16) & 0x8000 != 0 };
            if (l_down && !self.was_lbutton_down) || (r_down && !self.was_rbutton_down) {
                self.engine.on_click(fx, fy, settings);
            }
            self.was_lbutton_down = l_down;
            self.was_rbutton_down = r_down;
        }

        self.engine.update(dt, settings);

        if self.engine.is_idle(settings) {
            if !self.cleared_while_idle {
                self.clear_surface();
                self.cleared_while_idle = true;
            }
            self.fast_mode = false;
            return false;
        }

        self.cleared_while_idle = false;
        if !self.visible {
            self.canvas.resize(self.vw, self.vh);
            self.position_window(settings.scope);
        }
        self.render_surface(settings);
        self.fast_mode = true;
        true
    }

    fn clear_surface(&mut self) {
        if self.canvas.pixels.is_empty() {
            return;
        }
        self.canvas.clear(0);
        self.present_canvas();
    }

    fn render_surface(&mut self, settings: &CursorSettings) {
        self.canvas.resize(self.vw, self.vh);
        self.canvas.clear(0);
        self.engine.render(&mut self.canvas, settings, 0.0, 0.0);
        self.present_canvas();
    }

    fn present_canvas(&mut self) {
        if self.dib.is_none() {
            match DibSurface::new(self.vw, self.vh) {
                Ok(d) => self.dib = Some(d),
                Err(_) => return,
            }
        }
        let Some(dib) = self.dib.as_mut() else {
            return;
        };
        dib.copy_from(&self.canvas.pixels);

        let dst_pt = POINT {
            x: self.vx,
            y: self.vy,
        };
        let size = SIZE {
            cx: self.vw,
            cy: self.vh,
        };
        let src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };

        // SAFETY: Valid layered window, DIB DC, and blend parameters.
        unsafe {
            let screen_dc = GetDC(None);
            let _ = UpdateLayeredWindow(
                self.hwnd,
                Some(screen_dc),
                Some(&dst_pt),
                Some(&size),
                Some(dib.hdc),
                Some(&src_pt),
                Default::default(),
                Some(&blend),
                ULW_ALPHA,
            );
            ReleaseDC(None, screen_dc);
        }
    }
}

impl Drop for CursorOverlay {
    fn drop(&mut self) {
        // SAFETY: Destroys overlay window on drop.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

fn virtual_screen_rect() -> (i32, i32, i32, i32) {
    // SAFETY: Standard GetSystemMetrics queries for virtual screen bounds.
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        (vx, vy, vw, vh)
    }
}

fn find_desktop_top_level() -> Option<HWND> {
    // SAFETY: Enumerates top-level desktop windows read-only.
    unsafe {
        let mut worker = HWND::default();
        let _ = EnumWindows(Some(enum_worker_proc), LPARAM((&raw mut worker) as isize));
        if !worker.is_invalid() {
            return Some(worker);
        }
        FindWindowW(w!("Progman"), None).ok()
    }
}

/// Find the top-level window immediately above the desktop shell so `self.hwnd`
/// sits above desktop icons/wallpaper but strictly below every application window.
unsafe fn desktop_insert_after(self_hwnd: HWND) -> HWND {
    let Some(desktop) = find_desktop_top_level() else {
        return HWND_BOTTOM;
    };
    // SAFETY: Walks sibling top-level HWNDs read-only.
    let mut prev = unsafe { GetWindow(desktop, GW_HWNDPREV) }.ok();
    while let Some(hwnd) = prev {
        if hwnd != self_hwnd {
            return hwnd;
        }
        prev = unsafe { GetWindow(hwnd, GW_HWNDPREV) }.ok();
    }
    HWND_TOP
}

unsafe extern "system" fn enum_worker_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: Checks each top-level window for a child SHELLDLL_DefView.
    unsafe {
        if let Ok(child) = FindWindowExW(Some(hwnd), None, w!("SHELLDLL_DefView"), None)
            && !child.is_invalid()
        {
            let out = &mut *(lparam.0 as *mut HWND);
            *out = hwnd;
            return BOOL(0);
        }
        BOOL(1)
    }
}

fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: Valid buffer for GetClassNameW.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn is_desktop_foreground() -> bool {
    // SAFETY: Queries foreground window handle and class name.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return true;
        }
        let cls = window_class_name(fg);
        matches!(
            cls.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        )
    }
}

fn is_fullscreen_app_active() -> bool {
    // SAFETY: Inspects foreground window rect vs monitor rect.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return false;
        }
        let cls = window_class_name(fg);
        if matches!(
            cls.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            return false;
        }
        let mut rect = RECT::default();
        if GetWindowRect(fg, &mut rect).is_err() {
            return false;
        }
        let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        rect.left <= mi.rcMonitor.left
            && rect.top <= mi.rcMonitor.top
            && rect.right >= mi.rcMonitor.right
            && rect.bottom >= mi.rcMonitor.bottom
    }
}
