use std::{
    io::Write,
    mem::size_of,
    os::windows::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HLOCAL, LPARAM, LocalFree, RECT, WIN32_ERROR},
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW},
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::{
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
                RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegGetValueW,
                RegSetValueExW,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
        UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            GetDpiForMonitor, MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
        },
    },
    core::{BOOL, PCWSTR, PWSTR, w},
};

const RUN_KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const TASK_NAME: &str = "\\Nivox Wallpaper";
const APP_NAME: windows::core::PCWSTR = w!("Nivox Wallpaper");
const LEGACY_APP_NAME: windows::core::PCWSTR = w!("Nivox");

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Display {
    pub id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub primary: bool,
}

impl Display {
    pub fn label(&self) -> &str {
        self.id.rsplit('\\').next().unwrap_or(&self.id)
    }
}

pub fn dpi_awareness() {
    // SAFETY: Set DPI awareness before this process creates windows.
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
        }
    }
}

pub fn displays() -> Vec<Display> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: EnumDisplayMonitors calls back with a live monitor and output vector.
        if unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
            let bounds = info.monitorInfo.rcMonitor;
            if bounds.right <= bounds.left || bounds.bottom <= bounds.top {
                return BOOL(1);
            }
            let (mut dx, mut dy) = (96, 96);
            let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
            let name: Vec<_> = info
                .szDevice
                .into_iter()
                .take_while(|ch| *ch != 0)
                .collect();
            unsafe { &mut *(data.0 as *mut Vec<Display>) }.push(Display {
                id: String::from_utf16_lossy(&name),
                x: bounds.left,
                y: bounds.top,
                width: (bounds.right - bounds.left) as u32,
                height: (bounds.bottom - bounds.top) as u32,
                dpi: dx.max(96),
                primary: info.monitorInfo.dwFlags & 1 != 0,
            });
        }
        BOOL(1)
    }
    let mut displays = Vec::<Display>::new();
    // SAFETY: The callback ends before its output vector is dropped.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut displays as *mut _ as isize),
        )
    };
    displays.sort_by_key(|display| (!display.primary, display.x, display.y));
    displays
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned Win32 handle opened by this process.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct LocalAllocString(PWSTR);

impl Drop for LocalAllocString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `ConvertSidToStringSidW` and must be freed via `LocalFree`.
            let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0.cast()))) };
        }
    }
}

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned registry key handle opened by this process.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

fn current_user_sid() -> anyhow::Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle and `token` is a valid out pointer.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .context("Open current process token")?;
    let token = OwnedHandle(token);

    let mut needed = 0u32;
    // SAFETY: Probing required buffer length with `None` and zero length is valid; `needed` receives the byte count.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
    anyhow::ensure!(
        needed as usize >= size_of::<TOKEN_USER>(),
        "Invalid TokenUser buffer size"
    );

    let mut buffer = vec![0u8; needed as usize];
    // SAFETY: `buffer` has `needed` bytes and remains alive for `GetTokenInformation` and `ConvertSidToStringSidW`.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .context("Query TokenUser from process token")?;

    // SAFETY: `GetTokenInformation` succeeded with at least `size_of::<TOKEN_USER>()` bytes; read unaligned from `u8` buffer.
    let token_user = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<TOKEN_USER>()) };
    let mut sid_ptr = PWSTR::null();
    // SAFETY: `token_user.User.Sid` points into `buffer` which outlives this call; `sid_ptr` is freed by `LocalAllocString`.
    unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_ptr) }
        .context("Convert user SID to string")?;
    let sid_guard = LocalAllocString(sid_ptr);

    // SAFETY: `ConvertSidToStringSidW` produces a valid NUL-terminated UTF-16 SID string.
    let sid = unsafe { sid_guard.0.to_string() }.context("Decode user SID string")?;
    anyhow::ensure!(
        sid.strip_prefix("S-1-").is_some_and(|id| {
            !id.is_empty() && id.chars().all(|c| c.is_ascii_digit() || c == '-')
        }),
        "Could not resolve the current Windows account for startup"
    );
    Ok(sid)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScheduledTaskState {
    Missing,
    Enabled,
    Disabled,
    QueryFailed,
}

fn parse_task_xml_enabled(xml: &str) -> bool {
    let compact: String = xml.chars().filter(|c| !c.is_whitespace()).collect();
    let lower = compact.to_ascii_lowercase();
    let scope = match (lower.find("<settings>"), lower.find("</settings>")) {
        (Some(start), Some(end)) if start < end => &lower[start..end],
        _ => return true,
    };
    !scope.contains("<enabled>false</enabled>")
}

fn scheduled_task_state() -> ScheduledTaskState {
    let Ok(output) = task_command(["/Query", "/TN", TASK_NAME, "/XML"]) else {
        return ScheduledTaskState::QueryFailed;
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
        let stdout = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
        let combined = format!("{stderr} {stdout}");
        if combined.contains("cannot find") || combined.contains("does not exist") {
            return ScheduledTaskState::Missing;
        }
        return ScheduledTaskState::QueryFailed;
    }
    let xml = String::from_utf8_lossy(&output.stdout);
    if parse_task_xml_enabled(&xml) {
        ScheduledTaskState::Enabled
    } else {
        ScheduledTaskState::Disabled
    }
}

fn task_exists() -> bool {
    matches!(
        scheduled_task_state(),
        ScheduledTaskState::Enabled | ScheduledTaskState::Disabled
    )
}

fn has_run_startup_value(name: windows::core::PCWSTR) -> bool {
    let mut size = 0u32;
    // SAFETY: Queries only the byte size of an existing `REG_SZ` value under HKCU Run.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            name,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    status == WIN32_ERROR(0) && size > 2
}

fn set_run_startup_value(exe: &Path) -> anyhow::Result<()> {
    let exe_str = exe.to_str().context("Invalid startup executable path")?;
    let quoted = format!("\"{exe_str}\"");
    let wide: Vec<u8> = quoted
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut key = HKEY::default();
    // SAFETY: Creates or opens only `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` with `KEY_SET_VALUE`.
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    }
    .ok()
    .context("Open HKCU Run registry key")?;
    let key = OwnedRegKey(key);
    // SAFETY: `key.0` is a valid open handle with `KEY_SET_VALUE`, and `wide` is NUL-terminated UTF-16LE.
    unsafe { RegSetValueExW(key.0, APP_NAME, Some(0), REG_SZ, Some(&wide)) }
        .ok()
        .context("Write HKCU Run startup value")?;
    Ok(())
}

fn register_scheduled_task(validated_exe: &Path) -> anyhow::Result<()> {
    let sid = current_user_sid()?;
    let exe = validated_exe
        .to_str()
        .context("Invalid startup executable path")?
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;");
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers><LogonTrigger><UserId>{sid}</UserId><Delay>PT5S</Delay></LogonTrigger></Triggers>
  <Principals><Principal id="User"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="User"><Exec><Command>{exe}</Command></Exec></Actions>
</Task>"#
    );
    let mut task = tempfile::NamedTempFile::new()?;
    task.write_all(&[0xFF, 0xFE])?;
    let utf16: Vec<_> = xml.encode_utf16().flat_map(u16::to_le_bytes).collect();
    task.write_all(&utf16)?;
    task.flush()?;
    let task = task.into_temp_path();
    let path = task.to_str().context("Invalid task XML path")?;
    let output = task_command(["/Create", "/TN", TASK_NAME, "/XML", path, "/F"])?;
    if !output.status.success() {
        anyhow::bail!(
            "Could not register the Nivox Wallpaper logon task: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub fn startup_enabled() -> bool {
    if cfg!(test) {
        return false;
    }
    scheduled_task_state() == ScheduledTaskState::Enabled || has_run_startup_value(APP_NAME)
}

/// Returns `true` when daemon startup should automatically register or refresh
/// Windows auto-start without overriding an explicit user `false` or disabled Task Scheduler
/// entry, and without polluting local Cargo `target\debug\` / test binaries.
pub fn should_auto_register_startup(exe: &Path, start_with_windows: bool) -> bool {
    if cfg!(test) || !start_with_windows || is_dev_or_test_exe(exe) {
        return false;
    }
    !matches!(
        scheduled_task_state(),
        ScheduledTaskState::Disabled | ScheduledTaskState::QueryFailed
    )
}

fn is_dev_or_test_exe(exe: &Path) -> bool {
    let norm = exe
        .to_string_lossy()
        .to_ascii_lowercase()
        .replace('/', "\\");
    norm.contains("\\target\\debug\\")
        || norm.contains("\\target\\release\\")
        || norm.contains("\\target\\llvm-cov-target\\")
        || norm.contains("\\deps\\")
}

pub fn set_startup(exe: Option<&Path>) -> anyhow::Result<()> {
    if cfg!(test) {
        return Ok(());
    }
    if let Some(exe) = exe {
        let validated_exe =
            crate::validate_local_file(exe, None).context("Invalid startup executable path")?;
        anyhow::ensure!(
            validated_exe
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")),
            "Startup target must be an executable"
        );
        if is_dev_or_test_exe(&validated_exe) {
            let msg = format!(
                "Manual startup registration targets a dev/target executable: {}",
                validated_exe.display()
            );
            crate::append_log("daemon.log", "WARN", &msg);
            eprintln!("WARNING: {msg}");
        }
        match register_scheduled_task(&validated_exe) {
            Ok(()) => {
                delete_startup_value(LEGACY_APP_NAME)?;
                delete_startup_value(APP_NAME)?;
            }
            Err(task_err) => {
                set_run_startup_value(&validated_exe).with_context(|| {
                    format!(
                        "Could not register logon task ({task_err:#}) or HKCU Run startup value"
                    )
                })?;
                delete_startup_value(LEGACY_APP_NAME)?;
            }
        }
    } else {
        if task_exists() {
            let output = task_command(["/Delete", "/TN", TASK_NAME, "/F"])?;
            if !output.status.success() {
                anyhow::bail!(
                    "Could not remove the Nivox Wallpaper logon task: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
        }
        delete_startup_value(APP_NAME)?;
        delete_startup_value(LEGACY_APP_NAME)?;
    }
    Ok(())
}

fn task_command<const N: usize>(args: [&str; N]) -> std::io::Result<std::process::Output> {
    system_command("schtasks.exe", args)
}

fn system_command<const N: usize>(
    name: &str,
    args: [&str; N],
) -> std::io::Result<std::process::Output> {
    let binary = crate::system_executable(name).map_err(std::io::Error::other)?;
    Command::new(binary)
        .args(args)
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .output()
}

fn delete_startup_value(name: windows::core::PCWSTR) -> anyhow::Result<()> {
    // SAFETY: Deletes only the named startup value.
    let result = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, name) };
    if result != WIN32_ERROR(2) && result != WIN32_ERROR(3) {
        result.ok()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_user_sid_resolves_valid_sid() {
        let sid = current_user_sid().expect("current_user_sid should succeed on Windows");
        assert!(sid.starts_with("S-1-"), "unexpected SID format: {sid}");
    }

    #[test]
    fn startup_auto_register_skips_disabled_and_dev_builds() {
        let installed =
            Path::new(r"C:\Users\Alice\AppData\Local\Programs\Nivox Wallpaper\nivox-daemon.exe");
        let debug_bin = Path::new(r"C:\repo\target\debug\nivox-daemon.exe");
        let release_bin = Path::new(r"C:\repo\target\release\nivox-daemon.exe");
        let deps_bin = Path::new(r"C:\repo\target\release\deps\nivox_shared-1234.exe");

        assert!(is_dev_or_test_exe(debug_bin));
        assert!(is_dev_or_test_exe(release_bin));
        assert!(is_dev_or_test_exe(deps_bin));
        assert!(!is_dev_or_test_exe(installed));
        // Under `cfg!(test)`, OS startup registration checks always return false.
        assert!(!startup_enabled());
        assert!(!should_auto_register_startup(installed, true));
        assert!(!should_auto_register_startup(installed, false));
        assert!(set_startup(Some(installed)).is_ok());
        assert!(set_startup(None).is_ok());
    }

    #[test]
    fn parse_task_xml_respects_disabled_tasks() {
        assert!(parse_task_xml_enabled(
            "<Task><Settings><Enabled>true</Enabled></Settings></Task>"
        ));
        assert!(parse_task_xml_enabled("<Task><Settings></Settings></Task>"));
        // Disabled trigger elements outside <Settings> must not mark the whole task disabled.
        assert!(parse_task_xml_enabled(
            "<Task><Triggers><LogonTrigger><Enabled>false</Enabled></LogonTrigger></Triggers><Settings><Enabled>true</Enabled></Settings></Task>"
        ));
        assert!(!parse_task_xml_enabled(
            "<Task><Settings><Enabled>false</Enabled></Settings></Task>"
        ));
        assert!(!parse_task_xml_enabled(
            "<Task><Settings><Enabled>\n  FALSE \n</Enabled></Settings></Task>"
        ));
    }
}
