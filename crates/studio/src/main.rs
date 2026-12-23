#![windows_subsystem = "windows"]

mod color_picker;
mod cursor_preview;
mod live_preview;
mod style;
mod video_preview;
mod views;

use std::{
    collections::HashMap,
    fs,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Child, Command as Process, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align2, Color32, Context, Image, Rect, Ui, Vec2, ViewportCommand, pos2, vec2,
};
use nivox_shared::{
    Command, Config, Reply, Snapshot, Wallpaper, append_log, config_dir, diagnostics,
    dpi_awareness, send, updater, validate_thumbnail_path,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM},
    Graphics::Dwm::{
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmIsCompositionEnabled,
        DwmSetWindowAttribute,
    },
    System::Threading::{
        CreateMutexW, GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, ReleaseMutex,
    },
    UI::{
        Shell::ShellExecuteW,
        WindowsAndMessaging::{
            EnumWindows, GetWindowTextW, GetWindowThreadProcessId, MB_ICONERROR,
            MB_ICONINFORMATION, MB_OK, MessageBoxW, SW_RESTORE, SW_SHOWNORMAL, SetForegroundWindow,
            ShowWindow,
        },
    },
};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

use style::{MUTED, TEXT, Tone, button, child, icon, rect, text};

fn main() {
    dpi_awareness();
    install_panic_hook();
    if let Err(error) = launch() {
        let message = error.to_string();
        eprintln!("{message}");
        append_log("studio.log", "ERROR", &format!("launch failed: {message}"));
        if let Ok(dir) = config_dir() {
            let _ = fs::create_dir_all(&dir);
            let _ = fs::write(dir.join("studio-error.log"), &message);
        }
        show_fatal_error(&format!(
            "Nivox Wallpaper Studio could not start.\n\n{message}\n\nCheck %APPDATA%\\Nivox\\logs\\studio.log for details."
        ));
    }
}

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = format!("panic: {info}");
        append_log("studio.log", "PANIC", &message);
        diagnostics::record_pending_crash("studio", "PANIC", &message);
        if let Ok(dir) = config_dir() {
            let _ = fs::create_dir_all(&dir);
            let _ = fs::write(dir.join("studio-error.log"), &message);
        }
        default_hook(info);
    }));
}

fn show_fatal_error(message: &str) {
    show_message_box(message, MB_OK | MB_ICONERROR);
}

fn show_info_message(message: &str) {
    show_message_box(message, MB_OK | MB_ICONINFORMATION);
}

fn show_message_box(
    message: &str,
    flags: windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE,
) {
    let title: Vec<u16> = "Nivox Wallpaper Studio\0".encode_utf16().collect();
    let mut body: Vec<u16> = message.encode_utf16().collect();
    body.push(0);
    // SAFETY: Both pointers reference null-terminated UTF-16 buffers valid for the call.
    unsafe {
        let _ = MessageBoxW(
            None,
            windows::core::PCWSTR(body.as_ptr()),
            windows::core::PCWSTR(title.as_ptr()),
            flags,
        );
    }
}

fn dwm_composition_enabled() -> bool {
    // SAFETY: Standard Win32 DWM query with no caller pointers.
    unsafe { DwmIsCompositionEnabled() }
        .map(|enabled| enabled.as_bool())
        .unwrap_or(false)
}

fn poll_ready_future<F: std::future::Future>(future: F) -> F::Output {
    use std::pin::pin;
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

    fn noop(_: *const ()) {}
    fn clone(data: *const ()) -> RawWaker {
        RawWaker::new(data, &VTABLE)
    }
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);

    // SAFETY: The raw waker uses static no-op vtable functions and null data.
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

fn probe_wgpu_backends(safe_gpu: bool) -> wgpu::Backends {
    let make_instance = |backends: wgpu::Backends| {
        let mut desc =
            eframe::egui_wgpu::WgpuSetupCreateNew::without_display_handle().instance_descriptor;
        desc.backends = backends;
        wgpu::Instance::new(desc)
    };

    // Probe DX12 alone first so broken Vulkan ICDs or overlay hooks
    // (RTSS, Overwolf, ReShade, stale drivers) cannot segfault before startup.
    if !safe_gpu {
        let dx12 = make_instance(wgpu::Backends::DX12);
        let dx12_adapters = poll_ready_future(dx12.enumerate_adapters(wgpu::Backends::DX12));
        if !dx12_adapters.is_empty() {
            return wgpu::Backends::DX12;
        }
        append_log(
            "studio.log",
            "WARN",
            "No DX12 adapters found; probing Vulkan and GL backends",
        );
    }

    let fallback = wgpu::Backends::VULKAN | wgpu::Backends::GL;
    let instance = make_instance(fallback);
    let adapters = poll_ready_future(instance.enumerate_adapters(fallback));
    if !adapters.is_empty() {
        let has_vulkan = adapters
            .iter()
            .any(|adapter| adapter.get_info().backend == wgpu::Backend::Vulkan);
        let has_gl = adapters
            .iter()
            .any(|adapter| adapter.get_info().backend == wgpu::Backend::Gl);
        if has_vulkan && has_gl {
            wgpu::Backends::VULKAN | wgpu::Backends::GL
        } else if has_vulkan {
            wgpu::Backends::VULKAN
        } else {
            wgpu::Backends::GL
        }
    } else {
        append_log(
            "studio.log",
            "WARN",
            "No Vulkan or GL adapters found; falling back to all wgpu backends",
        );
        wgpu::Backends::DX12 | wgpu::Backends::VULKAN | wgpu::Backends::GL
    }
}

fn select_best_adapter(
    adapters: &[wgpu::Adapter],
    surface: Option<&wgpu::Surface<'_>>,
) -> Result<wgpu::Adapter, String> {
    let compatible: Vec<&wgpu::Adapter> = adapters
        .iter()
        .filter(|adapter| surface.is_none_or(|surf| adapter.is_surface_supported(surf)))
        .collect();
    let pool = if compatible.is_empty() {
        adapters.iter().collect::<Vec<_>>()
    } else {
        compatible
    };
    let score = |adapter: &&wgpu::Adapter| -> u8 {
        let info = adapter.get_info();
        let hardware_bonus = match info.device_type {
            wgpu::DeviceType::IntegratedGpu => 30,
            wgpu::DeviceType::DiscreteGpu => 25,
            wgpu::DeviceType::VirtualGpu => 15,
            wgpu::DeviceType::Other => 10,
            wgpu::DeviceType::Cpu => 0,
        };
        let backend_bonus = match info.backend {
            wgpu::Backend::Dx12 => 4,
            wgpu::Backend::Vulkan => 2,
            _ => 0,
        };
        hardware_bonus + backend_bonus
    };
    pool.into_iter().max_by_key(score).cloned().ok_or_else(|| {
        "No compatible graphics adapter found for Nivox Wallpaper Studio".to_string()
    })
}

fn launch() -> eframe::Result {
    let force_opaque = std::env::args().any(|arg| arg == "--opaque");
    let safe_gpu = std::env::args().any(|arg| arg == "--safe-gpu");
    append_log(
        "studio.log",
        "INFO",
        &format!(
            "Studio starting (version={}, opaque={}, safe_gpu={})",
            updater::CURRENT_VERSION,
            force_opaque,
            safe_gpu
        ),
    );
    // The daemon and Studio use separate singleton mutexes.
    let mutex = match unsafe { CreateMutexW(None, true, w!("Local\\NivoxStudio")) } {
        Ok(handle) => handle,
        Err(error) => {
            let message = format!("Could not initialize Studio singleton lock: {error}");
            append_log("studio.log", "ERROR", &message);
            show_fatal_error(&format!(
                "Nivox Wallpaper Studio could not start.\n\n{message}"
            ));
            return Ok(());
        }
    };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let focused = focus_existing_studio();
        let _ = unsafe { CloseHandle(mutex) };
        if !focused {
            append_log(
                "studio.log",
                "WARN",
                "Existing Studio mutex held, but no Nivox window was found",
            );
            show_info_message(
                "Nivox Wallpaper Studio is already running in the background.\n\n\
                 If the window does not appear, end nivox-studio.exe in Task Manager and try again.",
            );
        }
        return Ok(());
    }

    let remote_flags = diagnostics::load_cached_remote_flags();
    let dwm_enabled = dwm_composition_enabled();
    let want_transparent = std::env::args().any(|arg| arg == "--transparent")
        && !force_opaque
        && !remote_flags.disable_acrylic_default
        && dwm_enabled;
    append_log(
        "studio.log",
        "INFO",
        &format!(
            "Probing graphics backends (transparent={}, dwm_enabled={}, safe_gpu={})",
            want_transparent, dwm_enabled, safe_gpu
        ),
    );
    let backends = probe_wgpu_backends(safe_gpu);
    append_log(
        "studio.log",
        "INFO",
        &format!(
            "Launching Studio window (version={}, transparent={}, backends={:?})",
            updater::CURRENT_VERSION,
            want_transparent,
            backends
        ),
    );

    let result = run_studio(want_transparent, backends, remote_flags);
    // SAFETY: Release the singleton mutex before either exiting or spawning a fallback child
    // (winit forbids creating a second EventLoop in the same process).
    unsafe {
        let _ = ReleaseMutex(mutex);
        let _ = CloseHandle(mutex);
    }

    if let Err(ref error) = result {
        if want_transparent {
            append_log(
                "studio.log",
                "WARN",
                &format!("Transparent Studio launch failed, spawning --opaque fallback: {error}"),
            );
            match std::env::current_exe() {
                Ok(exe) => {
                    let mut cmd = std::process::Command::new(exe);
                    cmd.arg("--opaque");
                    if safe_gpu {
                        cmd.arg("--safe-gpu");
                    }
                    match cmd.spawn() {
                        Ok(_) => return Ok(()),
                        Err(spawn_err) => append_log(
                            "studio.log",
                            "ERROR",
                            &format!("Could not spawn --opaque fallback: {spawn_err}"),
                        ),
                    }
                }
                Err(exe_err) => append_log(
                    "studio.log",
                    "ERROR",
                    &format!("Could not resolve Studio path for fallback: {exe_err}"),
                ),
            }
        } else if !safe_gpu {
            append_log(
                "studio.log",
                "WARN",
                &format!("DX12 Studio launch failed, spawning --safe-gpu fallback: {error}"),
            );
            match std::env::current_exe() {
                Ok(exe) => {
                    let mut cmd = std::process::Command::new(exe);
                    cmd.arg("--opaque").arg("--safe-gpu");
                    match cmd.spawn() {
                        Ok(_) => return Ok(()),
                        Err(spawn_err) => append_log(
                            "studio.log",
                            "ERROR",
                            &format!("Could not spawn --safe-gpu fallback: {spawn_err}"),
                        ),
                    }
                }
                Err(exe_err) => append_log(
                    "studio.log",
                    "ERROR",
                    &format!("Could not resolve Studio path for safe-gpu fallback: {exe_err}"),
                ),
            }
        }
    }
    result
}

fn build_native_options(transparent: bool, backends: wgpu::Backends) -> eframe::NativeOptions {
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1120.0, 680.0])
            .with_resizable(false)
            .with_maximize_button(false)
            .with_decorations(false)
            .with_transparent(transparent)
            .with_drag_and_drop(true),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(ref mut create_new) =
        options.wgpu_options.wgpu_setup
    {
        create_new.instance_descriptor.backends = backends;
        create_new.power_preference = wgpu::PowerPreference::LowPower;
        create_new.native_adapter_selector = Some(Arc::new(|adapters, surface| {
            select_best_adapter(adapters, surface)
        }));
        let base_descriptor = create_new.device_descriptor.clone();
        create_new.device_descriptor = Arc::new(move |adapter| {
            let mut desc = base_descriptor(adapter);
            desc.memory_hints = wgpu::MemoryHints::MemoryUsage;
            if adapter
                .features()
                .contains(wgpu::Features::PASSTHROUGH_SHADERS)
            {
                desc.required_features |= wgpu::Features::PASSTHROUGH_SHADERS;
                // SAFETY: Passthrough shaders only run validated local HLSL via D3DCompile.
                desc.experimental_features = unsafe { wgpu::ExperimentalFeatures::enabled() };
            }
            desc
        });
    }
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!(
        "../../../assets/brand/nivox_mark_512.png"
    )) {
        options.viewport = options.viewport.with_icon(icon);
    }
    options
}

fn run_studio(
    transparent: bool,
    backends: wgpu::Backends,
    remote_flags: diagnostics::RemoteFlags,
) -> eframe::Result {
    let options = build_native_options(transparent, backends);
    eframe::run_native(
        "Nivox Wallpaper",
        options,
        Box::new(move |cc| {
            style::style(&cc.egui_ctx);
            egui_extras::install_image_loaders(&cc.egui_ctx);
            if transparent {
                let _ = window_vibrancy::apply_acrylic(cc, Some((18, 15, 28, 215)));
            }
            if let Ok(handle) = cc.window_handle()
                && let RawWindowHandle::Win32(win32) = handle.as_raw()
            {
                // SAFETY: eframe owns this HWND; DWM copies the preference.
                let _ = unsafe {
                    DwmSetWindowAttribute(
                        HWND(win32.hwnd.get() as *mut _),
                        DWMWA_WINDOW_CORNER_PREFERENCE,
                        (&DWMWCP_ROUND
                            as *const windows::Win32::Graphics::Dwm::DWM_WINDOW_CORNER_PREFERENCE)
                            .cast(),
                        4,
                    )
                };
            }
            Ok(Box::new(Studio::new(
                &cc.egui_ctx,
                cc.wgpu_render_state.clone(),
                transparent,
                remote_flags,
            )))
        }),
    )
}

fn is_existing_studio_process(hwnd: HWND) -> bool {
    let mut pid = 0u32;
    // SAFETY: `pid` and `buf` are valid stack-allocated outputs for process inspection.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == GetCurrentProcessId() {
            return false;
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

fn find_existing_studio_window() -> Option<HWND> {
    let mut found = HWND::default();
    unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let mut buf = [0u16; 64];
        // SAFETY: `buf` is a writable stack buffer of length 64.
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if len <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        if title == "Nivox Wallpaper" && is_existing_studio_process(hwnd) {
            // SAFETY: `lparam` points to `found` for the duration of `EnumWindows`.
            unsafe {
                *(lparam.0 as *mut HWND) = hwnd;
            }
            return BOOL(0);
        }
        BOOL(1)
    }
    // SAFETY: `found` lives on the stack across the synchronous `EnumWindows` call.
    unsafe {
        let _ = EnumWindows(Some(enum_window), LPARAM(&mut found as *mut HWND as isize));
    }
    (!found.0.is_null()).then_some(found)
}

fn focus_existing_studio() -> bool {
    for _ in 0..20 {
        if let Some(window) = find_existing_studio_window() {
            // SAFETY: `window` was verified to belong to another `nivox-studio.exe` process.
            unsafe {
                let _ = ShowWindow(window, SW_RESTORE);
                let _ = SetForegroundWindow(window);
            }
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

fn open_discord() -> anyhow::Result<()> {
    let url: Vec<u16> = "https://discord.gg/QkyzcuVEx\0".encode_utf16().collect();
    // SAFETY: The operation and URL are null-terminated buffers kept live for the call.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(url.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as usize <= 32 {
        anyhow::bail!("Windows could not open the Nivox Discord invite.");
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Library,
    Shaders,
    Audio,
    Displays,
    CursorEffects,
    Settings,
}

impl Page {
    const ITEMS: [(Self, &'static str, &'static str); 5] = [
        (Self::Library, "Library", "library"),
        (Self::Shaders, "HLSL Shaders", "shaders"),
        (Self::Audio, "Audio Reactive", "audio"),
        (Self::Displays, "Displays", "displays"),
        (Self::CursorEffects, "Cursor Effects", "bolt"),
    ];

    fn title(self) -> &'static str {
        if self == Self::Settings {
            return "Settings";
        }
        Self::ITEMS
            .iter()
            .find(|item| item.0 == self)
            .map_or("", |item| item.1)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Filter {
    All,
    Videos,
    Shaders,
    Web,
    Favorites,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum RotationUnit {
    Seconds,
    Minutes,
    Hours,
}

impl RotationUnit {
    const ALL: [Self; 3] = [Self::Seconds, Self::Minutes, Self::Hours];

    fn label(self) -> &'static str {
        match self {
            Self::Seconds => "Seconds",
            Self::Minutes => "Minutes",
            Self::Hours => "Hours",
        }
    }

    fn multiplier(self) -> u64 {
        match self {
            Self::Seconds => 1,
            Self::Minutes => 60,
            Self::Hours => 3600,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ReplyOrigin {
    StatusPoll,
    UserAction,
    Import,
}

enum Dialog {
    Rename { id: String, title: String },
    Remove { id: String, title: String },
}

enum UpdateState {
    Idle,
    Checking,
    Downloading {
        version: String,
        downloaded: u64,
        total: u64,
    },
    Installing {
        version: String,
    },
    UpToDate,
    PortableAvailable {
        version: String,
    },
    Failed(String),
}

enum UpdateEvent {
    Checking,
    Downloading {
        version: String,
        downloaded: u64,
        total: u64,
    },
    ReadyToInstall {
        version: String,
        installer_path: PathBuf,
        expected_sha256: String,
    },
    UpToDate {
        manual: bool,
    },
    PortableAvailable {
        version: String,
    },
    Failed {
        manual: bool,
        message: String,
    },
}

type PreviewEntry = (Option<(PathBuf, u64, u128)>, Arc<[u8]>);

struct Studio {
    page: Page,
    filter: Filter,
    search: String,
    selected: String,
    target: String,
    snapshot: Snapshot,
    connected: bool,
    connection_error: Option<String>,
    importing: bool,
    notice: Option<(String, bool, Instant)>,
    dialog: Option<Dialog>,
    previews: HashMap<String, PreviewEntry>,
    live: Option<live_preview::Preview>,
    cursor_preview: cursor_preview::CursorPreview,
    customise_id: Option<String>,
    lively_schemas: HashMap<(String, PathBuf), Vec<nivox_shared::LivelyPropertySchema>>,
    eyedropper: Option<color_picker::EyedropperSession>,
    last_web_prop_send: HashMap<(String, String), Instant>,
    last_cursor_send: Option<Instant>,
    last_tint_send: Option<Instant>,
    last_brightness_send: Option<(Instant, f32)>,
    rot_custom_value: String,
    rot_custom_unit: RotationUnit,
    rot_synced_secs: u64,
    requests: mpsc::Sender<(ReplyOrigin, Command)>,
    replies: mpsc::Receiver<(ReplyOrigin, anyhow::Result<Reply>)>,
    update_cmds: mpsc::Sender<(bool, bool)>,
    update_events: mpsc::Receiver<UpdateEvent>,
    update_state: UpdateState,
    auto_check_sent: bool,
    remote_flags: diagnostics::RemoteFlags,
    started_at: Instant,
    pending_install: Option<(String, PathBuf, String, Instant)>,
    volume: u8,
    brightness: f32,
    gain: f32,
    speed: f32,
    color: [u8; 3],
    transparent: bool,
}

impl Studio {
    fn new(
        ctx: &Context,
        render: Option<eframe::egui_wgpu::RenderState>,
        transparent: bool,
        remote_flags: diagnostics::RemoteFlags,
    ) -> Self {
        updater::cleanup_old_updates();
        let config = Config::default();
        let (requests, input) = mpsc::channel();
        let (output, replies) = mpsc::channel();
        let conn_ctx = ctx.clone();
        thread::spawn(move || connection(input, output, conn_ctx));
        let (update_cmds, update_rx) = mpsc::channel();
        let (update_tx, update_events) = mpsc::channel();
        let update_ctx = ctx.clone();
        thread::spawn(move || update_worker(update_rx, update_tx, update_ctx));
        Self {
            page: Page::Library,
            filter: Filter::All,
            search: String::new(),
            selected: config.current.clone(),
            target: String::new(),
            volume: config.volume,
            brightness: config.brightness,
            gain: config.audio_gain,
            speed: config.shader_speed,
            color: config.shader_color,
            rot_synced_secs: config.rotation.interval_secs,
            snapshot: Snapshot {
                config,
                ..Default::default()
            },
            connected: false,
            connection_error: None,
            importing: false,
            notice: None,
            dialog: None,
            previews: HashMap::new(),
            live: render.map(live_preview::Preview::new),
            cursor_preview: cursor_preview::CursorPreview::new(),
            customise_id: None,
            lively_schemas: HashMap::new(),
            eyedropper: None,
            last_web_prop_send: HashMap::new(),
            last_cursor_send: None,
            last_tint_send: None,
            last_brightness_send: None,
            rot_custom_value: "30".into(),
            rot_custom_unit: RotationUnit::Minutes,
            requests,
            replies,
            update_cmds,
            update_events,
            update_state: UpdateState::Idle,
            auto_check_sent: false,
            remote_flags,
            started_at: Instant::now(),
            pending_install: None,
            transparent,
        }
    }

    fn trigger_update_check(&mut self, manual: bool, auto_update: bool) {
        if matches!(
            self.update_state,
            UpdateState::Checking
                | UpdateState::Downloading { .. }
                | UpdateState::Installing { .. }
        ) {
            return;
        }
        if self.update_cmds.send((manual, auto_update)).is_err() && manual {
            self.update_state = UpdateState::Failed("Update worker stopped".into());
        }
    }

    fn draw_update_overlay(&self, ctx: &Context) {
        let UpdateState::Installing { version } = &self.update_state else {
            return;
        };
        egui::Window::new("Installing Update")
            .collapsible(false)
            .resizable(false)
            .title_bar(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(340.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.add_space(10.0);
                    ui.heading(format!("Installing Nivox Wallpaper v{version}..."));
                });
                ui.add_space(6.0);
                ui.label(
                    "Applying verified update in the background. Studio will reopen automatically.",
                );
            });
    }

    fn command(&mut self, command: Command) {
        if !self.connected {
            self.notice = Some((
                "Waiting for the wallpaper daemon".into(),
                true,
                Instant::now(),
            ));
            return;
        }
        if matches!(command, Command::Import(_)) {
            self.importing = true;
        }
        let origin = if matches!(command, Command::Import(_)) {
            ReplyOrigin::Import
        } else if matches!(command, Command::Status) {
            ReplyOrigin::StatusPoll
        } else {
            ReplyOrigin::UserAction
        };
        if self.requests.send((origin, command)).is_err() {
            self.importing = false;
            self.notice = Some(("The daemon connection closed".into(), true, Instant::now()));
        }
    }

    fn sync_rotation_inputs(&mut self, secs: u64) {
        self.rot_synced_secs = secs;
        if secs >= 3600 && secs.is_multiple_of(3600) {
            self.rot_custom_value = (secs / 3600).to_string();
            self.rot_custom_unit = RotationUnit::Hours;
        } else if secs >= 60 && secs.is_multiple_of(60) {
            self.rot_custom_value = (secs / 60).to_string();
            self.rot_custom_unit = RotationUnit::Minutes;
        } else {
            self.rot_custom_value = secs.to_string();
            self.rot_custom_unit = RotationUnit::Seconds;
        }
    }

    fn pick(&mut self, shaders: bool) {
        if self.importing {
            return;
        }
        let picker = rfd::FileDialog::new().set_title("Add wallpaper");
        let picker = if shaders {
            picker.add_filter("Shaders", &["wgsl", "hlsl"])
        } else {
            picker.add_filter(
                "Wallpapers",
                &["mp4", "webm", "mkv", "wgsl", "hlsl", "html", "htm", "json"],
            )
        };
        if let Some(paths) = picker.pick_files() {
            let paths: Vec<_> = paths
                .into_iter()
                .filter(|path| !path.as_os_str().is_empty())
                .collect();
            if !paths.is_empty() {
                self.command(Command::Import(paths));
            }
        }
    }

    fn select_or_apply(&mut self, id: String, apply: bool) {
        self.selected = id.clone();
        if apply {
            self.command(Command::Apply {
                id,
                display: self.target.clone(),
            });
        }
    }

    fn receive(&mut self, ctx: &Context, ui_active: bool) {
        while let Ok((origin, reply)) = self.replies.try_recv() {
            if origin == ReplyOrigin::Import {
                self.importing = false;
            }
            match reply {
                Ok(reply) => {
                    let config = &reply.snapshot.config;
                    self.previews.retain(|id, _| {
                        if config.wallpaper(id).is_some() {
                            return true;
                        }
                        ctx.forget_image(&format!("bytes://nivox-preview-{id}.png"));
                        false
                    });
                    if config.library.is_empty()
                        && let Some(live) = &mut self.live
                    {
                        live.clear();
                    }
                    if self
                        .customise_id
                        .as_deref()
                        .is_some_and(|id| config.wallpaper(id).is_none())
                    {
                        self.customise_id = None;
                    }
                    if config.wallpaper(&self.selected).is_none() {
                        self.selected = if config.wallpaper(&config.current).is_some() {
                            config.current.clone()
                        } else {
                            config
                                .library
                                .first()
                                .map_or_else(String::new, |item| item.id.clone())
                        };
                    }
                    if !self.target.is_empty()
                        && !reply
                            .snapshot
                            .displays
                            .iter()
                            .any(|display| display.id == self.target)
                    {
                        self.target.clear();
                    }
                    if !self.connected || !ui_active {
                        self.volume = config.volume;
                        self.brightness = config.brightness;
                        self.gain = config.audio_gain;
                        self.speed = config.shader_speed;
                        self.color = config.shader_color;
                        if self.rot_synced_secs != config.rotation.interval_secs {
                            self.sync_rotation_inputs(config.rotation.interval_secs);
                        }
                    }
                    self.connected = true;
                    self.connection_error = None;
                    let auto_update = reply.snapshot.config.auto_update;
                    self.snapshot = reply.snapshot;
                    if !self.auto_check_sent {
                        self.auto_check_sent = true;
                        if auto_update && !self.remote_flags.pause_auto_update {
                            self.trigger_update_check(false, true);
                        }
                    }
                    if let Some(error) = reply.error {
                        self.notice = Some((error, true, Instant::now()));
                    } else if let Some(message) = reply.message {
                        self.notice = Some((message, false, Instant::now()));
                    } else if origin == ReplyOrigin::UserAction
                        && self.notice.as_ref().is_some_and(|(_, err, _)| *err)
                    {
                        self.notice = None;
                    }
                }
                Err(error) => {
                    let message = format!("Daemon connection lost. {error}");
                    if self.connected || origin == ReplyOrigin::Import {
                        self.notice = Some((message.clone(), true, Instant::now()));
                    }
                    self.connection_error = Some(message);
                    self.connected = false;
                }
            }
        }
    }

    fn preview(&mut self, ui: &Ui, r: Rect, item: &Wallpaper, radius: egui::CornerRadius) {
        ui.painter()
            .rect_filled(r, radius, Color32::from_rgb(28, 22, 47));
        let thumb_key = item
            .thumbnail
            .as_deref()
            .and_then(validate_thumbnail_path)
            .and_then(|path| {
                let meta = fs::metadata(&path).ok()?;
                if meta.len() > 10 * 1024 * 1024 {
                    return None;
                }
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos());
                Some((path, meta.len(), modified))
            });
        let needs_reload = self
            .previews
            .get(&item.id)
            .is_none_or(|(cached_key, _)| cached_key != &thumb_key);
        if needs_reload {
            ui.ctx()
                .forget_image(&format!("bytes://nivox-preview-{}.png", item.id));
            let loaded = thumb_key
                .as_ref()
                .and_then(|(path, _, _)| fs::read(path).ok())
                .map(Arc::<[u8]>::from)
                .unwrap_or_default();
            self.previews.insert(item.id.clone(), (thumb_key, loaded));
        }
        let bytes = &self.previews[&item.id].1;
        if !bytes.is_empty() {
            let ratio = r.width() / r.height();
            let source_ratio = if item.kind.shader() {
                16.0 / 9.0
            } else {
                item.width as f32 / item.height.max(1) as f32
            };
            let factor = ratio / source_ratio;
            let uv = Rect::from_center_size(
                pos2(0.5, 0.5),
                vec2(factor.min(1.0), factor.recip().min(1.0)),
            );
            Image::from_bytes(
                format!("bytes://nivox-preview-{}.png", item.id),
                bytes.clone(),
            )
            .uv(uv)
            .corner_radius(radius)
            .paint_at(ui, r);
        } else {
            icon(
                ui,
                Rect::from_center_size(r.center(), Vec2::splat(30.0)),
                if item.kind.shader() {
                    "shaders"
                } else if item.kind.web() {
                    "displays"
                } else {
                    "play"
                },
            );
        }
    }

    fn header(&self, ui: &mut Ui, r: Rect) {
        let size = 27.0;
        let mark = rect(r.left() + 18.0, r.center().y - size * 0.5, size, size);
        ui.put(
            mark,
            Image::from_bytes(
                "bytes://nivox-brand-mark.png",
                include_bytes!("../../../assets/brand/nivox_mark_512.png"),
            )
            .fit_to_exact_size(mark.size())
            .corner_radius(7),
        );
        ui.put(
            rect(r.left() + 54.0, r.center().y - 13.0, 210.0, 26.0),
            egui::Label::new(
                egui::RichText::new("Nivox Wallpaper")
                    .size(19.0)
                    .strong()
                    .color(TEXT),
            )
            .selectable(false),
        );

        let p = ui.painter();
        let t = &self.snapshot.telemetry;
        let pill = Rect::from_center_size(r.center(), vec2(397.0, 30.0));
        style::panel(p, pill, 8);
        let online = if self.connected {
            Color32::from_rgb(67, 228, 146)
        } else {
            MUTED
        };
        p.circle_filled(pos2(pill.left() + 15.0, pill.center().y), 3.5, online);
        let fmt = |value: Option<f64>, unit: &str, precision| {
            value.map_or("—".into(), |v| format!("{v:.precision$}{unit}"))
        };
        let values = [
            format!("CPU {}", fmt(t.cpu, "%", 1)),
            format!("GPU {}", fmt(t.gpu, "%", 1)),
            format!("VRAM {}", fmt(t.vram_mb, " MB", 0)),
            format!("RAM {}", fmt(t.ram_mb, " MB", 0)),
        ];
        for (i, label) in values.iter().enumerate() {
            let x = pill.left() + 26.0 + i as f32 * 92.0;
            if i != 0 {
                p.line_segment(
                    [
                        pos2(x - 9.0, pill.top() + 8.0),
                        pos2(x - 9.0, pill.bottom() - 8.0),
                    ],
                    egui::Stroke::new(1.0, style::EDGE),
                );
            }
            text(
                p,
                pos2(x, pill.center().y),
                Align2::LEFT_CENTER,
                label,
                12.5,
                TEXT,
            );
        }
        let button_width = 42.0;
        style::drag_region(
            ui,
            rect(
                r.left(),
                r.top(),
                r.width() - button_width * 2.0 - 4.0,
                r.height(),
            ),
        );
        let chrome = [
            ("win_minimize", "Minimize", ViewportCommand::Minimized(true)),
            ("win_close", "Close Studio", ViewportCommand::Close),
        ];
        for (i, (symbol, tip, command)) in chrome.into_iter().enumerate() {
            let r = rect(
                r.right() - (2 - i) as f32 * button_width,
                r.top() + 2.0,
                button_width,
                r.height() - 4.0,
            );
            if button(ui, r, "", Some(symbol), Tone::Bare)
                .on_hover_text(tip)
                .clicked()
            {
                ui.ctx().send_viewport_cmd(command);
            }
        }
    }
}

impl eframe::App for Studio {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        if self.transparent {
            [0.0; 4]
        } else {
            [16.0 / 255.0, 17.0 / 255.0, 28.0 / 255.0, 1.0]
        }
    }

    fn logic(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        let minimized = ctx.input(|i| i.viewport().minimized == Some(true));
        if (minimized || ctx.input(|i| i.pointer.hover_pos().is_none()))
            && let Some(live) = &mut self.live
        {
            live.clear();
        }
        self.receive(ctx, !minimized && ctx.input(|i| i.pointer.any_down()));
        if !self.auto_check_sent && self.started_at.elapsed() >= Duration::from_secs(3) {
            self.auto_check_sent = true;
            let auto_update = self.snapshot.config.auto_update;
            if auto_update && !self.remote_flags.pause_auto_update {
                self.trigger_update_check(false, true);
            }
        }
        while let Ok(event) = self.update_events.try_recv() {
            match event {
                UpdateEvent::Checking => {
                    self.update_state = UpdateState::Checking;
                }
                UpdateEvent::Downloading {
                    version,
                    downloaded,
                    total,
                } => {
                    self.update_state = UpdateState::Downloading {
                        version,
                        downloaded,
                        total,
                    };
                }
                UpdateEvent::ReadyToInstall {
                    version,
                    installer_path,
                    expected_sha256,
                } => {
                    self.update_state = UpdateState::Installing {
                        version: version.clone(),
                    };
                    self.pending_install =
                        Some((version, installer_path, expected_sha256, Instant::now()));
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
                UpdateEvent::UpToDate { manual } => {
                    self.update_state = UpdateState::UpToDate;
                    if manual {
                        self.notice = Some((
                            "Nivox Wallpaper is up to date.".into(),
                            false,
                            Instant::now(),
                        ));
                    }
                }
                UpdateEvent::PortableAvailable { version } => {
                    self.update_state = UpdateState::PortableAvailable { version };
                }
                UpdateEvent::Failed { manual, message } => {
                    if manual {
                        self.update_state = UpdateState::Failed(message.clone());
                        self.notice = Some((
                            format!("Update check failed: {message}"),
                            true,
                            Instant::now(),
                        ));
                    } else {
                        // Keep automatic offline/network failures silent in the UI; they are logged.
                        self.update_state = UpdateState::Idle;
                    }
                }
            }
        }
        if let Some((version, installer_path, expected_sha256, queued_at)) =
            self.pending_install.clone()
        {
            if queued_at.elapsed() >= Duration::from_millis(180) {
                self.pending_install = None;
                append_log(
                    "studio.log",
                    "INFO",
                    &format!("Handing off to silent installer for v{version}"),
                );
                match updater::launch_silent_installer(&installer_path, &expected_sha256) {
                    Ok(()) => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Err(error) => {
                        let message = format!("Could not start update installer: {error}");
                        append_log("studio.log", "ERROR", &message);
                        self.update_state = UpdateState::Failed(message.clone());
                        self.notice = Some((message, true, Instant::now()));
                    }
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }
        let drops = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|file| file.path().to_owned())
                .filter(|path| !path.as_os_str().is_empty())
                .collect::<Vec<_>>()
        });
        if !drops.is_empty() && !self.importing {
            self.command(Command::Import(drops));
        }
    }

    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        let root = ui.max_rect();
        let nav_width = (root.width() * 0.154).clamp(148.0, 190.0);
        let inspector_width = (root.width() * 0.278).clamp(278.0, 325.0);
        let header = rect(root.left(), root.top(), root.width(), 46.0);
        let nav = rect(
            root.left(),
            header.bottom(),
            nav_width,
            root.height() - header.height(),
        );
        let inspector = rect(
            root.right() - inspector_width,
            nav.top(),
            inspector_width,
            nav.height(),
        );
        let content = Rect::from_min_max(
            pos2(nav.right(), nav.top()),
            pos2(inspector.left(), root.bottom()),
        );
        style::background(ui.painter(), root, nav, inspector, header);
        self.header(&mut child(ui, header, "header"), header);
        let mut nav_ui = child(ui, nav, "nav");
        for (i, (page, title, symbol)) in Page::ITEMS.into_iter().enumerate() {
            let r = rect(
                nav.left() + 9.0,
                nav.top() + 25.0 + i as f32 * 44.0,
                nav.width() - 18.0,
                38.0,
            );
            if style::navigation(&mut nav_ui, r, title, symbol, self.page == page).clicked() {
                self.page = page;
            }
        }
        let settings = rect(
            nav.left() + 9.0,
            nav.bottom() - 48.0,
            nav.width() - 18.0,
            38.0,
        );
        let discord = rect(nav.center().x - 19.0, settings.top() - 53.0, 38.0, 38.0);
        let discord_response = nav_ui
            .interact(
                discord,
                nav_ui.scope_id().with("discord-invite"),
                egui::Sense::click(),
            )
            .on_hover_text("Join Discord");
        let dc = discord.center();
        let icon_rect = Rect::from_center_size(dc, vec2(36.0, 36.0));
        nav_ui.put(
            icon_rect,
            Image::from_bytes(
                "bytes://nivox-discord-icon.png",
                include_bytes!("../../../assets/brand/discord_icon.png"),
            )
            .fit_to_exact_size(icon_rect.size()),
        );
        if discord_response.hovered() {
            nav_ui.painter().circle_stroke(
                dc,
                18.0,
                egui::Stroke::new(1.4, Color32::from_white_alpha(120)),
            );
        }
        if discord_response.clicked()
            && let Err(error) = open_discord()
        {
            self.external_error(error.to_string());
        }
        if style::navigation(
            &mut nav_ui,
            settings,
            "Settings",
            "settings",
            self.page == Page::Settings,
        )
        .clicked()
        {
            self.page = Page::Settings;
        }
        let center = content.shrink2(vec2(18.0, 16.0));
        self.content(&mut child(ui, center, self.page.title()), center);
        if let Some(live) = &mut self.live {
            live.finish_frame();
        }
        let right = inspector.shrink2(vec2(14.0, 15.0));
        self.inspector(&mut child(ui, right, "inspector"), right);
        self.draw_dialog(ui.ctx());
        self.draw_customise_drawer(ui.ctx());
        self.draw_update_overlay(ui.ctx());
        self.notifications(ui, content);
        color_picker::draw_eyedropper_overlay(ui.ctx(), &self.eyedropper);
    }
}

fn connection(
    commands: mpsc::Receiver<(ReplyOrigin, Command)>,
    replies: mpsc::Sender<(ReplyOrigin, anyhow::Result<Reply>)>,
    ctx: Context,
) {
    let mut first = true;
    let mut poll_at = Instant::now();
    let mut restart_at = Instant::now();
    loop {
        let (origin, command) =
            match commands.recv_timeout(poll_at.saturating_duration_since(Instant::now())) {
                Ok(pair) => pair,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    poll_at = Instant::now() + Duration::from_secs(3);
                    (ReplyOrigin::StatusPoll, Command::Status)
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
        let is_bg_poll = origin == ReplyOrigin::StatusPoll;
        let mut reply = send(&command);
        // Restart the daemon whenever it is unreachable, not just once, so a
        // crashed wallpaper engine comes back on its own. Cooldown prevents
        // process-spawn spam while it is starting up.
        if reply.is_err() && (first || restart_at.elapsed() >= Duration::from_secs(5)) {
            restart_at = Instant::now();
            reply = start_daemon().and_then(|mut child| {
                let until = Instant::now() + Duration::from_secs(8);
                loop {
                    match send(&Command::Status) {
                        Ok(status) => {
                            if matches!(command, Command::Status) {
                                break Ok(status);
                            }
                            break send(&command);
                        }
                        Err(_) => {
                            if let Ok(Some(exit)) = child.try_wait() {
                                let detail = last_daemon_log()
                                    .map(|line| format!(": {line}"))
                                    .unwrap_or_default();
                                anyhow::bail!("Wallpaper daemon exited ({exit}){detail}");
                            }
                            if Instant::now() >= until {
                                anyhow::bail!("Timed out waiting for the wallpaper daemon.");
                            }
                            thread::sleep(Duration::from_millis(150));
                        }
                    }
                }
            });
        }
        first = false;
        if replies.send((origin, reply)).is_err() {
            break;
        }
        let minimized = ctx.input(|i| i.viewport().minimized == Some(true));
        if !minimized || !is_bg_poll {
            ctx.request_repaint();
        }
    }
}

fn start_daemon() -> anyhow::Result<Child> {
    let exe = std::env::current_exe()?.with_file_name("nivox-daemon.exe");
    let child = Process::new(exe)
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(child)
}

fn last_daemon_log() -> Option<String> {
    let path: PathBuf = config_dir().ok()?.join("logs").join("daemon.log");
    let contents = fs::read_to_string(path).ok()?;
    contents
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_owned())
}

fn update_worker(
    commands: mpsc::Receiver<(bool, bool)>,
    events: mpsc::Sender<UpdateEvent>,
    ctx: Context,
) {
    while let Ok((mut manual, mut auto_update)) = commands.recv() {
        while let Ok((next_manual, next_auto)) = commands.try_recv() {
            manual |= next_manual;
            auto_update |= next_auto;
        }
        if !manual && !auto_update {
            continue;
        }
        let _ = events.send(UpdateEvent::Checking);
        ctx.request_repaint();

        match updater::check_latest() {
            Ok(None) => {
                let _ = events.send(UpdateEvent::UpToDate { manual });
            }
            Ok(Some(info)) => {
                append_log(
                    "studio.log",
                    "INFO",
                    &format!("Found GitHub release update v{}", info.version),
                );
                if !updater::is_installed_copy() {
                    let _ = events.send(UpdateEvent::PortableAvailable {
                        version: info.version,
                    });
                    ctx.request_repaint();
                    continue;
                }
                if !manual && updater::recently_failed(&info.version) {
                    append_log(
                        "studio.log",
                        "WARN",
                        &format!(
                            "Skipping auto-update to v{} due to recent failed attempt",
                            info.version
                        ),
                    );
                    let _ = events.send(UpdateEvent::UpToDate { manual: false });
                    ctx.request_repaint();
                    continue;
                }

                updater::record_attempt(&info.version);
                let _ = events.send(UpdateEvent::Downloading {
                    version: info.version.clone(),
                    downloaded: 0,
                    total: info.installer_size,
                });
                ctx.request_repaint();

                let mut last_report = Instant::now();
                let mut last_bytes = 0u64;
                let expected_sha256 = info.expected_sha256.clone();
                let download_result = updater::download_and_verify(&info, |downloaded, total| {
                    if downloaded.saturating_sub(last_bytes) >= 128 * 1024
                        || last_report.elapsed() >= Duration::from_millis(120)
                        || (total > 0 && downloaded >= total)
                    {
                        last_bytes = downloaded;
                        last_report = Instant::now();
                        let _ = events.send(UpdateEvent::Downloading {
                            version: info.version.clone(),
                            downloaded,
                            total,
                        });
                        ctx.request_repaint();
                    }
                });

                match download_result {
                    Ok(installer_path) => {
                        append_log(
                            "studio.log",
                            "INFO",
                            &format!(
                                "Downloaded and verified installer for v{} at {}",
                                info.version,
                                installer_path.display()
                            ),
                        );
                        let _ = events.send(UpdateEvent::ReadyToInstall {
                            version: info.version,
                            installer_path,
                            expected_sha256,
                        });
                    }
                    Err(error) => {
                        append_log(
                            "studio.log",
                            "ERROR",
                            &format!("Update download/verification failed: {error:#}"),
                        );
                        let _ = events.send(UpdateEvent::Failed {
                            manual,
                            message: error.to_string(),
                        });
                    }
                }
            }
            Err(error) => {
                append_log(
                    "studio.log",
                    "WARN",
                    &format!("Update check failed: {error:#}"),
                );
                let _ = events.send(UpdateEvent::Failed {
                    manual,
                    message: error.to_string(),
                });
            }
        }
        ctx.request_repaint();
    }
}
