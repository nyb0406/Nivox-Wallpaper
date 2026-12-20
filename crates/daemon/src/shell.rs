use std::{
    ptr::null_mut,
    sync::atomic::{AtomicU32, Ordering},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use nivox_shared::Display;
use windows::{
    Win32::{
        Foundation::{ERROR_ACCESS_DENIED, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::ClientToScreen,
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
    core::{BOOL, PCWSTR, w},
};

pub const WAKE: u32 = WM_APP + 7;
pub const REFRESH: u32 = WM_APP + 9;
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

const EVENTS_CLASS: PCWSTR = w!("NivoxEvents");
const SURFACE_CLASS: PCWSTR = w!("NivoxFrame");

unsafe extern "system" fn event_wnd(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if matches!(msg, WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED)
        || (msg == WM_POWERBROADCAST
            && matches!(
                wparam.0 as u32,
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND
            ))
        || msg == TASKBAR_CREATED.load(Ordering::Relaxed)
    {
        // SAFETY: This is a live message window.
        let _ = unsafe { PostMessageW(Some(hwnd), REFRESH, WPARAM(0), LPARAM(0)) };
    } else if msg == WM_QUERYENDSESSION {
        return LRESULT(1);
    } else if msg == WM_CLOSE || (msg == WM_ENDSESSION && wparam.0 != 0) {
        // SAFETY: Requests a clean daemon shutdown on Restart Manager / logoff.
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    // SAFETY: Forwards the original message data to Win32.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn surface_wnd(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub struct Window(pub HWND);

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: The owning thread destroys this window.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

pub struct Events {
    pub window: Window,
}

impl Events {
    pub fn new() -> Result<Self> {
        // SAFETY: Registered classes and callbacks outlive these windows.
        unsafe {
            let module = GetModuleHandleW(None)?;
            let classes: [(PCWSTR, WNDPROC); 2] = [
                (EVENTS_CLASS, Some(event_wnd)),
                (SURFACE_CLASS, Some(surface_wnd)),
            ];
            for (name, proc) in classes {
                if RegisterClassW(&WNDCLASSW {
                    hInstance: module.into(),
                    lpfnWndProc: proc,
                    lpszClassName: name,
                    ..Default::default()
                }) == 0
                {
                    bail!(
                        "Register Nivox window class: {}",
                        windows::core::Error::from_win32()
                    );
                }
            }
            TASKBAR_CREATED.store(
                RegisterWindowMessageW(w!("TaskbarCreated")),
                Ordering::Relaxed,
            );
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                EVENTS_CLASS,
                w!("Nivox events"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(module.into()),
                None,
            )?;
            Ok(Self {
                window: Window(hwnd),
            })
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl From<&Display> for Bounds {
    fn from(d: &Display) -> Self {
        Self {
            x: d.x,
            y: d.y,
            width: d.width,
            height: d.height,
        }
    }
}

pub fn span(displays: &[Display]) -> Option<Bounds> {
    let x = displays.iter().map(|d| d.x).min()?;
    let y = displays.iter().map(|d| d.y).min()?;
    let right = displays
        .iter()
        .map(|d| d.x.saturating_add(d.width as i32))
        .max()?;
    let bottom = displays
        .iter()
        .map(|d| d.y.saturating_add(d.height as i32))
        .max()?;
    let width = u32::try_from(right.checked_sub(x)?)
        .ok()
        .filter(|&w| w > 0)?;
    let height = u32::try_from(bottom.checked_sub(y)?)
        .ok()
        .filter(|&h| h > 0)?;
    Some(Bounds {
        x,
        y,
        width,
        height,
    })
}

/// Where the wallpaper surface is parented inside the desktop.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DesktopSlot {
    /// Top-level WorkerW behind desktop icons (Win 10 / Win 11 22H2–23H2).
    WorkerW(HWND),
    /// Direct child of Progman between SHELLDLL_DefView and WorkerW (Win 11 24H2+).
    Raised { hwnd: HWND, expect_worker: bool },
}

impl DesktopSlot {
    pub fn hwnd(self) -> HWND {
        match self {
            Self::WorkerW(hwnd) | Self::Raised { hwnd, .. } => hwnd,
        }
    }
}

unsafe fn progman_worker_behind_icons(
    progman: HWND,
    min_width: i32,
    min_height: i32,
) -> Option<HWND> {
    // SAFETY: Read-only child window lookups inside Progman.
    unsafe {
        let icons = FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), None).ok()?;
        let mut cur = icons;
        while let Ok(worker) = FindWindowExW(Some(progman), Some(cur), w!("WorkerW"), None) {
            if usable_worker(worker, min_width, min_height) {
                return Some(worker);
            }
            if worker == cur {
                break;
            }
            cur = worker;
        }
        None
    }
}

unsafe fn window_size(hwnd: HWND) -> (i32, i32) {
    let mut rect = RECT::default();
    // SAFETY: Read-only window rect query.
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
        (
            (rect.right - rect.left).max(1),
            (rect.bottom - rect.top).max(1),
        )
    } else {
        (1, 1)
    }
}

unsafe fn usable_worker(hwnd: HWND, min_width: i32, min_height: i32) -> bool {
    // SAFETY: Read-only window state and client rect query.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let mut rect = RECT::default();
        GetClientRect(hwnd, &mut rect).is_ok()
            && (rect.right - rect.left) >= min_width.max(1)
            && (rect.bottom - rect.top) >= min_height.max(1)
    }
}

pub fn desktop_slot() -> Result<DesktopSlot> {
    struct ScanArgs {
        worker: HWND,
        min_width: i32,
        min_height: i32,
    }
    unsafe extern "system" fn scan(window: HWND, param: LPARAM) -> BOOL {
        // SAFETY: EnumWindows calls back before result storage is dropped.
        unsafe {
            let args = &mut *(param.0 as *mut ScanArgs);
            if FindWindowExW(Some(window), None, w!("SHELLDLL_DefView"), None).is_ok() {
                let mut cur = window;
                while let Ok(worker) = FindWindowExW(None, Some(cur), w!("WorkerW"), None) {
                    if usable_worker(worker, args.min_width, args.min_height) {
                        args.worker = worker;
                        return BOOL(0);
                    }
                    if worker == cur {
                        break;
                    }
                    cur = worker;
                }
            }
        }
        BOOL(1)
    }
    // SAFETY: These are Explorer class lookups.
    unsafe {
        let progman =
            FindWindowW(w!("Progman"), None).context("Windows Explorer desktop is unavailable")?;
        let (prog_w, prog_h) = window_size(progman);
        let min_w = (prog_w * 9 / 10).max(320);
        let min_h = (prog_h * 9 / 10).max(240);
        // Win 11 24H2+: attach between SHELLDLL_DefView and WorkerW inside Progman.
        // Nesting inside the child WorkerW lets Explorer paint over our surface.
        if IsWindowVisible(progman).as_bool()
            && progman_worker_behind_icons(progman, min_w, min_h).is_some()
        {
            return Ok(DesktopSlot::Raised {
                hwnd: progman,
                expect_worker: true,
            });
        }
        // Classic Windows 10 / Windows 11 22H2-23H2: top-level WorkerW sibling
        // behind the WorkerW hosting SHELLDLL_DefView.
        let mut args = ScanArgs {
            worker: HWND(null_mut()),
            min_width: min_w,
            min_height: min_h,
        };
        let _ = EnumWindows(Some(scan), LPARAM(&mut args as *mut ScanArgs as isize));
        if !args.worker.0.is_null() {
            return Ok(DesktopSlot::WorkerW(args.worker));
        }
        bail!("Explorer has no compatible wallpaper layer")
    }
}

fn request_desktop_msg(wparam: usize, lparam: isize) {
    struct ClientAreaAnimationGuard(bool);

    impl Drop for ClientAreaAnimationGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: Restores the user's client-area animation setting to FALSE.
                let _ = unsafe {
                    SystemParametersInfoW(
                        SPI_SETCLIENTAREAANIMATION,
                        0,
                        None,
                        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                    )
                };
            }
        }
    }

    // SAFETY: Temporarily enables client-area animations if disabled so Explorer
    // honors 0x052C, then restores the flag immediately after SendMessageTimeoutW.
    unsafe {
        if let Ok(progman) = FindWindowW(w!("Progman"), None) {
            let mut prev_anim = BOOL(1);
            let got_anim = SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some((&mut prev_anim as *mut BOOL).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .is_ok();
            let enabled_temporarily = got_anim
                && prev_anim == BOOL(0)
                && SystemParametersInfoW(
                    SPI_SETCLIENTAREAANIMATION,
                    0,
                    Some(std::ptr::dangling_mut()),
                    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                )
                .is_ok();
            let _anim_guard = ClientAreaAnimationGuard(enabled_temporarily);

            let mut result = 0usize;
            let _ = SendMessageTimeoutW(
                progman,
                0x052C,
                WPARAM(wparam),
                LPARAM(lparam),
                SMTO_NORMAL | SMTO_ABORTIFHUNG,
                1000,
                Some(&mut result),
            );
        }
    }
}

pub fn request_desktop(legacy: bool) {
    if legacy {
        request_desktop_msg(0, 0);
    } else {
        request_desktop_msg(0xD, 1);
    }
}

// Find a desktop slot, asking Explorer to split WorkerW if needed.
pub fn ensure_desktop_slot() -> Result<DesktopSlot> {
    if let Ok(slot) = desktop_slot() {
        return Ok(slot);
    }
    // SAFETY: Read-only Progman lookup.
    if let Ok(progman) = unsafe { FindWindowW(w!("Progman"), None) } {
        // Try Win 11 24H2+ (0xD, 1), classic Win 10/11 (0xD, 0), and legacy (0, 0).
        for (wparam, lparam) in [(0xD, 1), (0xD, 0), (0, 0)] {
            request_desktop_msg(wparam, lparam);
            for _ in 0..8 {
                if let Ok(slot) = desktop_slot() {
                    return Ok(slot);
                }
                thread::sleep(Duration::from_millis(40));
            }
        }
        // Ultimate Modified-OS fallback: if 0x052C still did not spawn any
        // WorkerW anywhere, attach directly under SHELLDLL_DefView inside Progman.
        // SAFETY: Read-only visibility and child window lookup.
        if unsafe {
            IsWindowVisible(progman).as_bool()
                && FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), None).is_ok()
        } {
            return Ok(DesktopSlot::Raised {
                hwnd: progman,
                expect_worker: false,
            });
        }
    }
    desktop_slot()
}

pub fn wallpaper_window(host: HWND, bounds: Bounds) -> Result<Window> {
    anyhow::ensure!(
        bounds.width > 0 && bounds.height > 0,
        "Display has zero dimensions"
    );
    // SAFETY: The hidden host belongs to this daemon thread.
    unsafe {
        let module = GetModuleHandleW(None)?;
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
            SURFACE_CLASS,
            w!("Nivox wallpaper"),
            WS_CHILD | WS_DISABLED | WS_CLIPSIBLINGS,
            0,
            0,
            bounds.width as i32,
            bounds.height as i32,
            Some(host),
            None,
            Some(module.into()),
            None,
        )?;
        Ok(Window(hwnd))
    }
}

pub fn attach(window: &Window, slot: DesktopSlot, bounds: Bounds) -> Result<()> {
    // SAFETY: The caller owns the child, and it stays hidden until ready.
    unsafe {
        let parent = slot.hwnd();
        let mut origin = POINT::default();
        if !ClientToScreen(parent, &mut origin).as_bool() {
            bail!("Explorer wallpaper layer disappeared");
        }
        if let Err(error) = SetParent(window.0, Some(parent)) {
            if error.code() == ERROR_ACCESS_DENIED.to_hresult() {
                bail!("Cannot attach wallpaper because Windows Explorer is running elevated");
            }
            return Err(error).context("Attach wallpaper to Explorer");
        }
        let x = bounds.x - origin.x;
        let y = bounds.y - origin.y;
        let w = bounds.width as i32;
        let h = bounds.height as i32;
        match slot {
            DesktopSlot::WorkerW(_) => {
                // Explicitly pass physical width/height synchronously so per-monitor
                // DPI scaling during SetParent cannot shrink or clip the surface.
                SetWindowPos(
                    window.0,
                    Some(HWND_TOP),
                    x,
                    y,
                    w,
                    h,
                    SWP_FRAMECHANGED | SWP_NOACTIVATE,
                )?;
            }
            DesktopSlot::Raised { .. } => {
                // Slot directly below the icon layer so the wallpaper sits
                // behind SHELLDLL_DefView without covering the icons.
                let icons = FindWindowExW(Some(parent), None, w!("SHELLDLL_DefView"), None)
                    .context("Desktop icon layer is unavailable")?;
                SetWindowPos(
                    window.0,
                    Some(icons),
                    x,
                    y,
                    w,
                    h,
                    SWP_FRAMECHANGED | SWP_NOACTIVATE,
                )?;
            }
        }
        // Re-apply physical dimensions if mixed-DPI parent transition shifted bounds.
        let mut actual = RECT::default();
        if GetWindowRect(window.0, &mut actual).is_ok()
            && (((actual.right - actual.left) - w).abs() > 1
                || ((actual.bottom - actual.top) - h).abs() > 1)
        {
            let _ = SetWindowPos(
                window.0,
                None,
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
    Ok(())
}

/// Re-assert wallpaper Z-order and physical bounds after `ShowWindow` in case
/// Explorer shuffled desktop children while the first media frame loaded.
pub fn ensure_zorder(window: &Window, slot: DesktopSlot, bounds: Bounds) {
    // SAFETY: Read-only parent query and SetWindowPos on our own child window.
    unsafe {
        let parent = slot.hwnd();
        let mut origin = POINT::default();
        if !ClientToScreen(parent, &mut origin).as_bool() {
            return;
        }
        let x = bounds.x - origin.x;
        let y = bounds.y - origin.y;
        let w = bounds.width as i32;
        let h = bounds.height as i32;
        let insert_after = match slot {
            DesktopSlot::WorkerW(_) => HWND_TOP,
            DesktopSlot::Raised { .. } => {
                match FindWindowExW(Some(parent), None, w!("SHELLDLL_DefView"), None) {
                    Ok(icons) => icons,
                    Err(_) => return,
                }
            }
        };
        let _ = SetWindowPos(
            window.0,
            Some(insert_after),
            x,
            y,
            w,
            h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

/// Verify the wallpaper window is still attached, visible, sized to `bounds`,
/// and correctly layered relative to Explorer's desktop icons.
pub fn slot_healthy(slot: DesktopSlot, window: &Window, bounds: Bounds) -> bool {
    // SAFETY: Read-only window hierarchy, bounds, and Z-order checks.
    unsafe {
        let parent = slot.hwnd();
        if !IsWindow(Some(parent)).as_bool() || !IsWindowVisible(parent).as_bool() {
            return false;
        }
        if GetAncestor(window.0, GA_PARENT) != parent || !IsWindowVisible(window.0).as_bool() {
            return false;
        }
        let mut rect = RECT::default();
        if GetWindowRect(window.0, &mut rect).is_err() {
            return false;
        }
        let expected_right = bounds.x.saturating_add(bounds.width as i32);
        let expected_bottom = bounds.y.saturating_add(bounds.height as i32);
        if (rect.left - bounds.x).abs() > 1
            || (rect.top - bounds.y).abs() > 1
            || (rect.right - expected_right).abs() > 1
            || (rect.bottom - expected_bottom).abs() > 1
        {
            return false;
        }
        if let DesktopSlot::Raised {
            hwnd: parent,
            expect_worker,
        } = slot
        {
            let (prog_w, prog_h) = window_size(parent);
            let min_w = (prog_w * 9 / 10).max(320);
            let min_h = (prog_h * 9 / 10).max(240);
            let has_worker = progman_worker_behind_icons(parent, min_w, min_h).is_some();
            if expect_worker != has_worker {
                return false;
            }
            let Ok(icons) = FindWindowExW(Some(parent), None, w!("SHELLDLL_DefView"), None) else {
                return false;
            };
            let mut next = GetWindow(icons, GW_HWNDNEXT);
            while let Ok(hwnd) = next {
                if hwnd == window.0 {
                    return true;
                }
                let mut class_buf = [0u16; 64];
                let len = GetClassNameW(hwnd, &mut class_buf) as usize;
                if len > 0 && String::from_utf16_lossy(&class_buf[..len]) == "WorkerW" {
                    return false;
                }
                next = GetWindow(hwnd, GW_HWNDNEXT);
            }
            return false;
        }
        true
    }
}
