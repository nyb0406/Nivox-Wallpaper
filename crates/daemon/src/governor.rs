// Steps FPS down under GPU pressure and tracks fullscreen, occlusion, and battery hold.

use std::{
    ffi::c_void,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, RECT},
        Graphics::{
            Dwm::{
                DWMSBT_AUTO, DWMSBT_NONE, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
                DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_HOSTBACKDROPBRUSH, DwmGetWindowAttribute,
            },
            Gdi::{
                GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFOEXW,
                MonitorFromRect, MonitorFromWindow,
            },
        },
        System::{
            Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
            Threading::{
                GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::{
            Shell::{
                QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
                SHQueryUserNotificationState,
            },
            WindowsAndMessaging::{
                EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow,
                GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsIconic,
                IsWindowVisible, IsZoomed, WS_CAPTION, WS_EX_LAYERED, WS_EX_NOACTIVATE,
                WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
            },
        },
    },
    core::{BOOL, PWSTR},
};

/// Never step below 5 FPS at a 30 FPS base.
const FLOOR: f32 = 1.0 / 6.0;
/// Throttle Win32/DWM/power polling to avoid CPU spikes in tight message loops.
const HOLD_POLL_INTERVAL: Duration = Duration::from_millis(250);

pub struct Governor {
    /// Multiplier applied to the configured FPS; 1.0 is the full rate.
    scale: f32,
    #[allow(clippy::option_option)]
    last_adjust: Option<Instant>,
    last_hold_check: Option<Instant>,
    /// True while a fullscreen app is holding the wallpaper.
    pub fullscreen: bool,
    /// True while battery state is holding the wallpaper.
    pub battery: bool,
}

impl Default for Governor {
    fn default() -> Self {
        Self::new()
    }
}

impl Governor {
    pub fn new() -> Self {
        Self {
            scale: 1.0,
            last_adjust: Some(Instant::now()),
            last_hold_check: None,
            fullscreen: false,
            battery: false,
        }
    }

    /// Multiply the configured FPS by this to get the current target.
    pub fn scale(&self) -> f32 {
        self.scale
    }

    // Adjust FPS scale based on GPU load and frame time.
    pub fn feed(&mut self, gpu_busy: Option<f64>, frame_cost: Duration, frame_period: Duration) {
        let Some(last) = self.last_adjust else {
            self.last_adjust = Some(Instant::now());
            return;
        };
        if last.elapsed() < Duration::from_secs(2) {
            return;
        }
        // `gpu_busy` is this daemon's own GPU engine utilization; anything above
        // 45% for a background wallpaper is excessive.
        let stressed = gpu_busy.is_some_and(|gpu| gpu > 45.0) || frame_cost > frame_period * 2;
        let idle = gpu_busy.is_none_or(|gpu| gpu < 20.0) && frame_cost < frame_period;
        if stressed && self.scale > FLOOR {
            self.scale = (self.scale / 2.0).max(FLOOR);
            self.last_adjust = Some(Instant::now());
        } else if idle && self.scale < 1.0 && last.elapsed() >= Duration::from_secs(5) {
            self.scale = (self.scale * 2.0).min(1.0);
            self.last_adjust = Some(Instant::now());
        }
    }

    /// Update and report the hold state (fullscreen app / battery saver).
    pub fn should_hold(&mut self, pause_fullscreen: bool, pause_battery: bool) -> bool {
        let needs_poll = self
            .last_hold_check
            .is_none_or(|at| at.elapsed() >= HOLD_POLL_INTERVAL)
            || (!pause_fullscreen && self.fullscreen)
            || (!pause_battery && self.battery);
        if needs_poll {
            self.fullscreen = pause_fullscreen && fullscreen_app_running();
            self.battery = pause_battery && battery_saver_on();
            self.last_hold_check = Some(Instant::now());
        }
        self.fullscreen || self.battery
    }
}

// True when locked/away or a zoomed opaque window fully covers the monitor.
pub(crate) fn is_hwnd_occluded(wallpaper_hwnd: HWND) -> bool {
    // SAFETY: Read-only shell notification state and Win32 window queries.
    unsafe {
        if matches!(SHQueryUserNotificationState(), Ok(QUNS_NOT_PRESENT)) {
            return true;
        }
        let mut rect = RECT::default();
        if GetWindowRect(wallpaper_hwnd, &mut rect).is_err() {
            return false;
        }
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width <= 0 || height <= 0 {
            return true;
        }
        let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONULL);
        let target_rect = if !monitor.0.is_null() {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool() {
                let mon = info.monitorInfo.rcMonitor;
                let single_monitor = rect.left >= mon.left
                    && rect.top >= mon.top
                    && rect.right <= mon.right
                    && rect.bottom <= mon.bottom;
                if single_monitor {
                    info.monitorInfo.rcWork
                } else {
                    rect
                }
            } else {
                rect
            }
        } else {
            rect
        };

        struct Search {
            wallpaper_hwnd: HWND,
            target: RECT,
            occluded: bool,
        }

        let mut search = Search {
            wallpaper_hwnd,
            target: target_rect,
            occluded: false,
        };

        unsafe extern "system" fn check_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: `lparam` points to stack-owned `Search` for the duration of `EnumWindows`.
            let search = unsafe { &mut *(lparam.0 as *mut Search) };
            if hwnd == search.wallpaper_hwnd || is_nivox_window(hwnd) {
                return BOOL(1);
            }
            if is_desktop_shell_window(hwnd) {
                // Reached the desktop layer; anything below it cannot occlude the wallpaper.
                return BOOL(0);
            }
            // SAFETY: Read-only Win32 window visibility and style queries.
            unsafe {
                if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                    return BOOL(1);
                }
                if is_cloaked(hwnd) {
                    return BOOL(1);
                }
                let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let skip_ex = (WS_EX_LAYERED.0
                    | WS_EX_TRANSPARENT.0
                    | WS_EX_TOOLWINDOW.0
                    | WS_EX_NOACTIVATE.0
                    | WS_EX_NOREDIRECTIONBITMAP.0) as isize;
                if (ex_style & skip_ex) != 0 {
                    return BOOL(1);
                }
                if is_ignored_system_overlay(hwnd) || has_system_backdrop(hwnd) {
                    return BOOL(1);
                }
                let Some(win_rect) = extended_frame_bounds(hwnd) else {
                    return BOOL(1);
                };
                let covers_target = win_rect.left <= search.target.left
                    && win_rect.top <= search.target.top
                    && win_rect.right >= search.target.right
                    && win_rect.bottom >= search.target.bottom;
                if covers_target && IsZoomed(hwnd).as_bool() {
                    search.occluded = true;
                    return BOOL(0);
                }
            }
            BOOL(1)
        }

        let _ = EnumWindows(
            Some(check_window),
            LPARAM(&mut search as *mut Search as isize),
        );
        search.occluded
    }
}

fn is_desktop_shell_window(hwnd: HWND) -> bool {
    let mut buf = [0u16; 64];
    // SAFETY: `buf` is a writable stack buffer of length 64.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    if len == 0 {
        return false;
    }
    let name = String::from_utf16_lossy(&buf[..len]);
    matches!(name.as_str(), "Progman" | "WorkerW")
}

fn is_ignored_system_overlay(hwnd: HWND) -> bool {
    let mut buf = [0u16; 128];
    // SAFETY: `buf` is a writable stack buffer of length 128.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    if len == 0 {
        return false;
    }
    let name = String::from_utf16_lossy(&buf[..len]);
    matches!(
        name.as_str(),
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "Shell_InputSwitchTopLevelWindow"
            | "ForegroundStaging"
            | "MultitaskingViewFrame"
            | "TaskListThumbnailWnd"
            | "Xaml_WindowedPopupClass"
            | "Windows.UI.Core.CoreWindow"
            | "ApplicationFrameWindow"
    )
}

fn is_nivox_window(hwnd: HWND) -> bool {
    let mut pid = 0u32;
    // SAFETY: `pid` and `buf` are valid stack-allocated outputs for process inspection.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return false;
        }
        if pid == GetCurrentProcessId() {
            return true;
        }
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(process);
        if !ok || len == 0 {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit(['\\', '/'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("nivox-studio.exe"))
    }
}

fn has_system_backdrop(hwnd: HWND) -> bool {
    // SAFETY: Stack-local `u32` and `BOOL` buffers match DWM attribute sizes.
    unsafe {
        let mut backdrop = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&mut backdrop as *mut u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && backdrop != DWMSBT_AUTO.0 as u32
            && backdrop != DWMSBT_NONE.0 as u32
        {
            return true;
        }
        let mut host_backdrop = BOOL(0);
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_USE_HOSTBACKDROPBRUSH,
            (&mut host_backdrop as *mut BOOL).cast::<c_void>(),
            std::mem::size_of::<BOOL>() as u32,
        )
        .is_ok()
            && host_backdrop.as_bool()
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    // SAFETY: `cloaked` is a valid writable `u32`.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    }
}

fn extended_frame_bounds(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid writable `RECT`.
    unsafe {
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast::<c_void>(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
        {
            return Some(rect);
        }
        GetWindowRect(hwnd, &mut rect).ok()?;
    }
    Some(rect)
}

fn fullscreen_app_running() -> bool {
    // SAFETY: Read-only queries about shell state, foreground window, and its monitor.
    unsafe {
        if let Ok(state) = SHQueryUserNotificationState()
            && matches!(state, QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
        {
            return true;
        }
        let foreground = GetForegroundWindow();
        if foreground.0.is_null()
            || !IsWindowVisible(foreground).as_bool()
            || IsIconic(foreground).as_bool()
            || is_nivox_window(foreground)
        {
            return false;
        }
        if is_cloaked(foreground) || is_ignored_system_overlay(foreground) {
            return false;
        }
        let ex_style = GetWindowLongPtrW(foreground, GWL_EXSTYLE);
        let ignore_ex = (WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0) as isize;
        if (ex_style & ignore_ex) != 0 {
            return false;
        }
        let monitor = MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool() {
            return false;
        }
        let Some(rect) = extended_frame_bounds(foreground) else {
            return false;
        };
        let bounds = info.monitorInfo.rcMonitor;
        let covers = rect.left <= bounds.left
            && rect.top <= bounds.top
            && rect.right >= bounds.right
            && rect.bottom >= bounds.bottom;
        if !covers {
            return false;
        }
        // A borderless window covering the whole monitor (excluding desktop/shell/overlays)
        // is a fullscreen app or F11 video/game.
        let style = GetWindowLongPtrW(foreground, GWL_STYLE);
        (style & WS_CAPTION.0 as isize) != WS_CAPTION.0 as isize
    }
}

fn battery_saver_on() -> bool {
    // SAFETY: Fills a caller-owned status record.
    unsafe {
        let mut status = SYSTEM_POWER_STATUS::default();
        if GetSystemPowerStatus(&mut status).is_err() {
            return false;
        }
        // Only hold when Windows Battery/Energy Saver is actually active (SystemStatusFlag bit 0),
        // not merely whenever a laptop is unplugged from AC power.
        status.BatteryFlag != 255 && (status.SystemStatusFlag & 1) != 0
    }
}
