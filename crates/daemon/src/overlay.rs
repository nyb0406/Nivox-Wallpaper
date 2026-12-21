use std::{
    ffi::c_void,
    ptr::null_mut,
    sync::atomic::{AtomicBool, AtomicIsize, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use nivox_shared::{
    CursorEffectKind, CursorSettings, OverlayScope,
    effects::{Canvas, EffectEngine},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Gdi::{
                AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
                CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
                GetDC, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST,
                MONITORINFO, MonitorFromWindow, ReleaseDC, SelectObject,
            },
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{
                GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON, VK_SNAPSHOT},
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, PCWSTR, PWSTR, w},
};

const OVERLAY_CLASS: PCWSTR = w!("NivoxCursorOverlay");
const ENV_CHECK_INTERVAL: Duration = Duration::from_millis(100);
const CAPTURE_COOLDOWN: Duration = Duration::from_millis(1500);
const EVENT_OBJECT_UNCLOAKED: u32 = 0x8018;

static OVERLAY_HWND_RAW: AtomicIsize = AtomicIsize::new(0);
static CAPTURE_EVENT_SEEN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlayVisibility {
    ReleaseAndHide,
    Hide,
    Show,
}

fn overlay_window_ex_style() -> WINDOW_EX_STYLE {
    WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
}

fn capture_cooldown_active(now: Instant, cooldown_until: Option<Instant>) -> bool {
    cooldown_until.is_some_and(|until| now < until)
}

fn next_overlay_visibility(
    effect: CursorEffectKind,
    engine_idle: bool,
    paused_by_env: bool,
) -> OverlayVisibility {
    if effect == CursorEffectKind::None {
        OverlayVisibility::ReleaseAndHide
    } else if paused_by_env || engine_idle {
        OverlayVisibility::Hide
    } else {
        OverlayVisibility::Show
    }
}

unsafe extern "system" fn capture_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    if hwnd.is_invalid() {
        return;
    }
    if event != EVENT_SYSTEM_FOREGROUND && id_object != OBJID_WINDOW.0 {
        return;
    }
    if is_hwnd_capture_overlay(hwnd) {
        CAPTURE_EVENT_SEEN.store(true, Ordering::Release);
        let raw = OVERLAY_HWND_RAW.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: `OVERLAY_HWND_RAW` points to this UI thread's live overlay HWND.
            let _ = unsafe { ShowWindow(HWND(raw as *mut _), SW_HIDE) };
        }
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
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
    was_snapshot_down: bool,
    capture_cooldown_until: Option<Instant>,
    win_event_hooks: Vec<HWINEVENTHOOK>,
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
            let ex_style = overlay_window_ex_style();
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

            // Drain any pre-existing VK_SNAPSHOT latch before tracking starts.
            let _ = GetAsyncKeyState(VK_SNAPSHOT.0 as i32);
            OVERLAY_HWND_RAW.store(hwnd.0 as isize, Ordering::Release);
            CAPTURE_EVENT_SEEN.store(false, Ordering::Release);

            let mut win_event_hooks = Vec::new();
            for event in [
                EVENT_SYSTEM_FOREGROUND,
                EVENT_OBJECT_SHOW,
                EVENT_OBJECT_UNCLOAKED,
            ] {
                let hook = SetWinEventHook(
                    event,
                    event,
                    None,
                    Some(capture_win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );
                if !hook.is_invalid() {
                    win_event_hooks.push(hook);
                }
            }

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
                was_snapshot_down: false,
                capture_cooldown_until: None,
                win_event_hooks,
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
        self.last_tick = Instant::now();
        self.cleared_while_idle = false;
        self.last_env_check = Instant::now() - ENV_CHECK_INTERVAL;
        self.paused_by_env = should_pause_env(settings);
        if self.paused_by_env || self.engine.is_idle(settings) {
            // Do not keep an empty fullscreen WS_VISIBLE window hovering while idle or capturing.
            self.hide();
        } else if self.visible {
            self.position_window(settings.scope);
        }
    }

    /// Completely hides the overlay, releases the DIBSurface + pixel buffer, and stops tracking.
    pub fn release_and_hide(&mut self) {
        self.hide();
        self.engine.clear();
        self.dib = None;
        self.canvas.release_memory();
        self.last_cursor = None;
        self.capture_cooldown_until = None;
        self.was_snapshot_down = false;
        CAPTURE_EVENT_SEEN.store(false, Ordering::Release);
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

        // Read VK_SNAPSHOT via GetAsyncKeyState (no keyboard hook, never swallows PrtSc).
        // Both rising edge and latched bit 0 trigger a short cooldown so rapid PrtSc taps
        // between ticks suppress the overlay immediately.
        // SAFETY: Standard Win32 key-state query.
        let snap_state = unsafe { GetAsyncKeyState(VK_SNAPSHOT.0 as i32) as u16 };
        let snap_down = (snap_state & 0x8000) != 0;
        let snap_latched = (snap_state & 0x0001) != 0;
        if (snap_down && !self.was_snapshot_down) || snap_latched {
            self.capture_cooldown_until = Some(now + CAPTURE_COOLDOWN);
            self.paused_by_env = true;
            self.engine.clear();
            self.clear_surface();
            self.hide();
        }
        self.was_snapshot_down = snap_down;

        if CAPTURE_EVENT_SEEN.swap(false, Ordering::AcqRel) {
            // The out-of-context WinEvent hook may already have hidden the HWND via Win32.
            self.visible = false;
            self.paused_by_env = true;
            self.last_env_check = now;
            self.engine.clear();
            self.clear_surface();
            self.hide();
        }

        let in_cooldown = capture_cooldown_active(now, self.capture_cooldown_until);
        if !in_cooldown {
            self.capture_cooldown_until = None;
        }

        // Cheap every-tick foreground capture check avoids even a 1-frame topmost conflict
        // when Win+Shift+S / Snipping Tool opens mid-motion; full EnumWindows runs every 100ms.
        let fg_snipping = is_foreground_capture_window();
        if in_cooldown
            || fg_snipping
            || now.duration_since(self.last_env_check) >= ENV_CHECK_INTERVAL
        {
            self.last_env_check = now;
            let should_pause = in_cooldown || fg_snipping || should_pause_env(settings);
            if should_pause != self.paused_by_env {
                self.paused_by_env = should_pause;
                if should_pause {
                    self.engine.clear();
                    self.clear_surface();
                    self.hide();
                }
            }
        }

        if self.paused_by_env {
            self.hide();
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

        match next_overlay_visibility(settings.effect, self.engine.is_idle(settings), false) {
            OverlayVisibility::ReleaseAndHide => {
                self.release_and_hide();
                false
            }
            OverlayVisibility::Hide => {
                if !self.cleared_while_idle {
                    self.clear_surface();
                    self.cleared_while_idle = true;
                }
                self.hide();
                false
            }
            OverlayVisibility::Show => {
                if !self.visible {
                    self.last_env_check = now;
                    if should_pause_env(settings) {
                        self.paused_by_env = true;
                        self.engine.clear();
                        self.clear_surface();
                        self.hide();
                        return false;
                    }
                }
                self.cleared_while_idle = false;
                // Upload the current frame before revealing the layered window so no blank/stale
                // fullscreen surface appears during Snipping Tool or window captures.
                self.render_surface(settings);
                if !self.visible {
                    self.position_window(settings.scope);
                }
                self.fast_mode = true;
                true
            }
        }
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
        OVERLAY_HWND_RAW.store(0, Ordering::Release);
        CAPTURE_EVENT_SEEN.store(false, Ordering::Release);
        // SAFETY: Unhooks out-of-context WinEvent hooks registered on this thread before destroying the HWND.
        unsafe {
            for hook in self.win_event_hooks.drain(..) {
                let _ = UnhookWinEvent(hook);
            }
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

fn should_pause_env(settings: &CursorSettings) -> bool {
    is_snipping_overlay_active()
        || (settings.pause_on_fullscreen && is_fullscreen_app_active())
        || (settings.scope == OverlayScope::DesktopOnly && !is_desktop_foreground())
}

fn is_desktop_shell_class(cls: &str) -> bool {
    matches!(
        cls,
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

fn is_capture_overlay_window(
    class_name: &str,
    process_name: Option<&str>,
    covers_monitor: bool,
    has_caption: bool,
    has_editor_chrome: bool,
) -> bool {
    if matches!(
        class_name,
        "Microsoft-Windows-SnipperToolbar"
            | "Microsoft-Windows-SnipperCaptureForm"
            | "ClippingWindow"
            | "ScreenClipping"
            | "ScreenClippingHost"
    ) {
        return true;
    }
    let Some(proc_name) = process_name else {
        return false;
    };
    if proc_name.eq_ignore_ascii_case("ScreenClippingHost.exe") {
        return true;
    }
    if proc_name.eq_ignore_ascii_case("SnippingTool.exe") {
        // Post-snip / normal resizable Snipping Tool editor windows have caption or sizing/minmax
        // chrome; PrtSc toolbars and capture overlays are borderless or fullscreen-uncaptioned.
        if has_caption || has_editor_chrome {
            return false;
        }
        return covers_monitor || !has_caption;
    }
    false
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    // SAFETY: `cloaked` is a writable `u32` matching `DWMWA_CLOAKED`.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    }
}

fn window_process_filename(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    // SAFETY: Read-only Win32 process handle inspection.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
        if pid == 0 || pid == GetCurrentProcessId() {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &raw mut len,
        )
        .is_ok();
        let _ = CloseHandle(process);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        full.rsplit(['\\', '/']).next().map(str::to_string)
    }
}

fn is_hwnd_capture_overlay(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    // SAFETY: Read-only window visibility, cloak, class, process, and bounds checks.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || is_window_cloaked(hwnd) {
            return false;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &raw mut rect).is_err()
            || rect.right <= rect.left
            || rect.bottom <= rect.top
        {
            return false;
        }
        let cls = window_class_name(hwnd);
        if cls == "NivoxCursorOverlay" || is_desktop_shell_class(&cls) {
            return false;
        }
        let proc_name = window_process_filename(hwnd);
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let has_caption = (style & WS_CAPTION.0 as isize) == WS_CAPTION.0 as isize;
        let editor_mask = (WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0) as isize;
        let has_editor_chrome = (style & editor_mask) != 0;
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let covers_monitor = GetMonitorInfoW(mon, &raw mut mi).as_bool()
            && rect.left <= mi.rcMonitor.left
            && rect.top <= mi.rcMonitor.top
            && rect.right >= mi.rcMonitor.right
            && rect.bottom >= mi.rcMonitor.bottom;
        is_capture_overlay_window(
            &cls,
            proc_name.as_deref(),
            covers_monitor,
            has_caption,
            has_editor_chrome,
        )
    }
}

fn is_foreground_capture_window() -> bool {
    // SAFETY: Read-only query of foreground window handle.
    let fg = unsafe { GetForegroundWindow() };
    is_hwnd_capture_overlay(fg)
}

fn is_snipping_overlay_active() -> bool {
    if is_foreground_capture_window() {
        return true;
    }
    let mut found = false;
    unsafe extern "system" fn enum_capture_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if is_hwnd_capture_overlay(hwnd) {
            // SAFETY: `lparam` points to stack-owned `bool` for the duration of `EnumWindows`.
            unsafe {
                *(lparam.0 as *mut bool) = true;
            }
            return BOOL(0);
        }
        BOOL(1)
    }
    // SAFETY: Enumerates top-level windows read-only with stack-owned `found`.
    unsafe {
        let _ = EnumWindows(Some(enum_capture_proc), LPARAM((&raw mut found) as isize));
    }
    found
}

fn is_desktop_foreground() -> bool {
    // SAFETY: Queries foreground window handle and class name.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return true;
        }
        let cls = window_class_name(fg);
        is_desktop_shell_class(&cls)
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
        if is_desktop_shell_class(&cls) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_ex_style_enforces_click_through_and_no_taskbar_activation() {
        let ex = overlay_window_ex_style();
        assert!((ex & WS_EX_LAYERED) == WS_EX_LAYERED);
        assert!((ex & WS_EX_TRANSPARENT) == WS_EX_TRANSPARENT);
        assert!((ex & WS_EX_TOOLWINDOW) == WS_EX_TOOLWINDOW);
        assert!((ex & WS_EX_NOACTIVATE) == WS_EX_NOACTIVATE);
        assert!((ex & WS_EX_APPWINDOW) == WINDOW_EX_STYLE(0));
    }

    #[test]
    fn overlay_visibility_state_machine_hides_when_idle_or_paused() {
        assert_eq!(
            next_overlay_visibility(CursorEffectKind::None, false, false),
            OverlayVisibility::ReleaseAndHide
        );
        assert_eq!(
            next_overlay_visibility(CursorEffectKind::GlowTrail, true, false),
            OverlayVisibility::Hide
        );
        assert_eq!(
            next_overlay_visibility(CursorEffectKind::GlowTrail, false, true),
            OverlayVisibility::Hide
        );
        assert_eq!(
            next_overlay_visibility(CursorEffectKind::GlowTrail, false, false),
            OverlayVisibility::Show
        );
    }

    #[test]
    fn capture_cooldown_state_machine_holds_until_deadline() {
        let now = Instant::now();
        assert!(!capture_cooldown_active(now, None));
        assert!(capture_cooldown_active(
            now,
            Some(now + Duration::from_millis(500))
        ));
        assert!(!capture_cooldown_active(now, Some(now)));
    }

    #[test]
    fn capture_overlay_detection_matches_snipping_hosts_without_false_positives() {
        assert!(is_capture_overlay_window(
            "Windows.UI.Core.CoreWindow",
            Some("ScreenClippingHost.exe"),
            true,
            false,
            false
        ));
        assert!(is_capture_overlay_window(
            "Microsoft-Windows-SnipperToolbar",
            Some("SnippingTool.exe"),
            false,
            false,
            false
        ));
        assert!(is_capture_overlay_window(
            "ClippingWindow",
            Some("SnippingTool.exe"),
            true,
            false,
            false
        ));
        assert!(is_capture_overlay_window(
            "ApplicationFrameWindow",
            Some("SnippingTool.exe"),
            true,
            false,
            false
        ));
        // Small borderless PrtSc floating snipping toolbar (< monitor size, no editor chrome).
        assert!(is_capture_overlay_window(
            "WinUIDesktopWin32WindowClass",
            Some("SnippingTool.exe"),
            false,
            false,
            false
        ));
        // Normal windowed Snipping Tool editor (caption or custom-chrome sizing/minmax) stays unpaused.
        assert!(!is_capture_overlay_window(
            "ApplicationFrameWindow",
            Some("SnippingTool.exe"),
            false,
            true,
            true
        ));
        assert!(!is_capture_overlay_window(
            "WinUIDesktopWin32WindowClass",
            Some("SnippingTool.exe"),
            false,
            false,
            true
        ));
        // Maximized Snipping Tool editor window should not suppress cursor effects.
        assert!(!is_capture_overlay_window(
            "WinUIDesktopWin32WindowClass",
            Some("SnippingTool.exe"),
            true,
            true,
            true
        ));
        // Normal Explorer window (`This PC`) and desktop shell are ignored.
        assert!(!is_capture_overlay_window(
            "CabinetWClass",
            Some("explorer.exe"),
            false,
            true,
            true
        ));
        assert!(!is_capture_overlay_window(
            "Progman",
            Some("explorer.exe"),
            true,
            false,
            false
        ));
    }
}
