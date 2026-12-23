#![windows_subsystem = "windows"]

mod audio;
mod governor;
mod overlay;
mod proxy;
mod shader;
mod shell;
mod telemetry;
mod video;
mod web;

use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::{Cursor, Write},
    path::{Path, PathBuf},
    process::{Command as Process, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use nivox_shared::{
    ALL_DISPLAYS, Command, Config, Display, Fps, Kind, RESUME_MESSAGE, Reply, Scaling, Snapshot,
    Wallpaper, append_log, config_dir, config_has_default_match, config_path, displays,
    dpi_awareness, find_web_info_file, is_web_info_filename, listen, read_message,
    resolve_lively_source, sanitize_brightness, send, set_startup,
    shaders::{MAX_SHADER_BYTES, read_hlsl},
    should_auto_register_startup, startup_enabled, storage, validate_local_file, validate_safe_id,
    validate_thumbnail_path, write_message,
};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};
use windows::Win32::System::{
    Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
    ProcessStatus::EmptyWorkingSet,
    Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, CreateMutexW, GetCurrentProcess, GetCurrentThread,
        PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, ReleaseMutex, SetPriorityClass,
        SetProcessInformation, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        THREAD_MODE_BACKGROUND_END,
    },
};
use windows::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, S_FALSE, S_OK, WPARAM,
    },
    UI::{
        Input::KeyboardAndMouse::{
            MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey, VK_RIGHT,
        },
        WindowsAndMessaging::*,
    },
};
use windows::core::w;

const HOTKEY: i32 = 1;

fn main() {
    std::panic::set_hook(Box::new(|info| {
        let message = info.to_string();
        append_log("daemon.log", "PANIC", &message);
        nivox_shared::diagnostics::record_pending_crash("daemon", "PANIC", &message);
    }));
    dpi_awareness();
    if let Err(error) = run() {
        eprintln!("{error:#}");
        log_error(&format!("{error:#}"));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref().and_then(|arg| arg.to_str()) {
        Some("--enable-startup") => {
            set_startup(Some(std::env::current_exe()?.as_path()))?;
            return Ok(());
        }
        Some("--disable-startup") => {
            set_startup(None)?;
            return Ok(());
        }
        Some("--status") => {
            println!(
                "{}",
                serde_json::to_string_pretty(&send(&Command::Status)?)?
            );
            return Ok(());
        }
        Some("--command-file") => {
            let path = args.next().context("A JSON command file is required")?;
            let validated = validate_local_file(Path::new(&path), Some(2 * 1024 * 1024))?;
            let cmd = serde_json::from_slice(&fs::read(validated)?)?;
            println!("{}", serde_json::to_string_pretty(&send(&cmd)?)?);
            return Ok(());
        }
        Some("--exit") => {
            let _ = send(&Command::Exit);
            return Ok(());
        }
        Some(_) => bail!("Unknown Nivox command"),
        None => {}
    }
    // Enforce a single daemon instance cleanly so logon + Studio launches never race on the pipe.
    // SAFETY: Creates or opens a per-session named mutex for the daemon lifetime.
    let mutex = unsafe { CreateMutexW(None, true, w!("Local\\NivoxDaemon")) }
        .context("Create Nivox daemon singleton")?;
    struct MutexGuard(windows::Win32::Foundation::HANDLE);
    impl Drop for MutexGuard {
        fn drop(&mut self) {
            // SAFETY: Releases and closes the mutex acquired above.
            unsafe {
                let _ = ReleaseMutex(self.0);
                let _ = CloseHandle(self.0);
            }
        }
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let _ = unsafe { CloseHandle(mutex) };
        let wait_until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_until {
            if send(&Command::Status).is_ok() {
                append_log(
                    "daemon.log",
                    "INFO",
                    "Daemon already running and responsive; exiting duplicate launch",
                );
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        append_log(
            "daemon.log",
            "WARN",
            "Daemon singleton mutex is held but Status pipe did not respond within 2s",
        );
        return Ok(());
    }
    let _mutex_guard = MutexGuard(mutex);
    let listener = match listen() {
        Ok(listener) => listener,
        Err(_) if send(&Command::Status).is_ok() => return Ok(()),
        Err(error) => return Err(error).context("Start Nivox named pipe"),
    };
    // Lock the daemon main thread into COM STA once for the lifetime of the process
    // so Tray, Explorer shell, Media Foundation, and WebView2 share one consistent apartment.
    // SAFETY: Paired with `_sta_guard` drop after `daemon` and `tray` are torn down.
    let sta_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    struct StaComGuard(bool);
    impl Drop for StaComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: Balances the startup STA `CoInitializeEx` on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }
    let _sta_guard = if sta_hr == S_OK || sta_hr == S_FALSE {
        StaComGuard(true)
    } else {
        sta_hr.ok().context("Initialize daemon COM STA apartment")?;
        StaComGuard(true)
    };
    // Media Foundation is initialized lazily only if a video wallpaper or import is used.
    // Run the whole daemon below normal priority so wallpaper decode and
    // rendering always yield to whatever the user is actually doing.
    // SAFETY: Lowers this process's own scheduling priority.
    let _ = unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) };
    // EcoQoS: tell Windows this is background work so it schedules the daemon
    // on efficiency cores and keeps thermal headroom for the foreground.
    let throttling = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    };
    // SAFETY: Opts this process in to Windows' background QoS level.
    let _ = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &throttling as *const PROCESS_POWER_THROTTLING_STATE as *const core::ffi::c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    let config_missing = config_path().map(|path| !path.exists()).unwrap_or(false);
    let (config, config_loaded_cleanly) = Config::load_with_clean_flag()?;
    if config_missing && let Err(error) = config.save() {
        log_error(&format!("Could not save initial config: {error:#}"));
    }
    if config_loaded_cleanly {
        if let Err(error) = storage::sweep_orphaned_proxies(&config.library) {
            log_error(&format!("Could not sweep orphaned proxies: {error:#}"));
        }
    } else {
        append_log(
            "daemon.log",
            "WARN",
            "Skipped proxy cache sweep because config.json failed to parse cleanly.",
        );
    }
    // Register or refresh auto-start when `start_with_windows` is enabled;
    // never silently re-enable if the user explicitly configured `false`.
    if let Ok(exe) = std::env::current_exe()
        && should_auto_register_startup(&exe, config.start_with_windows)
        && let Err(error) = set_startup(Some(&exe))
    {
        log_error(&format!("Could not register the logon task: {error:#}"));
    }
    let events = shell::Events::new()?;
    let hwnd = events.window.0;
    let (tx, rx) = mpsc::channel();
    let endpoint = Endpoint {
        target: hwnd.0 as isize,
        tx,
    };
    let mut tray_cursor_on = config.cursor.effect != nivox_shared::CursorEffectKind::None;
    let tray = Tray::new(endpoint.clone(), !config.library.is_empty(), tray_cursor_on)?;
    let proxy_endpoint = endpoint.clone();
    let startup_endpoint = endpoint.clone();
    let seed_endpoint = endpoint.clone();
    let pipe_endpoint = endpoint.clone();
    thread::spawn(move || pipe_loop(listener, pipe_endpoint));
    let (proxy_tx, proxy_rx) = mpsc::channel();
    thread::Builder::new()
        .name("Nivox Wallpaper proxy".into())
        .spawn(move || {
            while let Ok(job) = proxy_rx.recv() {
                // Debounce a burst of jobs once, then build the whole batch
                // back to back instead of waiting again for every job.
                let mut batch = vec![job];
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    match proxy_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    {
                        Ok(job) => batch.push(job),
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
                for job in batch {
                    // SAFETY: This worker changes only its own scheduling priority.
                    let background = unsafe {
                        SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN).is_ok()
                    };
                    let result = proxy::build(&job).map_err(|error| format!("{error:#}"));
                    if background {
                        // SAFETY: Ends the background mode started above on this thread.
                        let _ = unsafe {
                            SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END)
                        };
                    }
                    proxy_endpoint.post(Request::ProxyReady(job, result));
                }
            }
        })?;
    let startup_expected = config.start_with_windows;
    let existing_paths: HashSet<String> = config
        .library
        .iter()
        .filter_map(|item| {
            item.path
                .as_ref()
                .map(|path| path.to_string_lossy().to_ascii_lowercase())
        })
        .collect();
    let need_sleepy_cat = !config
        .seeded_defaults
        .iter()
        .any(|slug| slug.eq_ignore_ascii_case("sleepy-cat"));
    let sleepy_cat_matched =
        need_sleepy_cat && config_has_default_match(&config.library, "sleepy-cat");
    let need_examples = !config.seeded_examples;
    let mut daemon = Daemon::new(config, hwnd, proxy_tx);
    daemon.update_hotkey();
    daemon.refresh();
    thread::spawn(move || {
        startup_endpoint.post(Request::Startup(startup_expected && startup_enabled()));
    });
    if need_sleepy_cat || need_examples {
        let _ = thread::Builder::new()
            .name("Nivox Wallpaper seed".into())
            .spawn(move || {
                let outcome = seed_startup_items(
                    need_sleepy_cat,
                    sleepy_cat_matched,
                    need_examples,
                    &existing_paths,
                );
                seed_endpoint.post(Request::SeedResult(outcome));
            });
    }
    let mut running = true;
    let mut tray_paused = false;
    let mut tray_has_wallpapers = !daemon.config.library.is_empty();
    // Logon storms Explorer with setting/display changes; coalesce the burst
    // into a single engine refresh instead of rebuilding over and over.
    const MAX_PUMP_MESSAGES: usize = 64;
    let mut refresh_at: Option<Instant> = None;
    while running {
        let mut message = MSG::default();
        let mut pumped = 0usize;
        // SAFETY: This process owns the message queue and its windows.
        unsafe {
            while pumped < MAX_PUMP_MESSAGES
                && PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool()
            {
                pumped += 1;
                match message.message {
                    WM_QUIT => running = false,
                    shell::REFRESH => {
                        refresh_at
                            .get_or_insert_with(|| Instant::now() + Duration::from_millis(800));
                    }
                    WM_HOTKEY if message.wParam.0 == HOTKEY as usize => {
                        let _ = daemon.run_command(Command::Next);
                    }
                    _ => {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
        }
        if let Some(at) = refresh_at
            && Instant::now() >= at
        {
            refresh_at = None;
            daemon.refresh();
        }
        for request in rx.try_iter() {
            match request {
                Request::Pipe(command, reply) => {
                    let result = daemon.run_command(command);
                    let _ = reply.send(daemon.reply(result));
                }
                Request::Stop => running = false,
                Request::StartImport(paths, reply) => {
                    let lib_snapshot = daemon.config.library.clone();
                    let import_endpoint = endpoint.clone();
                    thread::spawn(move || {
                        import_endpoint.post(Request::Import(
                            import_files_with_dedup(paths, lib_snapshot),
                            reply,
                        ));
                    });
                }
                Request::Import(result, reply) => {
                    let result = result.and_then(|outcome| daemon.save_import(outcome));
                    let _ = reply.send(daemon.reply(result));
                }
                Request::SeedResult(outcome) => {
                    daemon.apply_seed(outcome);
                }
                Request::ProxyReady(job, result) => daemon.proxy_finished(job, result),
                Request::Startup(enabled) => daemon.startup = enabled,
                Request::Tray(action) => {
                    let result = match action {
                        TrayAction::Open => open_studio(),
                        TrayAction::Toggle => daemon
                            .run_command(Command::Pause(!daemon.config.paused))
                            .map(|_| ()),
                        TrayAction::Next => daemon.run_command(Command::Next).map(|_| ()),
                        TrayAction::ToggleCursor => {
                            daemon.run_command(Command::ToggleCursorEffects).map(|_| ())
                        }
                        TrayAction::Exit => {
                            running = false;
                            Ok(())
                        }
                    };
                    if let Err(error) = result {
                        log_error(&format!("{error:#}"));
                    }
                }
            }
        }
        let has_wallpapers = !daemon.config.library.is_empty();
        if tray_has_wallpapers != has_wallpapers {
            tray_has_wallpapers = has_wallpapers;
            tray.toggle.set_enabled(has_wallpapers);
            tray.next.set_enabled(has_wallpapers);
        }
        daemon.draw();
        if tray_paused != daemon.config.paused {
            tray_paused = daemon.config.paused;
            tray.toggle
                .set_text(if tray_paused { "Resume" } else { "Pause" });
        }
        let cursor_on = daemon.config.cursor.effect != nivox_shared::CursorEffectKind::None;
        if tray_cursor_on != cursor_on {
            tray_cursor_on = cursor_on;
            tray.cursor_toggle.set_text(if cursor_on {
                "Cursor Effects: On"
            } else {
                "Cursor Effects: Off"
            });
        }
        if running {
            let mut timeout = daemon.wait();
            if let Some(at) = refresh_at {
                let until_refresh =
                    u32::try_from(at.saturating_duration_since(Instant::now()).as_millis())
                        .unwrap_or(u32::MAX);
                timeout = timeout.min(until_refresh);
            }
            // SAFETY: No handles are passed; the call wakes on input or timeout.
            unsafe {
                MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
        }
    }
    drop(daemon);
    drop(tray);
    tray_icon::TrayIconEvent::set_event_handler(None::<fn(tray_icon::TrayIconEvent)>);
    MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
    Ok(())
}

fn log_error(error: &str) {
    static RECENT_ERRORS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    const ERROR_LOG_COOLDOWN: Duration = Duration::from_secs(10);
    let now = Instant::now();
    let map = RECENT_ERRORS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        let key: String = error.chars().take(160).collect();
        if let Some(prev) = guard.get(&key)
            && now.duration_since(*prev) < ERROR_LOG_COOLDOWN
        {
            return;
        }
        if guard.len() >= 64 {
            guard.retain(|_, at| now.duration_since(*at) < ERROR_LOG_COOLDOWN);
        }
        guard.insert(key, now);
    }

    append_log("daemon.log", "ERROR", error);
    if let Ok(dir) = config_dir() {
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("nivox.log");
        // Keep the log bounded so it can never grow without limit.
        if fs::metadata(&path).is_ok_and(|meta| meta.len() > 1_000_000) {
            let _ = fs::rename(&path, dir.join("nivox.log.old"));
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(file, "{error}");
        }
    }
}

type PipeReply = mpsc::SyncSender<Reply>;

struct SeedOutcome {
    default_item: Option<Wallpaper>,
    record_sleepy_cat: bool,
    extra_items: Vec<Wallpaper>,
    extra_dir_present: bool,
}

struct ImportOutcome {
    accepted: Vec<Wallpaper>,
    backfilled_hashes: Vec<(String, String)>,
    errors: Vec<String>,
}

enum Request {
    Pipe(Command, PipeReply),
    StartImport(Vec<PathBuf>, PipeReply),
    Import(Result<ImportOutcome>, PipeReply),
    SeedResult(SeedOutcome),
    ProxyReady(proxy::Job, std::result::Result<bool, String>),
    Startup(bool),
    Tray(TrayAction),
    Stop,
}

#[derive(Clone)]
struct Endpoint {
    target: isize,
    tx: mpsc::Sender<Request>,
}

impl Endpoint {
    fn post(&self, request: Request) {
        if self.tx.send(request).is_ok() {
            // SAFETY: This is the daemon event window; a stale HWND fails at shutdown.
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(self.target as *mut _)),
                    shell::WAKE,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        }
    }
}

fn pipe_loop(listener: interprocess::local_socket::Listener, endpoint: Endpoint) {
    use interprocess::local_socket::prelude::*;
    const MAX_CONCURRENT_CLIENTS: usize = 16;
    let active = Arc::new(AtomicUsize::new(0));
    struct ActiveGuard(Arc<AtomicUsize>);
    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }
    for stream in listener.incoming() {
        // A failed accept must never end IPC; keep serving the next client.
        let Ok(stream) = stream else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        if active.load(Ordering::Acquire) >= MAX_CONCURRENT_CLIENTS {
            drop(stream);
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        active.fetch_add(1, Ordering::AcqRel);
        let active_clone = active.clone();
        let endpoint = endpoint.clone();
        thread::spawn(move || {
            let _guard = ActiveGuard(active_clone);
            let Ok(command) = read_message(&stream) else {
                return;
            };
            let exit = matches!(command, Command::Exit);
            let is_import = matches!(command, Command::Import(_));
            let (tx, rx) = mpsc::sync_channel(1);
            match command {
                Command::Import(paths) => {
                    endpoint.post(Request::StartImport(paths, tx));
                }
                command => endpoint.post(Request::Pipe(command, tx)),
            }
            let wait = if is_import {
                Duration::from_secs(120)
            } else {
                Duration::from_secs(30)
            };
            if let Ok(reply) = rx.recv_timeout(wait) {
                let _ = write_message(&stream, &reply);
            }
            if exit {
                endpoint.post(Request::Stop);
            }
        });
    }
}

#[derive(Clone, Copy)]
enum TrayAction {
    Open,
    Toggle,
    Next,
    ToggleCursor,
    Exit,
}

struct Tray {
    _icon: TrayIcon,
    toggle: MenuItem,
    next: MenuItem,
    cursor_toggle: MenuItem,
}

impl Tray {
    fn new(endpoint: Endpoint, has_wallpapers: bool, cursor_on: bool) -> Result<Self> {
        let menu = Menu::new();
        let open = MenuItem::new("Open Nivox Wallpaper", true, None);
        let toggle = MenuItem::new("Pause", has_wallpapers, None);
        let next = MenuItem::new("Next Wallpaper", has_wallpapers, None);
        let cursor_toggle = MenuItem::new(
            if cursor_on {
                "Cursor Effects: On"
            } else {
                "Cursor Effects: Off"
            },
            true,
            None,
        );
        let exit = MenuItem::new("Exit", true, None);
        menu.append_items(&[
            &open,
            &toggle,
            &next,
            &PredefinedMenuItem::separator(),
            &cursor_toggle,
            &PredefinedMenuItem::separator(),
            &exit,
        ])?;
        let actions = [
            (open.id().clone(), TrayAction::Open),
            (toggle.id().clone(), TrayAction::Toggle),
            (next.id().clone(), TrayAction::Next),
            (cursor_toggle.id().clone(), TrayAction::ToggleCursor),
            (exit.id().clone(), TrayAction::Exit),
        ];
        let menu_target = endpoint.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if let Some((_, action)) = actions.iter().find(|(id, _)| id == &event.id) {
                menu_target.post(Request::Tray(*action));
            }
        }));
        tray_icon::TrayIconEvent::set_event_handler(Some(move |event| {
            if matches!(
                event,
                tray_icon::TrayIconEvent::DoubleClick {
                    button: tray_icon::MouseButton::Left,
                    ..
                }
            ) {
                endpoint.post(Request::Tray(TrayAction::Open));
            }
        }));
        let mut reader = png::Decoder::new(Cursor::new(include_bytes!(
            "../../../assets/brand/nivox_tray.png"
        )))
        .read_info()?;
        let mut bytes = vec![0; reader.output_buffer_size().context("Invalid tray icon")?];
        let info = reader.next_frame(&mut bytes)?;
        let icon = Icon::from_rgba(bytes, info.width, info.height)?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Nivox Wallpaper")
            .with_icon(icon)
            .build()?;
        Ok(Self {
            _icon: icon,
            toggle,
            next,
            cursor_toggle,
        })
    }
}

fn open_studio() -> Result<()> {
    Process::new(std::env::current_exe()?.with_file_name("nivox-studio.exe"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Launch Nivox Wallpaper Studio")?;
    Ok(())
}

struct Daemon {
    config: Config,
    display_list: Vec<Display>,
    engine: Option<Engine>,
    audio: Option<audio::Audio>,
    sampler: telemetry::Sampler,
    governor: governor::Governor,
    error: Option<String>,
    status: &'static str,
    retry: Option<Instant>,
    retry_failures: u32,
    last_watchdog: Instant,
    shell_request: Option<Instant>,
    legacy_shell_request: bool,
    hwnd: HWND,
    hotkey_registered: bool,
    startup: bool,
    proxy_tx: mpsc::Sender<proxy::Job>,
    proxy_pending: HashMap<PathBuf, (String, Arc<AtomicBool>)>,
    proxy_failed: HashMap<PathBuf, (String, Instant)>,
    cursor_overlay: Option<overlay::CursorOverlay>,
    media_started: bool,
    next_rotation_at: Option<Instant>,
    rotation_held: bool,
    last_rotation_occ_check: Instant,
    rotation_rng: u64,
}

impl Daemon {
    fn new(config: Config, hwnd: HWND, proxy_tx: mpsc::Sender<proxy::Job>) -> Self {
        let config_start_with_windows = config.start_with_windows;
        let mut cursor_overlay = overlay::CursorOverlay::new()
            .map_err(|e| log_error(&format!("Cursor overlay init: {e:#}")))
            .ok();
        if let Some(ov) = &mut cursor_overlay {
            ov.apply_settings(&config.cursor);
        }
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64
            ^ 0x9E37_79B9_7F4A_7C15;
        let mut daemon = Self {
            config,
            display_list: Vec::new(),
            engine: None,
            audio: None,
            sampler: telemetry::Sampler::new(),
            governor: governor::Governor::new(),
            error: None,
            status: "Starting",
            retry: None,
            retry_failures: 0,
            last_watchdog: Instant::now(),
            shell_request: None,
            legacy_shell_request: false,
            hwnd,
            hotkey_registered: false,
            startup: config_start_with_windows,
            proxy_tx,
            proxy_pending: HashMap::new(),
            proxy_failed: HashMap::new(),
            cursor_overlay,
            media_started: false,
            next_rotation_at: None,
            rotation_held: false,
            last_rotation_occ_check: Instant::now(),
            rotation_rng: seed.max(1),
        };
        daemon.reset_rotation_timer();
        daemon
    }

    fn next_rng(&mut self) -> u64 {
        let mut x = self.rotation_rng;
        if x == 0 {
            x = 0x9E37_79B9_7F4A_7C15;
        }
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rotation_rng = x;
        x
    }

    fn reset_rotation_timer(&mut self) {
        if self.config.rotation.enabled
            && !self.config.paused
            && self.config.next_rotation_id(0).is_some()
        {
            self.next_rotation_at =
                Some(Instant::now() + Duration::from_secs(self.config.rotation.interval_secs));
        } else {
            self.next_rotation_at = None;
        }
        self.rotation_held = false;
    }

    fn step_rotation(&mut self) {
        if !self.config.rotation.enabled {
            self.next_rotation_at = None;
            self.rotation_held = false;
            return;
        }
        if self.config.next_rotation_id(0).is_none() {
            self.next_rotation_at = None;
            self.rotation_held = false;
            return;
        }
        let now = Instant::now();
        let occluded =
            if now.duration_since(self.last_rotation_occ_check) >= Duration::from_millis(500) {
                self.last_rotation_occ_check = now;
                self.engine.as_ref().is_some_and(Engine::all_occluded)
            } else {
                self.rotation_held && self.engine.as_ref().is_some_and(Engine::all_occluded)
            };
        let held =
            self.config.paused || self.governor.fullscreen || self.governor.battery || occluded;
        if held {
            self.rotation_held = true;
            return;
        }
        if self.rotation_held {
            self.rotation_held = false;
            self.reset_rotation_timer();
            return;
        }
        let Some(due) = self.next_rotation_at else {
            self.reset_rotation_timer();
            return;
        };
        if now >= due {
            let seed = self.next_rng();
            if let Some(next_id) = self.config.next_rotation_id(seed) {
                if let Err(err) = self.run_command(Command::Apply {
                    id: next_id,
                    display: ALL_DISPLAYS.into(),
                }) {
                    log_error(&format!("Auto-change wallpaper failed: {err:#}"));
                    self.reset_rotation_timer();
                }
            } else {
                self.next_rotation_at = None;
            }
        }
    }

    fn ensure_media(&mut self) {
        if !self.media_started {
            self.media_started = video::MediaRuntime::ensure_started()
                .map_err(|error| log_error(&format!("Video startup: {error:#}")))
                .is_ok();
        }
    }

    fn refresh(&mut self) {
        let current = displays();
        let layout_changed = current != self.display_list;
        self.display_list = current;
        if layout_changed
            && let Some(ov) = &mut self.cursor_overlay
            && self.config.cursor.effect != nivox_shared::CursorEffectKind::None
        {
            ov.sync_bounds();
        }
        let status = if self.config.paused {
            "Paused"
        } else {
            RESUME_MESSAGE
        };
        let changed = self.status != status;
        self.status = status;
        if status != RESUME_MESSAGE || !self.config.has_selection(&self.display_list) {
            let had_engine = self.engine.take().is_some();
            self.audio.take();
            self.retry = None;
            self.retry_failures = 0;
            self.error = None;
            if had_engine || changed {
                trim_working_set();
            }
            return;
        }
        if layout_changed {
            self.retry_failures = 0;
        }
        // Watchdog: re-attach when a wallpaper window ends up outside the
        // desktop slot, hidden, or out of Z-order (Explorer restarts, sleep/resume, DPI changes).
        let unhealthy = self.engine.as_ref().is_some_and(|e| !e.healthy());
        if layout_changed || unhealthy {
            self.engine.take();
        }
        if self.engine.is_none()
            && (changed || layout_changed || self.retry.is_none_or(|at| Instant::now() >= at))
        {
            if self.needs_media_runtime() {
                self.ensure_media();
            }
            match Engine::new(&self.config, &self.display_list, self.hwnd) {
                Ok(mut engine) => {
                    let jobs = engine.take_proxy_jobs();
                    let resolved = engine.take_resolved_proxies();
                    self.record_resolved_proxies(resolved);
                    self.queue_proxy_jobs(jobs);
                    self.engine = Some(engine);
                    self.retry = None;
                    self.retry_failures = 0;
                    self.error = None;
                }
                Err(error) => {
                    let detail = format!("{error:#}");
                    if self.error.as_ref() != Some(&detail) {
                        log_error(&detail);
                    }
                    self.error = Some(detail.clone());
                    let now = Instant::now();
                    let delay = if detail.contains("Explorer") && !detail.contains("elevated") {
                        if self
                            .shell_request
                            .is_none_or(|at| now - at >= Duration::from_secs(2))
                        {
                            shell::request_desktop(self.legacy_shell_request);
                            self.legacy_shell_request = !self.legacy_shell_request;
                            self.shell_request = Some(now);
                        }
                        Duration::from_millis(350)
                    } else {
                        self.retry_failures = self.retry_failures.saturating_add(1);
                        let secs = match self.retry_failures {
                            1 => 3,
                            2 => 8,
                            3 => 20,
                            _ => 60,
                        };
                        Duration::from_secs(secs)
                    };
                    self.retry = Some(Instant::now() + delay);
                }
            }
        }
        let has_shader = self.engine.as_ref().is_some_and(Engine::has_shader);
        if self.config.audio_reactive && has_shader {
            self.audio.get_or_insert_with(audio::Audio::start);
        } else {
            self.audio.take();
        }
    }

    fn queue_proxy_jobs(&mut self, jobs: Vec<proxy::Job>) {
        for job in jobs {
            let cache = job.cache.clone();
            if let Some((_, retry_at)) = self.proxy_failed.get(&cache) {
                if Instant::now() < *retry_at {
                    continue;
                }
                self.proxy_failed.remove(&cache);
            }
            if self.proxy_pending.contains_key(&cache) {
                continue;
            }
            self.proxy_pending.insert(
                cache.clone(),
                (job.wallpaper_id.clone(), job.cancelled.clone()),
            );
            let wallpaper_id = job.wallpaper_id.clone();
            if self.proxy_tx.send(job).is_err() {
                self.proxy_pending.remove(&cache);
                let retry_at = Instant::now() + Duration::from_secs(600);
                self.proxy_failed
                    .insert(cache.clone(), (wallpaper_id, retry_at));
                log_error(&format!(
                    "Could not queue playback proxy {}.",
                    cache.display()
                ));
            }
        }
    }

    fn proxy_finished(&mut self, job: proxy::Job, result: std::result::Result<bool, String>) {
        self.proxy_pending.remove(&job.cache);
        let built = match result {
            Ok(built) => built,
            Err(error) => {
                if !job.cancelled.load(Ordering::Acquire)
                    && self.config.wallpaper(&job.wallpaper_id).is_some()
                {
                    // Retry the same proxy after a cooldown instead of giving up forever.
                    self.proxy_failed.insert(
                        job.cache.clone(),
                        (
                            job.wallpaper_id.clone(),
                            Instant::now() + Duration::from_secs(600),
                        ),
                    );
                    log_error(&format!(
                        "Playback proxy for {} failed; original video remains active: {error}",
                        job.source.display()
                    ));
                }
                return;
            }
        };

        if !built
            || job.cancelled.load(Ordering::Acquire)
            || self.config.wallpaper(&job.wallpaper_id).is_none()
        {
            let still_referenced = self
                .config
                .library
                .iter()
                .any(|other| other.proxy_path.contains(&job.cache));
            if !still_referenced && job.cache.exists() {
                let _ = storage::delete_proxy_files(&[job.cache]);
            }
            return;
        }

        if let Some(item) = self
            .config
            .library
            .iter_mut()
            .find(|item| item.id == job.wallpaper_id)
            && !item.proxy_path.contains(&job.cache)
        {
            item.proxy_path.push(job.cache.clone());
            if let Err(err) = self.config.save() {
                log_error(&format!("Could not persist proxy path: {err:#}"));
            }
        }

        if !self.proxy_active(&job.wallpaper_id) || self.status != RESUME_MESSAGE {
            return;
        }

        if self.needs_media_runtime() {
            self.ensure_media();
        }
        match Engine::new(&self.config, &self.display_list, self.hwnd) {
            Ok(mut engine) => {
                let jobs = engine.take_proxy_jobs();
                let resolved = engine.take_resolved_proxies();
                self.record_resolved_proxies(resolved);
                self.queue_proxy_jobs(jobs);
                self.engine = Some(engine);
                self.retry = None;
                self.error = None;
            }
            Err(error) => {
                self.proxy_failed.insert(
                    job.cache,
                    (job.wallpaper_id, Instant::now() + Duration::from_secs(600)),
                );
                log_error(&format!(
                    "Verified playback proxy could not be opened; keeping the current wallpaper: {error:#}"
                ));
            }
        }
    }

    fn record_resolved_proxies(&mut self, resolved: Vec<(String, PathBuf)>) {
        if resolved.is_empty() {
            return;
        }
        let mut changed = false;
        for (id, path) in resolved {
            if let Some(item) = self.config.library.iter_mut().find(|w| w.id == id)
                && !item.proxy_path.contains(&path)
            {
                item.proxy_path.push(path);
                changed = true;
            }
        }
        if changed && let Err(err) = self.config.save() {
            log_error(&format!("Could not persist resolved proxy paths: {err:#}"));
        }
    }

    fn needs_media_runtime(&self) -> bool {
        self.config_needs_media(&self.config)
    }

    fn config_needs_media(&self, config: &Config) -> bool {
        if config.scaling == Scaling::Span {
            return config
                .wallpaper(&config.current)
                .is_some_and(|w| w.kind.video());
        }
        self.display_list.iter().any(|d| {
            config
                .wallpaper(config.assigned(&d.id))
                .is_some_and(|w| w.kind.video())
        })
    }

    fn proxy_active(&self, wallpaper_id: &str) -> bool {
        if self.config.scaling == Scaling::Span {
            return self.config.current == wallpaper_id;
        }
        self.display_list.iter().any(|display| {
            self.config
                .wallpaper(self.config.assigned(&display.id))
                .is_some_and(|item| item.id == wallpaper_id)
        })
    }

    fn draw(&mut self) {
        if let Some(ov) = &mut self.cursor_overlay {
            ov.tick(&self.config.cursor);
        }
        self.step_rotation();
        let now = Instant::now();
        if self.retry.is_some_and(|at| now >= at) {
            self.refresh();
        } else if now.duration_since(self.last_watchdog) >= Duration::from_secs(2) {
            self.last_watchdog = now;
            if self.engine.as_ref().is_some_and(|e| !e.healthy()) {
                self.refresh();
            }
        }
        let Some(engine) = &mut self.engine else {
            return;
        };
        // Hold the last frame while a fullscreen app owns the screen or the
        // battery policy says so — media engines park, GPU work drops to zero.
        let hold = self
            .governor
            .should_hold(self.config.pause_fullscreen, self.config.pause_battery);
        if hold {
            engine.hold_until(now + Duration::from_millis(500));
            if let Some(audio) = &self.audio {
                audio.set_paused(true);
            }
            for layer in &mut engine.layers {
                match &mut layer.kind {
                    LayerKind::Video(video, _) => video.set_paused(true),
                    LayerKind::Web(web) => web.set_suspended(true),
                    LayerKind::Shader(_) => {}
                }
            }
            return;
        }
        if let Some(audio) = &self.audio {
            audio.set_paused(false);
        }
        for layer in &mut engine.layers {
            if let LayerKind::Video(video, _) = &mut layer.kind {
                video.set_paused(false);
            }
        }
        if now < engine.next_frame() {
            return;
        }
        let audio = self
            .audio
            .as_ref()
            .map_or([0.0; 4], |audio| audio.levels(self.config.audio_gain));
        let started = Instant::now();
        let draw_result = engine.draw(now, &self.config, audio, self.governor.scale());
        let frame_period = engine.frame_period(&self.config, self.governor.scale());
        let gpu = self.sampler.update().gpu;
        match draw_result {
            Ok(true) => {
                self.error = None;
                self.governor.feed(gpu, started.elapsed(), frame_period);
            }
            Ok(false) => {}
            Err(error) => {
                let detail = format!("{error:#}");
                log_error(&detail);
                self.error = Some(detail);
                self.engine.take();
                self.retry = Some(now + Duration::from_secs(3));
            }
        }
    }

    fn wait(&self) -> u32 {
        let mut at = self.engine.as_ref().map(Engine::next_frame).or(self.retry);
        if self.config.rotation.enabled
            && !self.rotation_held
            && let Some(rot_at) = self.next_rotation_at
        {
            at = Some(at.map_or(rot_at, |t| t.min(rot_at)));
        }
        let mut ms = at.map_or(u32::MAX, |at| {
            (at.saturating_duration_since(Instant::now())
                .as_micros()
                .div_ceil(1000))
            .min(u128::from(u32::MAX - 1)) as u32
        });
        if let Some(ov) = &self.cursor_overlay
            && self.config.cursor.effect != nivox_shared::CursorEffectKind::None
        {
            ms = ms.min(ov.poll_wait_ms());
        }
        ms
    }

    fn update_hotkey(&mut self) {
        // SAFETY: Hotkey changes run on this window's owning thread.
        unsafe {
            if self.config.hotkey && !self.hotkey_registered {
                self.hotkey_registered = RegisterHotKey(
                    Some(self.hwnd),
                    HOTKEY,
                    MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                    u32::from(VK_RIGHT.0),
                )
                .is_ok();
                if !self.hotkey_registered {
                    log_error("Could not register Ctrl+Alt+Right; another application may own it.");
                }
            } else if !self.config.hotkey && self.hotkey_registered {
                let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY);
                self.hotkey_registered = false;
            }
        }
    }

    fn reply(&mut self, result: Result<Option<String>>) -> Reply {
        let mut telemetry = self.sampler.update().clone();
        telemetry.status = if !self.config.has_selection(&self.display_list) {
            "No wallpaper selected"
        } else if self.governor.fullscreen {
            "Paused for fullscreen app"
        } else if self.governor.battery {
            "Paused on battery"
        } else if self.error.is_some() && self.engine.is_none() {
            "Playback unavailable"
        } else {
            self.status
        }
        .into();
        telemetry.error = self
            .error
            .clone()
            .or_else(|| self.audio.as_ref().and_then(audio::Audio::error));
        telemetry.audio = self
            .audio
            .as_ref()
            .map_or([0.0; 4], |audio| audio.levels(self.config.audio_gain));
        let (message, error) = match result {
            Ok(message) => (message, None),
            Err(error) => (None, Some(format!("{error:#}"))),
        };
        Reply {
            snapshot: Snapshot {
                config: self.config.clone(),
                displays: self.display_list.clone(),
                telemetry,
                startup: self.startup,
            },
            message,
            error,
        }
    }

    fn run_command(&mut self, command: Command) -> Result<Option<String>> {
        let reset_rotation = matches!(
            command,
            Command::Apply { .. }
                | Command::Next
                | Command::RotateNow
                | Command::SetRotation(_)
                | Command::Pause(_)
                | Command::Favorite(_)
                | Command::Remove(_)
        );
        let mut config = self.config.clone();
        let mut rebuild = false;
        let mut hotkey_added = false;
        let mut deleted_thumbnail = None;
        let notice = match command {
            Command::Status | Command::Exit => return Ok(None),
            Command::Import(_) => bail!("Import must be prepared by the media worker"),
            Command::Apply { id, display } => {
                if !validate_safe_id(&id) {
                    bail!("Invalid wallpaper identifier");
                }
                config
                    .wallpaper(&id)
                    .context("Wallpaper no longer exists")?;
                if display == ALL_DISPLAYS {
                    config.current = id;
                    config.assignments.clear();
                } else {
                    if !self.display_list.iter().any(|item| item.id == display) {
                        bail!("Display is disconnected");
                    }
                    if config.scaling == Scaling::Span {
                        config.scaling = Scaling::Fill;
                    }
                    config.assignments.insert(display, id);
                }
                config.paused = false;
                rebuild = true;
                Some("Wallpaper applied".into())
            }
            Command::Rename { id, title } => {
                if !validate_safe_id(&id) {
                    bail!("Invalid wallpaper identifier");
                }
                let title = title.trim();
                if title.is_empty() || title.chars().count() > 100 {
                    bail!("Enter a name between 1 and 100 characters.");
                }
                item_mut(&mut config, &id)?.title = title.into();
                None
            }
            Command::Favorite(id) => {
                if !validate_safe_id(&id) {
                    bail!("Invalid wallpaper identifier");
                }
                let wallpaper = item_mut(&mut config, &id)?;
                wallpaper.favorite = !wallpaper.favorite;
                None
            }
            Command::Remove(id) => {
                if !validate_safe_id(&id) {
                    bail!("Invalid wallpaper identifier");
                }
                let index = config
                    .library
                    .iter()
                    .position(|item| item.id == id)
                    .context("Wallpaper no longer exists")?;
                let removed = config.library[index].clone();
                let remaining: Vec<Wallpaper> = config
                    .library
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != index)
                    .map(|(_, w)| w.clone())
                    .collect();
                rebuild =
                    config.current == id || config.assignments.values().any(|item| item == &id);
                if rebuild {
                    // Release active video/shader/WebView2 handles before deleting managed files.
                    self.engine.take();
                    self.retry = None;
                    self.retry_failures = 0;
                    self.error = None;
                }
                for (wid, token) in self.proxy_pending.values() {
                    if wid == &id {
                        token.store(true, Ordering::Release);
                    }
                }
                self.proxy_failed.retain(|_, (wid, _)| wid != &id);
                let proxy_candidates =
                    storage::collect_unreferenced_proxy_paths(&removed, &remaining);

                // Remove from config first so file-system guards or locks can never strand the
                // entry in the UI or leave the engine unloaded on an error.
                config.library.remove(index);
                deleted_thumbnail = removed.thumbnail;
                config.web_properties.remove(&id);
                config.assignments.retain(|_, selected| selected != &id);
                if config.current == id {
                    config.current = config
                        .library
                        .first()
                        .map(|item| item.id.clone())
                        .unwrap_or_default();
                }

                let mut cleanup_note: Option<&'static str> = None;
                if let Some(ref path) = removed.path {
                    match storage::delete_managed_wallpaper_path(path, &remaining) {
                        Ok(storage::DeleteOutcome::SkippedUnmanaged) => {
                            append_log(
                                "daemon.log",
                                "WARN",
                                &format!(
                                    "Removed library entry {id}; skipped deleting unmanaged files at {}",
                                    path.display()
                                ),
                            );
                            cleanup_note =
                                Some("Wallpaper removed from library (unmanaged folder preserved)");
                        }
                        Ok(_) => {}
                        Err(err) => {
                            log_error(&format!(
                                "Removed library entry {id}, but cleanup failed for {}: {err:#}",
                                path.display()
                            ));
                            cleanup_note = Some(
                                "Wallpaper removed from library (disk cleanup failed; see log)",
                            );
                        }
                    }
                }
                if let Err(err) = storage::delete_proxy_files(&proxy_candidates) {
                    log_error(&format!("Failed to delete playback-cache proxy: {err:#}"));
                }
                Some(
                    cleanup_note
                        .unwrap_or("Wallpaper removed from library")
                        .into(),
                )
            }
            Command::Pause(paused) => {
                config.paused = paused;
                None
            }
            Command::Next => {
                let next = config.next().context("The library is empty")?;
                return self.run_command(Command::Apply {
                    id: next,
                    display: ALL_DISPLAYS.into(),
                });
            }
            Command::RotateNow => {
                let seed = self.next_rng();
                let next = config
                    .next_rotation_id(seed)
                    .or_else(|| config.next())
                    .context("The library is empty")?;
                return self.run_command(Command::Apply {
                    id: next,
                    display: ALL_DISPLAYS.into(),
                });
            }
            Command::SetRotation(mut rotation) => {
                rotation.clamp();
                config.rotation = rotation;
                None
            }
            Command::SetVolume(value) => {
                config.volume = value.min(100);
                None
            }
            Command::SetBrightness(value) => {
                if !value.is_finite() {
                    bail!("Wallpaper brightness must be a finite number.");
                }
                let clean = sanitize_brightness(value);
                config.brightness = clean;
                if let Some(engine) = &mut self.engine {
                    for layer in &mut engine.layers {
                        if let LayerKind::Web(web) = &mut layer.kind {
                            web.set_brightness(clean);
                        }
                    }
                }
                None
            }
            Command::SetMuted(value) => {
                config.muted = value;
                None
            }
            Command::SetFps(value) => {
                config.fps = value;
                if let Some(engine) = &mut self.engine {
                    for layer in &mut engine.layers {
                        if let LayerKind::Web(web) = &mut layer.kind {
                            web.set_fps(value);
                        }
                    }
                }
                None
            }
            Command::SetScaling(value) => {
                let span_toggled = (config.scaling == Scaling::Span) != (value == Scaling::Span);
                if value == Scaling::Span
                    && config.current.is_empty()
                    && let Some(id) = self
                        .display_list
                        .iter()
                        .find_map(|d| config.assignments.get(&d.id))
                {
                    config.current.clone_from(id);
                }
                let single_display_same = self.display_list.len() <= 1
                    && self.engine.as_ref().is_some_and(|e| e.layers.len() == 1)
                    && self.display_list.first().is_none_or(|d| {
                        config
                            .assignments
                            .get(&d.id)
                            .is_none_or(|id| id == &config.current)
                    });
                rebuild = span_toggled && !single_display_same;
                config.scaling = value;
                None
            }
            Command::SetAudio(value) => {
                if value {
                    self.audio.take();
                }
                config.audio_reactive = value;
                None
            }
            Command::SetAudioGain(value) => {
                if !value.is_finite() {
                    bail!("Audio reactivity gain must be a finite number.");
                }
                config.audio_gain = value.clamp(0.0, 3.0);
                None
            }
            Command::SetShaderSpeed(value) => {
                if !value.is_finite() {
                    bail!("Shader speed must be a finite number.");
                }
                config.shader_speed = value.clamp(0.1, 3.0);
                None
            }
            Command::SetShaderColor(value) => {
                config.shader_color = value;
                None
            }
            Command::SetShaderScale(value) => {
                rebuild = config.shader_scale != value;
                config.shader_scale = value;
                None
            }
            Command::SetFullscreenPause(value) => {
                config.pause_fullscreen = value;
                None
            }
            Command::SetBatteryPause(value) => {
                config.pause_battery = value;
                None
            }
            Command::SetAutoUpdate(value) => {
                config.auto_update = value;
                None
            }
            Command::SetDiagnostics(value) => {
                config.diagnostics_enabled = value;
                config.diagnostics_prompt_shown = true;
                None
            }
            Command::DismissDiagnosticsPrompt => {
                config.diagnostics_prompt_shown = true;
                None
            }
            Command::SetCursorSettings(mut settings) => {
                settings.clamp();
                config.cursor = settings;
                if let Some(ov) = &mut self.cursor_overlay {
                    ov.apply_settings(&config.cursor);
                }
                None
            }
            Command::ToggleCursorEffects => {
                let active = config.cursor.toggle_enabled();
                if let Some(ov) = &mut self.cursor_overlay {
                    ov.apply_settings(&config.cursor);
                }
                Some(if active {
                    format!("Cursor Effects: {}", config.cursor.effect.label())
                } else {
                    "Cursor Effects: Off".into()
                })
            }
            Command::SetWebProperty { id, name, value } => {
                if !validate_safe_id(&id) {
                    bail!("Invalid wallpaper identifier");
                }
                let wallpaper = config
                    .wallpaper(&id)
                    .context("Wallpaper no longer exists")?;
                if !wallpaper.kind.web() {
                    bail!("Custom properties are only supported for Web wallpapers");
                }
                let name = name.trim().to_owned();
                if name.is_empty() || name.chars().count() > 128 || name.contains('\0') {
                    bail!("Invalid property name");
                }
                if !nivox_shared::is_valid_web_property_value(&value) {
                    bail!("Invalid property value");
                }
                let entry_map = config.web_properties.entry(id.clone()).or_default();
                if entry_map.len() >= 256 && !entry_map.contains_key(&name) {
                    bail!("Too many custom properties for wallpaper");
                }
                entry_map.insert(name.clone(), value.clone());
                if let Some(engine) = &self.engine {
                    for layer in &engine.layers {
                        if layer.wallpaper_id == id
                            && let LayerKind::Web(web) = &layer.kind
                        {
                            web.set_property(&name, &value);
                        }
                    }
                }
                None
            }
            Command::ResetWebProperties { id } => {
                if !validate_safe_id(&id) {
                    bail!("Invalid wallpaper identifier");
                }
                let wallpaper = config
                    .wallpaper(&id)
                    .context("Wallpaper no longer exists")?;
                if !wallpaper.kind.web() {
                    bail!("Custom properties are only supported for Web wallpapers");
                }
                config.web_properties.remove(&id);
                if let Some(engine) = &self.engine {
                    for layer in &engine.layers {
                        if layer.wallpaper_id == id
                            && let LayerKind::Web(web) = &layer.kind
                        {
                            web.reset_properties();
                        }
                    }
                }
                Some("Reset wallpaper properties to defaults".into())
            }
            Command::SetStartup(value) => {
                set_startup(value.then(std::env::current_exe).transpose()?.as_deref())?;
                config.start_with_windows = value;
                self.startup = value;
                None
            }
            Command::SetHotkey(value) => {
                if value && !self.hotkey_registered {
                    // SAFETY: This daemon owns and dispatches the window.
                    unsafe {
                        RegisterHotKey(
                            Some(self.hwnd),
                            HOTKEY,
                            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                            u32::from(VK_RIGHT.0),
                        )
                    }
                    .context("Ctrl+Alt+Right is unavailable")?;
                    hotkey_added = true;
                }
                config.hotkey = value;
                None
            }
            Command::ClearAssignment(value) => {
                rebuild = config.assignments.remove(&value).is_some();
                None
            }
        };
        if rebuild && self.engine.as_ref().is_some_and(Engine::has_web) {
            // Shut down WebView2 cleanly before constructing a new desktop layer/COM media engine.
            self.engine.take();
        }
        if rebuild
            && !config.paused
            && config.has_selection(&self.display_list)
            && self.config_needs_media(&config)
        {
            self.ensure_media();
        }
        let mut replacement_jobs = Vec::new();
        let mut replacement_resolved = Vec::new();
        let replacement = if rebuild && !config.paused && config.has_selection(&self.display_list) {
            let mut engine = Engine::new(&config, &self.display_list, self.hwnd)?;
            replacement_jobs = engine.take_proxy_jobs();
            replacement_resolved = engine.take_resolved_proxies();
            Some(engine)
        } else {
            None
        };
        if let Err(error) = config.save() {
            if hotkey_added {
                // SAFETY: Rolls back this command's hotkey on the owning thread.
                let _ = unsafe { UnregisterHotKey(Some(self.hwnd), HOTKEY) };
            }
            return Err(error);
        }
        self.hotkey_registered |= hotkey_added;
        self.config = config;
        self.record_resolved_proxies(replacement_resolved);
        if rebuild {
            self.engine = replacement;
            self.retry = None;
            self.retry_failures = 0;
            self.error = None;
        }
        self.queue_proxy_jobs(replacement_jobs);
        if let Some(path) = deleted_thumbnail
            && let Some(safe) = validate_thumbnail_path(&path)
        {
            let _ = fs::remove_file(safe);
        }
        self.update_hotkey();
        self.refresh();
        if reset_rotation {
            self.reset_rotation_timer();
        }
        Ok(notice)
    }

    fn save_import(&mut self, outcome: ImportOutcome) -> Result<Option<String>> {
        let mut config = self.config.clone();
        for (existing_id, digest) in outcome.backfilled_hashes {
            if let Some(existing) = config.library.iter_mut().find(|w| w.id == existing_id)
                && existing.content_hash.is_none()
            {
                existing.content_hash = Some(digest);
            }
        }
        let mut accepted = Vec::new();
        for item in outcome.accepted {
            if library_contains_path(&config.library, item.path.as_deref()) {
                if let Some(path) = item.path.as_deref() {
                    let _ = storage::delete_managed_wallpaper_path(path, &config.library);
                }
                if let Some(path) = item.thumbnail {
                    let _ = fs::remove_file(path);
                }
            } else {
                accepted.push(item.clone());
                config.library.push(item);
            }
        }
        if let Err(error) = config.save() {
            clear_thumbnails(&accepted);
            for item in &accepted {
                if let Some(path) = item.path.as_deref() {
                    let _ = storage::delete_managed_wallpaper_path(path, &self.config.library);
                }
            }
            return Err(error);
        }
        self.config = config;
        self.reset_rotation_timer();
        if accepted.is_empty() && !outcome.errors.is_empty() {
            bail!("{}", outcome.errors.join("\n"));
        }
        Ok(Some(if accepted.is_empty() {
            "Already in your library".into()
        } else if outcome.errors.is_empty() {
            format!("Added {} wallpaper(s)", accepted.len())
        } else {
            format!(
                "Added {} wallpaper(s); {} failed: {}",
                accepted.len(),
                outcome.errors.len(),
                outcome.errors.join("; ")
            )
        }))
    }

    fn apply_seed(&mut self, outcome: SeedOutcome) {
        let mut config = self.config.clone();
        let (activated_default, accepted, discarded) = merge_seed_into_config(&mut config, outcome);
        for item in discarded {
            if let Some(path) = item.path.as_deref() {
                let _ = storage::delete_managed_wallpaper_path(path, &config.library);
            }
            if let Some(thumb) = item.thumbnail {
                let _ = fs::remove_file(thumb);
            }
        }
        if let Err(error) = config.save() {
            clear_thumbnails(&accepted);
            for item in &accepted {
                if let Some(path) = item.path.as_deref() {
                    let _ = storage::delete_managed_wallpaper_path(path, &self.config.library);
                }
            }
            log_error(&format!("Could not save seeded wallpapers: {error:#}"));
            return;
        }
        self.config = config;
        if activated_default && !self.config.paused && self.config.has_selection(&self.display_list)
        {
            if self.config_needs_media(&self.config) {
                self.ensure_media();
            }
            match Engine::new(&self.config, &self.display_list, self.hwnd) {
                Ok(mut engine) => {
                    let jobs = engine.take_proxy_jobs();
                    let resolved = engine.take_resolved_proxies();
                    self.record_resolved_proxies(resolved);
                    self.engine = Some(engine);
                    self.error = None;
                    self.queue_proxy_jobs(jobs);
                }
                Err(error) => {
                    let msg = format!("{error:#}");
                    log_error(&msg);
                    self.error = Some(msg);
                }
            }
        }
        self.reset_rotation_timer();
        self.refresh();
        if self.engine.is_none() {
            trim_working_set();
        }
    }
}

fn trim_working_set() {
    // SAFETY: Trims cold initialization/cache pages from the current process once on idle/transition.
    unsafe {
        let _ = EmptyWorkingSet(GetCurrentProcess());
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.hotkey_registered {
            // SAFETY: This process registered this window's hotkey.
            let _ = unsafe { UnregisterHotKey(Some(self.hwnd), HOTKEY) };
        }
    }
}

fn item_mut<'a>(config: &'a mut Config, id: &str) -> Result<&'a mut Wallpaper> {
    config
        .library
        .iter_mut()
        .find(|item| item.id == id)
        .context("Wallpaper no longer exists")
}

fn library_contains_path(library: &[Wallpaper], candidate: Option<&Path>) -> bool {
    let Some(candidate) = candidate else {
        return false;
    };
    let candidate = nivox_shared::regular_path(candidate)
        .to_string_lossy()
        .into_owned();
    library.iter().any(|existing| {
        existing.path.as_ref().is_some_and(|path| {
            nivox_shared::regular_path(path)
                .to_string_lossy()
                .eq_ignore_ascii_case(&candidate)
        })
    })
}

fn find_duplicate_content(
    library: &mut [Wallpaper],
    candidate: &mut Wallpaper,
    backfilled: &mut Vec<(String, String)>,
) -> bool {
    let Some(cand_path) = candidate.path.as_deref() else {
        return false;
    };
    let Some(cand_name) = cand_path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Ok(cand_meta) = fs::metadata(cand_path) else {
        return false;
    };
    if !cand_meta.is_file() {
        return false;
    }
    let cand_len = cand_meta.len();
    let cand_is_dir = candidate.kind.web() || candidate.kind == Kind::Hlsl;

    for existing in library.iter_mut() {
        if existing.kind != candidate.kind {
            continue;
        }
        if existing.kind.web() && !existing.title.eq_ignore_ascii_case(&candidate.title) {
            continue;
        }
        let Some(other_path) = existing.path.as_deref() else {
            continue;
        };
        let Some(other_name) = other_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !other_name.eq_ignore_ascii_case(cand_name) {
            continue;
        }
        if !cand_is_dir {
            let Ok(other_meta) = fs::metadata(other_path) else {
                continue;
            };
            if !other_meta.is_file() || other_meta.len() != cand_len {
                continue;
            }
        }

        if candidate.content_hash.is_none() {
            candidate.content_hash = storage::hash_wallpaper_content(candidate).ok();
        }
        let Some(cand_digest) = candidate.content_hash.as_deref() else {
            return false;
        };
        if existing.content_hash.is_none()
            && let Ok(digest) = storage::hash_wallpaper_content(existing)
        {
            backfilled.push((existing.id.clone(), digest.clone()));
            existing.content_hash = Some(digest);
        }
        if existing.content_hash.as_deref() == Some(cand_digest) {
            return true;
        }
    }
    false
}

fn clear_thumbnails(items: &[Wallpaper]) {
    for path in items.iter().filter_map(|item| item.thumbnail.as_deref()) {
        let _ = fs::remove_file(path);
    }
}

fn import_single_to_managed(
    source: &Path,
    thumb_dir: &Path,
    media: &mut Option<std::result::Result<video::MediaRuntime, String>>,
) -> Result<Wallpaper> {
    let is_web_or_dir = source.is_dir()
        || is_web_info_filename(source)
        || Kind::from_path(source).is_ok_and(Kind::web);
    let is_video = !is_web_or_dir && Kind::from_path(source).is_ok_and(Kind::video);
    if is_video {
        let state = media.get_or_insert_with(|| {
            video::MediaRuntime::start()
                .context(
                    "Windows Media Foundation is unavailable. Install the Windows Media Feature Pack to use video wallpapers.",
                )
                .map_err(|error| format!("{error:#}"))
        });
        if let Err(msg) = state {
            bail!("{msg}");
        }
    } else if !is_web_or_dir && Kind::from_path(source).ok() == Some(Kind::Hlsl) {
        let valid = validate_local_file(source, Some(MAX_SHADER_BYTES))?;
        read_hlsl(&valid)?;
    }

    let managed = storage::copy_to_managed(source)?;
    match prepare_item_with_id(&managed.entry_path, Some(&managed.id), thumb_dir) {
        Ok(mut item) => {
            item.content_hash = storage::hash_wallpaper_content(&item).ok();
            Ok(item)
        }
        Err(error) => {
            let _ = storage::delete_managed_wallpaper_path(&managed.entry_path, &[]);
            Err(error)
        }
    }
}

fn import_files_with_dedup(
    paths: Vec<PathBuf>,
    mut existing_library: Vec<Wallpaper>,
) -> Result<ImportOutcome> {
    let paths: Vec<PathBuf> = paths
        .into_iter()
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    if paths.is_empty() || paths.len() > 30 {
        bail!("Add between 1 and 30 wallpapers at a time.");
    }
    let directory = config_dir()?.join("thumbnails");
    fs::create_dir_all(&directory)?;
    let mut media: Option<std::result::Result<video::MediaRuntime, String>> = None;
    let mut accepted = Vec::new();
    let mut backfilled_hashes = Vec::new();
    let mut errors = Vec::new();
    let mut total_imported = 0usize;
    for path in paths {
        match import_single_to_managed(&path, &directory, &mut media)
            .with_context(|| format!("Import {}", path.display()))
        {
            Ok(mut item) => {
                total_imported += 1;
                if library_contains_path(&existing_library, item.path.as_deref())
                    || find_duplicate_content(
                        &mut existing_library,
                        &mut item,
                        &mut backfilled_hashes,
                    )
                {
                    if let Some(p) = item.path.as_deref() {
                        let _ = storage::delete_managed_wallpaper_path(p, &existing_library);
                    }
                    if let Some(thumb) = item.thumbnail {
                        let _ = fs::remove_file(thumb);
                    }
                } else {
                    existing_library.push(item.clone());
                    accepted.push(item);
                }
            }
            Err(error) => errors.push(format!("{error:#}")),
        }
    }
    if total_imported == 0 {
        bail!("{}", errors.join("\n"));
    }
    Ok(ImportOutcome {
        accepted,
        backfilled_hashes,
        errors,
    })
}

fn locate_default_wallpaper(slug: &str) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))?;
    let packaged = exe_dir.join("wallpapers").join(slug);
    if packaged.is_dir() {
        return Some(packaged);
    }
    // Dev fallback when running directly from target\{debug,release}.
    let mut cur = exe_dir.as_path();
    for _ in 0..5 {
        let dev_candidate = cur.join("assets").join("default-wallpapers").join(slug);
        if dev_candidate.is_dir() {
            return Some(dev_candidate);
        }
        cur = cur.parent()?;
    }
    None
}

fn seed_startup_items(
    need_sleepy_cat: bool,
    sleepy_cat_matched: bool,
    need_examples: bool,
    existing_paths: &HashSet<String>,
) -> SeedOutcome {
    let mut default_item = None;
    let mut record_sleepy_cat = sleepy_cat_matched;

    if need_sleepy_cat
        && !sleepy_cat_matched
        && let Some(src_dir) = locate_default_wallpaper("sleepy-cat")
        && let Ok(cfg_dir) = config_dir()
    {
        let thumb_dir = cfg_dir.join("thumbnails");
        if fs::create_dir_all(&thumb_dir).is_ok() {
            let mut media = None;
            match import_single_to_managed(&src_dir, &thumb_dir, &mut media) {
                Ok(item) => {
                    default_item = Some(item);
                    record_sleepy_cat = true;
                }
                Err(error) => {
                    log_error(&format!(
                        "Could not seed default sleepy-cat wallpaper {}: {error:#}",
                        src_dir.display()
                    ));
                }
            }
        }
    }

    let (extra_items, extra_dir_present) = if need_examples {
        seed_example_items(existing_paths).unwrap_or((Vec::new(), false))
    } else {
        (Vec::new(), false)
    };

    SeedOutcome {
        default_item,
        record_sleepy_cat,
        extra_items,
        extra_dir_present,
    }
}

fn merge_seed_into_config(
    config: &mut Config,
    outcome: SeedOutcome,
) -> (bool, Vec<Wallpaper>, Vec<Wallpaper>) {
    let was_fresh =
        config.library.is_empty() && config.current.is_empty() && config.assignments.is_empty();
    let mut accepted = Vec::new();
    let mut discarded = Vec::new();
    let mut activated_default = false;

    if outcome.record_sleepy_cat
        && !config
            .seeded_defaults
            .iter()
            .any(|s| s.eq_ignore_ascii_case("sleepy-cat"))
    {
        config.seeded_defaults.push("sleepy-cat".into());
    }

    if let Some(default_item) = outcome.default_item {
        if config_has_default_match(&config.library, "sleepy-cat")
            || library_contains_path(&config.library, default_item.path.as_deref())
        {
            discarded.push(default_item);
        } else {
            let id = default_item.id.clone();
            accepted.push(default_item.clone());
            config.library.push(default_item);
            if was_fresh {
                config.current = id;
                activated_default = true;
            }
        }
    }

    for item in outcome.extra_items {
        if library_contains_path(&config.library, item.path.as_deref()) {
            discarded.push(item);
        } else {
            accepted.push(item.clone());
            config.library.push(item);
        }
    }
    if outcome.extra_dir_present {
        config.seeded_examples = true;
    }
    (activated_default, accepted, discarded)
}

fn seed_example_items(existing_paths: &HashSet<String>) -> Option<(Vec<Wallpaper>, bool)> {
    let cfg_dir = match config_dir() {
        Ok(dir) => dir,
        Err(error) => {
            log_error(&format!("Wallpaper discovery config dir: {error:#}"));
            return None;
        }
    };
    let thumb_dir = cfg_dir.join("thumbnails");
    if let Err(error) = fs::create_dir_all(&thumb_dir) {
        log_error(&format!("Wallpaper discovery thumbnails dir: {error:#}"));
        return None;
    }

    // Discover user-supplied wallpapers in `wallpapers/` next to the executable (skipping bundled sleepy-cat).
    let mut candidates: Vec<PathBuf> = Vec::new();
    let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    else {
        return Some((Vec::new(), false));
    };
    let ext_dir = exe_dir.join("wallpapers");
    if !ext_dir.is_dir() {
        return Some((Vec::new(), false));
    }
    if let Ok(entries) = fs::read_dir(&ext_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("sleepy-cat"))
            {
                continue;
            }
            let is_file_candidate =
                p.is_file() && (Kind::from_path(&p).is_ok() || is_web_info_filename(&p));
            let is_dir_candidate = p.is_dir()
                && (find_web_info_file(&p).is_some()
                    || p.join("index.html").is_file()
                    || p.join("index.htm").is_file());
            if is_file_candidate || is_dir_candidate {
                candidates.push(p);
            }
        }
    }

    let mut media: Option<std::result::Result<video::MediaRuntime, String>> = None;
    let mut items = Vec::new();
    for candidate in candidates {
        let is_web_candidate = candidate.is_dir()
            || is_web_info_filename(&candidate)
            || Kind::from_path(&candidate).is_ok_and(Kind::web);
        let (kind, canonical_key) = if is_web_candidate {
            match resolve_lively_source(&candidate) {
                Ok(meta) => (Kind::Web, meta.entry.to_string_lossy().to_ascii_lowercase()),
                Err(error) => {
                    log_error(&format!(
                        "Skip invalid web wallpaper {}: {error:#}",
                        candidate.display()
                    ));
                    continue;
                }
            }
        } else {
            let Ok(kind) = Kind::from_path(&candidate) else {
                continue;
            };
            let max_bytes = if kind.shader() {
                Some(MAX_SHADER_BYTES)
            } else {
                Some(4 * 1024 * 1024 * 1024)
            };
            let path = match validate_local_file(&candidate, max_bytes) {
                Ok(path) => path,
                Err(error) => {
                    log_error(&format!(
                        "Skip invalid wallpaper {}: {error:#}",
                        candidate.display()
                    ));
                    continue;
                }
            };
            (kind, path.to_string_lossy().to_ascii_lowercase())
        };
        if existing_paths.contains(&canonical_key) {
            continue;
        }
        if kind.video() {
            let state = media.get_or_insert_with(|| {
                video::MediaRuntime::start()
                    .context("Windows Media Foundation is unavailable")
                    .map_err(|error| format!("{error:#}"))
            });
            if let Err(err) = state {
                log_error(&format!(
                    "Skip video wallpaper {} ({err})",
                    candidate.display()
                ));
                continue;
            }
        } else if kind == Kind::Hlsl
            && let Err(error) = read_hlsl(Path::new(&canonical_key))
        {
            log_error(&format!(
                "Skip invalid example shader {}: {error:#}",
                candidate.display()
            ));
            continue;
        }
        match prepare_item(&candidate, &thumb_dir) {
            Ok(item) => items.push(item),
            Err(error) => {
                log_error(&format!(
                    "Example wallpaper thumbnail for {} unavailable (seeding without thumbnail): {error:#}",
                    candidate.display()
                ));
                match prepare_item_metadata(&candidate, None, &thumb_dir) {
                    Ok((item, _, _)) => items.push(item),
                    Err(meta_err) => log_error(&format!(
                        "Could not seed example wallpaper {}: {meta_err:#}",
                        candidate.display()
                    )),
                }
            }
        }
    }
    Some((items, true))
}

fn prepare_item_metadata(
    path: &Path,
    custom_id: Option<&str>,
    directory: &Path,
) -> Result<(Wallpaper, tempfile::TempPath, Option<PathBuf>)> {
    const MAX_VIDEO_BYTES: u64 = 4 * 1024 * 1024 * 1024;
    let is_lively_or_web =
        path.is_dir() || is_web_info_filename(path) || Kind::from_path(path).is_ok_and(Kind::web);

    let (kind, path, custom_title, web_thumb) = if is_lively_or_web {
        let meta = resolve_lively_source(path)?;
        let fallback_title = meta
            .entry
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(str::to_owned);
        (
            Kind::Web,
            meta.entry,
            meta.title.or(fallback_title),
            meta.thumbnail,
        )
    } else {
        let kind = Kind::from_path(path)?;
        let max_bytes = if kind.shader() {
            MAX_SHADER_BYTES
        } else {
            MAX_VIDEO_BYTES
        };
        let path = validate_local_file(path, Some(max_bytes))?;
        (kind, path, None, None)
    };

    let title: String = custom_title
        .or_else(|| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .context("The wallpaper needs a filename")?
        .trim()
        .chars()
        .take(100)
        .collect();
    if title.is_empty() {
        bail!("The wallpaper needs a filename");
    }
    let thumbnail = tempfile::Builder::new()
        .prefix("wall-")
        .suffix(".png")
        .tempfile_in(directory)?
        .into_temp_path();
    let id = match custom_id {
        Some(id) if validate_safe_id(id) => id.to_owned(),
        _ => thumbnail
            .file_stem()
            .context("Missing generated ID")?
            .to_string_lossy()
            .into_owned(),
    };
    let (default_w, default_h) = displays()
        .into_iter()
        .find(|d| d.primary)
        .or_else(|| displays().into_iter().next())
        .map_or((1920, 1080), |d| {
            (d.width.clamp(1, 1920), d.height.clamp(1, 1080))
        });
    let item = Wallpaper {
        id,
        title,
        kind,
        path: Some(path),
        favorite: false,
        width: default_w,
        height: default_h,
        fps: None,
        thumbnail: None,
        proxy_path: Vec::new(),
        content_hash: None,
    };
    Ok((item, thumbnail, web_thumb))
}

fn prepare_web_thumbnail(source_image: &Path, dest_png: &Path) -> Result<()> {
    let img = image::open(source_image)
        .with_context(|| format!("Decode web wallpaper preview {}", source_image.display()))?;
    let resized = img.resize_to_fill(640, 400, image::imageops::FilterType::Lanczos3);
    resized
        .save_with_format(dest_png, image::ImageFormat::Png)
        .with_context(|| format!("Write PNG thumbnail {}", dest_png.display()))?;
    Ok(())
}

fn prepare_item(path: &Path, directory: &Path) -> Result<Wallpaper> {
    prepare_item_with_id(path, None, directory)
}

fn prepare_item_with_id(
    path: &Path,
    custom_id: Option<&str>,
    directory: &Path,
) -> Result<Wallpaper> {
    let (mut item, thumbnail, web_thumb) = prepare_item_metadata(path, custom_id, directory)?;
    let source = item
        .path
        .as_deref()
        .context("Wallpaper source file is unavailable")?;
    let final_thumb_path = directory.join(format!("{}.png", item.id));
    let mut has_thumb = false;
    if item.kind.shader() {
        shader::thumbnail(&item, &thumbnail)?;
        has_thumb = true;
    } else if item.kind.web() {
        if let Some(thumb_src) = web_thumb
            && prepare_web_thumbnail(&thumb_src, &thumbnail).is_ok()
        {
            has_thumb = true;
        }
    } else {
        (item.width, item.height, item.fps) = video::thumbnail(source, &thumbnail)?;
        has_thumb = true;
    }
    if has_thumb {
        if custom_id.is_some() {
            thumbnail.persist(&final_thumb_path)?;
            item.thumbnail = Some(final_thumb_path);
        } else {
            item.thumbnail = Some(thumbnail.keep()?);
        }
    }
    Ok(item)
}

enum LayerKind {
    Shader(Box<shader::DesktopShader>),
    Video(Box<video::DesktopVideo>, Option<f32>),
    Web(Box<web::DesktopWeb>),
}

struct Layer {
    wallpaper_id: String,
    kind: LayerKind,
    window: shell::Window,
    next_frame: Instant,
    bounds: shell::Bounds,
}

struct Engine {
    slot: shell::DesktopSlot,
    layers: Vec<Layer>,
    proxy_jobs: Vec<proxy::Job>,
    resolved_proxies: Vec<(String, PathBuf)>,
    /// Weak-GPU profile: lower proxy ceiling and a 30 FPS cap.
    lite: bool,
}

fn log_attach_slot_rate_limited(slot_desc: &str, display_count: usize) {
    static LAST_ATTACH_LOG: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();
    let key = format!("{slot_desc}:{display_count}");
    let now = Instant::now();
    let lock = LAST_ATTACH_LOG.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        if let Some((prev_key, prev_at)) = guard.as_ref()
            && prev_key == &key
            && now.duration_since(*prev_at) < Duration::from_secs(10)
        {
            return;
        }
        *guard = Some((key, now));
    }
    append_log(
        "daemon.log",
        "INFO",
        &format!(
            "Attaching engine using desktop slot {slot_desc} across {display_count} display(s)"
        ),
    );
}

impl Engine {
    fn new(config: &Config, displays: &[Display], host: HWND) -> Result<Self> {
        let slot = shell::ensure_desktop_slot()?;
        let slot_desc = match slot {
            shell::DesktopSlot::WorkerW(_) => "WorkerW",
            shell::DesktopSlot::Raised {
                expect_worker: true,
                ..
            } => "Raised(WorkerW)",
            shell::DesktopSlot::Raised {
                expect_worker: false,
                ..
            } => "Raised(Fallback)",
        };
        log_attach_slot_rate_limited(slot_desc, displays.len());
        let lite = video::dedicated_vram_mb().is_some_and(|mb| mb < 2048);
        let mut layers = Vec::new();
        let mut proxy_jobs = Vec::new();
        let mut resolved_proxies = Vec::new();
        let mut shared_gpu: Option<Arc<shader::Gpu>> = None;
        if config.scaling == Scaling::Span {
            let bounds = shell::span(displays).context("No connected display")?;
            let item = config
                .wallpaper(&config.current)
                .context("No wallpaper selected")?;
            let (layer, job, resolved) = Self::layer(
                host,
                slot,
                bounds,
                config,
                item,
                true,
                lite,
                &mut shared_gpu,
            )?;
            layers.push(layer);
            proxy_jobs.extend(job);
            if let Some(p) = resolved {
                resolved_proxies.push((item.id.clone(), p));
            }
        } else {
            let mut sound = false;
            for display in displays {
                if let Some(item) = config.wallpaper(config.assigned(&display.id)) {
                    let audio = item.kind.video() && !sound;
                    let (layer, job, resolved) = Self::layer(
                        host,
                        slot,
                        display.into(),
                        config,
                        item,
                        audio,
                        lite,
                        &mut shared_gpu,
                    )?;
                    layers.push(layer);
                    proxy_jobs.extend(job);
                    if let Some(p) = resolved {
                        resolved_proxies.push((item.id.clone(), p));
                    }
                    sound |= audio;
                }
            }
        }
        if layers.is_empty() {
            bail!("No wallpaper or display is available");
        }
        for layer in &mut layers {
            // SAFETY: All layers are attached, rendered, and own their child windows.
            let _ = unsafe { ShowWindow(layer.window.0, SW_SHOWNOACTIVATE) };
            shell::ensure_zorder(&layer.window, slot, layer.bounds);
            if let LayerKind::Video(video, _) = &mut layer.kind {
                video.invalidate_frame();
            }
        }
        Ok(Self {
            slot,
            layers,
            proxy_jobs,
            resolved_proxies,
            lite,
        })
    }

    fn healthy(&self) -> bool {
        self.layers
            .iter()
            .all(|layer| shell::slot_healthy(self.slot, &layer.window, layer.bounds))
    }

    #[allow(clippy::too_many_arguments)]
    fn layer(
        host: HWND,
        slot: shell::DesktopSlot,
        bounds: shell::Bounds,
        config: &Config,
        item: &Wallpaper,
        audio: bool,
        lite: bool,
        shared_gpu: &mut Option<Arc<shader::Gpu>>,
    ) -> Result<(Layer, Option<proxy::Job>, Option<PathBuf>)> {
        let raw_source = item.path.as_deref().context(if item.kind.shader() {
            "Wallpaper source file is unavailable"
        } else if item.kind.web() {
            "Web wallpaper entry file is unavailable"
        } else {
            "Video has no file path"
        })?;
        let max_bytes = if item.kind.shader() {
            Some(MAX_SHADER_BYTES)
        } else if item.kind.web() {
            Some(32 * 1024 * 1024)
        } else {
            None
        };
        let source = validate_local_file(raw_source, max_bytes)?;

        // Create and attach the hidden child window before constructing the
        // DXGI/wgpu swapchain so DWM/DPI bounds are settled prior to surface init.
        let window = shell::wallpaper_window(host, bounds)?;
        shell::attach(&window, slot, bounds)?;

        let (kind, proxy_job, resolved_proxy) = if item.kind.shader() {
            let (desktop_shader, gpu) = shader::DesktopShader::new(
                shared_gpu.as_ref(),
                window.0,
                bounds,
                item,
                lite,
                config.shader_scale,
            )?;
            if shared_gpu.is_none() {
                *shared_gpu = Some(gpu);
            }
            (LayerKind::Shader(Box::new(desktop_shader)), None, None)
        } else if item.kind.web() {
            let desktop_web = web::DesktopWeb::new(window.0, bounds, &item.id, &source, config)?;
            (LayerKind::Web(Box::new(desktop_web)), None, None)
        } else {
            // Cap video proxy target to 1920x1080 max (or 1280x720 on weak GPUs).
            let (plan_w, plan_h) = if lite {
                proxy::fit_bounds(bounds.width, bounds.height, 1280, 720)
            } else {
                proxy::fit_bounds(bounds.width, bounds.height, 1920, 1080)
            };
            let plan = proxy::plan(
                &item.id,
                &source,
                item.width,
                item.height,
                plan_w,
                plan_h,
                item.fps,
            );
            let (playback_path, proxy_job) = plan.map_or_else(
                || (source.clone(), None),
                |plan| (plan.playback_path, plan.job),
            );
            let open = |path: &Path| {
                video::DesktopVideo::new(
                    window.0,
                    bounds.width,
                    bounds.height,
                    item,
                    path,
                    config,
                    audio,
                )
            };
            let (video, used_proxy) = match open(&playback_path) {
                Err(_) if playback_path != source => {
                    // The cached proxy is unreadable; remove it so it is rebuilt
                    // from the source instead of stalling every retry.
                    let _ = fs::remove_file(&playback_path);
                    (open(&source)?, None)
                }
                result => (result?, (playback_path != source).then_some(playback_path)),
            };
            (
                LayerKind::Video(Box::new(video), item.fps),
                proxy_job,
                used_proxy,
            )
        };
        Ok((
            Layer {
                wallpaper_id: item.id.clone(),
                kind,
                window,
                next_frame: Instant::now(),
                bounds,
            },
            proxy_job,
            resolved_proxy,
        ))
    }

    fn take_proxy_jobs(&mut self) -> Vec<proxy::Job> {
        std::mem::take(&mut self.proxy_jobs)
    }

    fn take_resolved_proxies(&mut self) -> Vec<(String, PathBuf)> {
        std::mem::take(&mut self.resolved_proxies)
    }

    fn next_frame(&self) -> Instant {
        self.layers
            .iter()
            .map(|layer| layer.next_frame)
            .min()
            .unwrap_or_else(Instant::now)
    }

    /// Push the next due frame out while the wallpaper is held, so the
    /// message loop sleeps instead of spinning.
    fn hold_until(&mut self, at: Instant) {
        for layer in &mut self.layers {
            layer.next_frame = at.max(layer.next_frame);
        }
    }

    fn has_shader(&self) -> bool {
        self.layers
            .iter()
            .any(|layer| matches!(layer.kind, LayerKind::Shader(_)))
    }

    fn has_web(&self) -> bool {
        self.layers
            .iter()
            .any(|layer| matches!(layer.kind, LayerKind::Web(_)))
    }

    fn all_occluded(&self) -> bool {
        !self.layers.is_empty()
            && self
                .layers
                .iter()
                .all(|layer| governor::is_hwnd_occluded(layer.window.0))
    }

    fn layer_period(&self, layer: &Layer, config: &Config, scale: f32) -> Duration {
        let fps = match config.fps {
            Fps::Thirty => 30.0,
            Fps::Sixty => 60.0,
            Fps::Auto => match layer.kind {
                LayerKind::Shader(_) => 24.0,
                LayerKind::Video(_, fps) => f64::from(fps.unwrap_or(30.0).clamp(1.0, 60.0)),
                LayerKind::Web(_) => 30.0,
            },
        }
        .min(if self.lite { 30.0 } else { f64::INFINITY })
            * f64::from(scale.max(1.0 / 6.0));
        Duration::from_secs_f64(fps.clamp(1.0, 60.0).recip())
    }

    fn frame_period(&self, config: &Config, scale: f32) -> Duration {
        self.layers
            .iter()
            .map(|layer| self.layer_period(layer, config, scale))
            .min()
            .unwrap_or_else(|| Duration::from_secs_f64(1.0 / 24.0))
    }

    fn draw(&mut self, now: Instant, config: &Config, audio: [f32; 4], scale: f32) -> Result<bool> {
        let mut drew = false;
        let lite = self.lite;
        for layer in &mut self.layers {
            if now < layer.next_frame {
                continue;
            }
            if let LayerKind::Shader(shader) = &layer.kind
                && shader.is_occluded()
            {
                // Sleep cleanly when covered by a maximized window instead of waking 24 times/sec.
                layer.next_frame = now + Duration::from_millis(350);
                continue;
            }
            if let LayerKind::Web(web) = &mut layer.kind
                && web.is_occluded()
            {
                web.set_suspended(true);
                layer.next_frame = now + Duration::from_millis(350);
                continue;
            }
            let fps = match config.fps {
                Fps::Thirty => 30.0,
                Fps::Sixty => 60.0,
                Fps::Auto => match layer.kind {
                    LayerKind::Shader(_) => 24.0,
                    LayerKind::Video(_, fps) => f64::from(fps.unwrap_or(30.0).clamp(1.0, 60.0)),
                    LayerKind::Web(_) => 30.0,
                },
            }
            .min(if lite { 30.0 } else { f64::INFINITY })
                * f64::from(scale.max(1.0 / 6.0));
            let period = Duration::from_secs_f64(fps.clamp(1.0, 60.0).recip());
            let next = layer.next_frame + period;
            layer.next_frame = if next > now { next } else { now + period };
            drew = true;
            match &mut layer.kind {
                LayerKind::Shader(shader) => shader.draw(config, audio)?,
                LayerKind::Video(video, _) => video.draw(config)?,
                LayerKind::Web(web) => web.tick(config)?,
            }
        }
        Ok(drew)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sleepy_cat(id: &str, path: &str) -> Wallpaper {
        Wallpaper {
            id: id.into(),
            title: "Sleepy Cat".into(),
            kind: Kind::Web,
            path: Some(PathBuf::from(path)),
            favorite: false,
            width: 1920,
            height: 1080,
            fps: None,
            thumbnail: None,
            proxy_path: Vec::new(),
            content_hash: None,
        }
    }

    #[test]
    fn external_reimport_dedup_detects_matching_managed_file_content() {
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("wall-aaaa");
        let dir_b = tmp.path().join("wall-bbbb");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        let file_a = dir_a.join("cat.mp4");
        let file_b = dir_b.join("cat.mp4");
        let diff_file = dir_b.join("dog.mp4");
        fs::write(&file_a, b"identical-video-payload").unwrap();
        fs::write(&file_b, b"identical-video-payload").unwrap();
        fs::write(&diff_file, b"different-video-payload").unwrap();

        let mut existing = vec![Wallpaper {
            id: "wall-aaaa".into(),
            title: "cat".into(),
            kind: Kind::Mp4,
            path: Some(file_a),
            favorite: false,
            width: 1920,
            height: 1080,
            fps: Some(30.0),
            thumbnail: None,
            proxy_path: Vec::new(),
            content_hash: None,
        }];
        let mut dup_candidate = Wallpaper {
            id: "wall-bbbb".into(),
            title: "cat".into(),
            kind: Kind::Mp4,
            path: Some(file_b),
            favorite: false,
            width: 1920,
            height: 1080,
            fps: Some(30.0),
            thumbnail: None,
            proxy_path: Vec::new(),
            content_hash: None,
        };
        let mut unique_candidate = Wallpaper {
            id: "wall-cccc".into(),
            title: "dog".into(),
            kind: Kind::Mp4,
            path: Some(diff_file),
            favorite: false,
            width: 1920,
            height: 1080,
            fps: Some(30.0),
            thumbnail: None,
            proxy_path: Vec::new(),
            content_hash: None,
        };

        let mut backfilled = Vec::new();
        assert!(find_duplicate_content(
            &mut existing,
            &mut dup_candidate,
            &mut backfilled
        ));
        assert_eq!(backfilled.len(), 1);
        assert!(!find_duplicate_content(
            &mut existing,
            &mut unique_candidate,
            &mut backfilled
        ));

        // Web wallpapers sharing identical index.html but differing folder assets are NOT false duplicates.
        let web_dir_a = tmp.path().join("wall-weba");
        let web_dir_b = tmp.path().join("wall-webb");
        fs::create_dir_all(&web_dir_a).unwrap();
        fs::create_dir_all(&web_dir_b).unwrap();
        fs::write(web_dir_a.join("index.html"), b"<html>same</html>").unwrap();
        fs::write(web_dir_b.join("index.html"), b"<html>same</html>").unwrap();
        fs::write(web_dir_a.join("asset.js"), b"v1").unwrap();
        fs::write(web_dir_b.join("asset.js"), b"v2").unwrap();
        let mut web_existing = vec![sample_sleepy_cat(
            "wall-weba",
            &web_dir_a.join("index.html").to_string_lossy(),
        )];
        let mut web_candidate =
            sample_sleepy_cat("wall-webb", &web_dir_b.join("index.html").to_string_lossy());
        let mut web_backfill = Vec::new();
        assert!(!find_duplicate_content(
            &mut web_existing,
            &mut web_candidate,
            &mut web_backfill
        ));

        // Verify proxy_failed map prunes entries matching removed wallpaper ID.
        let mut proxy_failed: HashMap<PathBuf, (String, Instant)> = HashMap::new();
        proxy_failed.insert(PathBuf::from("a.mp4"), ("wall-aaaa".into(), Instant::now()));
        proxy_failed.insert(PathBuf::from("b.mp4"), ("wall-bbbb".into(), Instant::now()));
        proxy_failed.retain(|_, (wid, _)| wid != "wall-aaaa");
        assert_eq!(proxy_failed.len(), 1);
        assert!(proxy_failed.contains_key(&PathBuf::from("b.mp4")));
    }

    #[test]
    fn sleepy_cat_seeding_runs_once_deduplicates_and_never_resurrects() {
        // 1. Fresh config activates sleepy-cat and records seeded_defaults.
        let mut fresh = Config::default();
        let (activated, accepted, discarded) = merge_seed_into_config(
            &mut fresh,
            SeedOutcome {
                default_item: Some(sample_sleepy_cat(
                    "wall-cat1",
                    r"C:\Users\Test\AppData\Local\Nivox\wallpapers\wall-cat1\index.html",
                )),
                record_sleepy_cat: true,
                extra_items: Vec::new(),
                extra_dir_present: false,
            },
        );
        assert!(activated);
        assert_eq!(accepted.len(), 1);
        assert!(discarded.is_empty());
        assert_eq!(fresh.current, "wall-cat1");
        assert_eq!(fresh.seeded_defaults, vec!["sleepy-cat"]);

        // 2. Deleting sleepy-cat keeps seeded_defaults intact -> future startup skips seeding.
        fresh.library.clear();
        fresh.current.clear();
        let need_sleepy_cat = !fresh
            .seeded_defaults
            .iter()
            .any(|s| s.eq_ignore_ascii_case("sleepy-cat"));
        assert!(!need_sleepy_cat);

        // 3. Existing config with legacy sleepy-cat matches without duplicating.
        let mut existing = Config::default();
        existing.library.push(sample_sleepy_cat(
            "wall-old",
            r"C:\Users\Test\Saved-Wallpapers\sleepy-cat\index.html",
        ));
        existing.current = "wall-old".into();
        let need = !existing
            .seeded_defaults
            .iter()
            .any(|s| s.eq_ignore_ascii_case("sleepy-cat"));
        let matched = need && config_has_default_match(&existing.library, "sleepy-cat");
        assert!(matched);
        let (activated_existing, accepted_existing, discarded_existing) = merge_seed_into_config(
            &mut existing,
            SeedOutcome {
                default_item: Some(sample_sleepy_cat(
                    "wall-dup",
                    r"C:\Users\Test\AppData\Local\Nivox\wallpapers\wall-dup\index.html",
                )),
                record_sleepy_cat: true,
                extra_items: Vec::new(),
                extra_dir_present: false,
            },
        );
        assert!(!activated_existing);
        assert!(accepted_existing.is_empty());
        assert_eq!(discarded_existing.len(), 1);
        assert_eq!(existing.library.len(), 1);
        assert_eq!(existing.seeded_defaults, vec!["sleepy-cat"]);
    }
}
