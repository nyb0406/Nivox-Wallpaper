use std::{
    cell::Cell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use nivox_shared::{
    Config, Fps, config_dir, is_valid_web_property_value, merged_lively_properties,
    read_lively_property_defaults, sanitize_brightness,
};
use webview2_com::{
    BrowserProcessExitedEventHandler, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, Microsoft::Web::WebView2::Win32::*,
    NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, PermissionRequestedEventHandler, TrySuspendCompletedHandler,
    take_pwstr,
};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, RECT, RPC_E_CHANGED_MODE, S_FALSE, S_OK},
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON},
            WindowsAndMessaging::{
                DispatchMessageW, GA_ROOT, GetAncestor, GetClassNameW, GetCursorPos,
                GetForegroundWindow, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx,
                PM_REMOVE, PeekMessageW, QS_ALLINPUT, TranslateMessage, WindowFromPoint,
            },
        },
    },
    core::{BOOL, Interface, PCWSTR, PWSTR, w},
};

use crate::{governor, shell};

const VIRTUAL_HOST: &str = "nivox.local";
const INIT_TIMEOUT: Duration = Duration::from_secs(12);

pub struct DesktopWeb {
    hwnd: HWND,
    bounds: shell::Bounds,
    entry: PathBuf,
    environment: Option<ICoreWebView2Environment>,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    nav_ready: Rc<Cell<bool>>,
    browser_exited: Rc<Cell<bool>>,
    has_exit_event: bool,
    suspended: bool,
    last_muted: bool,
    last_fps_cap: u32,
    desired_brightness: Rc<Cell<f32>>,
    applied_brightness: Rc<Cell<f32>>,
    last_cursor: Option<(i32, i32)>,
    last_lbutton: bool,
}

impl DesktopWeb {
    pub fn new(
        hwnd: HWND,
        bounds: shell::Bounds,
        wallpaper_id: &str,
        entry: &Path,
        config: &Config,
    ) -> Result<Self> {
        ensure_runtime_installed()?;

        let folder = entry
            .parent()
            .context("Web wallpaper needs a parent directory")?;
        let file_name = entry
            .file_name()
            .and_then(|s| s.to_str())
            .context("Web wallpaper filename must be valid UTF-8")?;

        let user_data = config_dir()?.join("webview2");
        std::fs::create_dir_all(&user_data).context("Create WebView2 user data directory")?;

        // SAFETY: Ensure this daemon UI thread is in STA (never uninitialized/flipped on drop).
        let co_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if co_hr == RPC_E_CHANGED_MODE {
            bail!("WebView2 requires a COM STA thread, but this thread is in MTA.");
        } else if co_hr != S_OK && co_hr != S_FALSE {
            co_hr.ok().context("Initialize COM STA for WebView2")?;
        }

        Self::init_inner(
            hwnd,
            bounds,
            wallpaper_id,
            folder,
            file_name,
            entry,
            &user_data,
            config,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn init_inner(
        hwnd: HWND,
        bounds: shell::Bounds,
        wallpaper_id: &str,
        folder: &Path,
        file_name: &str,
        entry: &Path,
        user_data: &Path,
        config: &Config,
    ) -> Result<Self> {
        let user_data_wide = to_wide(user_data.as_os_str());
        let (env_tx, env_rx) = mpsc::channel();
        let env_handler =
            CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |hr, env| {
                let _ = env_tx.send(hr.map(|()| env));
                Ok(())
            }));
        // SAFETY: Valid wide path and COM callback handler.
        unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                None,
                PCWSTR(user_data_wide.as_ptr()),
                None,
                &env_handler,
            )
        }
        .map_err(friendly_runtime_error)?;

        let environment: ICoreWebView2Environment = pump_until(&env_rx, INIT_TIMEOUT)
            .context("Timed out waiting for WebView2 environment")?
            .map_err(friendly_runtime_error)?
            .context("Empty WebView2 environment")?;

        let (ctrl_tx, ctrl_rx) = mpsc::channel();
        let ctrl_handler =
            CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |hr, ctrl| {
                let _ = ctrl_tx.send(hr.map(|()| ctrl));
                Ok(())
            }));
        // SAFETY: `hwnd` is an existing child window owned by this daemon thread.
        unsafe { environment.CreateCoreWebView2Controller(hwnd, &ctrl_handler) }
            .context("Create WebView2 controller")?;

        let controller: ICoreWebView2Controller = pump_until(&ctrl_rx, INIT_TIMEOUT)
            .context("Timed out waiting for WebView2 controller")?
            .context("Initialize WebView2 controller")?
            .context("Empty WebView2 controller")?;

        // Prevent white flash while local HTML initializes.
        if let Ok(ctrl2) = controller.cast::<ICoreWebView2Controller2>() {
            let dark = COREWEBVIEW2_COLOR {
                A: 255,
                R: 12,
                G: 10,
                B: 20,
            };
            // SAFETY: Valid COM call on controller2.
            let _ = unsafe { ctrl2.SetDefaultBackgroundColor(dark) };
        }

        // SAFETY: Physical client bounds relative to our fullscreen-child `hwnd`.
        unsafe {
            controller
                .SetBounds(RECT {
                    left: 0,
                    top: 0,
                    right: bounds.width as i32,
                    bottom: bounds.height as i32,
                })
                .context("Resize WebView2 controller")?;
            controller
                .SetIsVisible(true)
                .context("Show WebView2 controller")?;
        }

        // SAFETY: Retrieve core WebView2 interface from live controller.
        let webview = unsafe { controller.CoreWebView2() }.context("Get CoreWebView2")?;
        configure_settings(&webview)?;

        let muted = config.muted || config.volume == 0;
        if let Ok(wv8) = webview.cast::<ICoreWebView2_8>() {
            // SAFETY: Valid mute call on `ICoreWebView2_8`.
            let _ = unsafe { wv8.SetIsMuted(muted) };
        }

        let folder_wide = to_wide(folder.as_os_str());
        if let Ok(wv3) = webview.cast::<ICoreWebView2_3>() {
            // SAFETY: Maps `https://nivox.local/` read-only to the validated local wallpaper directory.
            unsafe {
                wv3.SetVirtualHostNameToFolderMapping(
                    w!("nivox.local"),
                    PCWSTR(folder_wide.as_ptr()),
                    COREWEBVIEW2_HOST_RESOURCE_ACCESS_KIND_ALLOW,
                )
            }
            .context("Map virtual host to local wallpaper directory")?;
        } else {
            bail!(
                "WebView2 Runtime is too old for virtual host isolation (ICoreWebView2_3 missing)"
            );
        }

        install_navigation_guards(&webview)?;

        let fps_cap = fps_cap_for(config.fps);
        install_early_script(&webview, fps_cap, bounds.width, bounds.height)?;

        let nav_ready = Rc::new(Cell::new(false));
        let browser_exited = Rc::new(Cell::new(false));
        let has_exit_event = if let Ok(env5) = environment.cast::<ICoreWebView2Environment5>() {
            let exited_flag = Rc::clone(&browser_exited);
            let exit_handler = BrowserProcessExitedEventHandler::create(Box::new(move |_, _| {
                exited_flag.set(true);
                Ok(())
            }));
            let mut token = 0i64;
            // SAFETY: Valid COM call on `ICoreWebView2Environment5`.
            unsafe { env5.add_BrowserProcessExited(&exit_handler, &mut token) }.is_ok()
        } else {
            false
        };
        let props = merged_lively_properties(entry, config.web_properties.get(wallpaper_id));
        let initial_brightness = sanitize_brightness(config.brightness);
        let desired_brightness = Rc::new(Cell::new(initial_brightness));
        let applied_brightness = Rc::new(Cell::new(initial_brightness));
        install_navigation_completed(
            &webview,
            Rc::clone(&nav_ready),
            props,
            Rc::clone(&desired_brightness),
            Rc::clone(&applied_brightness),
        )?;

        let target_url = format!("https://{VIRTUAL_HOST}/{}", encode_uri_segment(file_name));
        let target_wide = to_wide(target_url.as_ref());
        // SAFETY: `target_wide` is NUL-terminated UTF-16.
        unsafe { webview.Navigate(PCWSTR(target_wide.as_ptr())) }
            .context("Navigate WebView2 to local wallpaper")?;

        Ok(Self {
            hwnd,
            bounds,
            entry: entry.to_path_buf(),
            environment: Some(environment),
            controller: Some(controller),
            webview: Some(webview),
            nav_ready,
            browser_exited,
            has_exit_event,
            suspended: false,
            last_muted: muted,
            last_fps_cap: fps_cap,
            desired_brightness,
            applied_brightness,
            last_cursor: None,
            last_lbutton: false,
        })
    }

    pub fn set_brightness(&mut self, brightness: f32) {
        let clean = sanitize_brightness(brightness);
        self.desired_brightness.set(clean);
        if !self.nav_ready.get() || (self.applied_brightness.get() - clean).abs() <= 0.001 {
            return;
        }
        if let Some(wv) = &self.webview {
            let script = format_brightness_script(clean);
            let wide = to_wide(script.as_ref());
            // SAFETY: `wide` is NUL-terminated UTF-16 containing a validated numeric literal.
            let _ = unsafe { wv.ExecuteScript(PCWSTR(wide.as_ptr()), None) };
            self.applied_brightness.set(clean);
        }
    }

    pub fn set_fps(&mut self, fps: Fps) {
        let cap = fps_cap_for(fps);
        if self.last_fps_cap == cap {
            return;
        }
        self.last_fps_cap = cap;
        if let Some(wv) = &self.webview {
            let script = format!("window.__nivoxFpsCap={cap};");
            let wide = to_wide(script.as_ref());
            // SAFETY: `wide` is NUL-terminated UTF-16.
            let _ = unsafe { wv.ExecuteScript(PCWSTR(wide.as_ptr()), None) };
        }
    }

    pub fn set_property(&self, name: &str, value: &serde_json::Value) {
        if !self.nav_ready.get() || !is_valid_web_property_value(value) {
            return;
        }
        let Some(wv) = &self.webview else {
            return;
        };
        if let (Ok(kj), Ok(vj)) = (serde_json::to_string(name), serde_json::to_string(value)) {
            let script = format!(
                "if(typeof window.livelyPropertyListener==='function'){{try{{window.livelyPropertyListener({kj},{vj});}}catch(_){{}}}}"
            );
            let wide = to_wide(script.as_ref());
            // SAFETY: `wide` is NUL-terminated UTF-16.
            let _ = unsafe { wv.ExecuteScript(PCWSTR(wide.as_ptr()), None) };
        }
    }

    pub fn reset_properties(&self) {
        if !self.nav_ready.get() {
            return;
        }
        let Some(wv) = &self.webview else {
            return;
        };
        let props = read_lively_property_defaults(&self.entry);
        if props.is_empty() {
            return;
        }
        let mut js = String::from("if(typeof window.livelyPropertyListener==='function'){");
        for (k, v) in &props {
            if let (Ok(kj), Ok(vj)) = (serde_json::to_string(k), serde_json::to_string(v)) {
                js.push_str("try{window.livelyPropertyListener(");
                js.push_str(&kj);
                js.push(',');
                js.push_str(&vj);
                js.push_str(");}catch(_){}");
            }
        }
        js.push('}');
        let wide = to_wide(js.as_ref());
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let _ = unsafe { wv.ExecuteScript(PCWSTR(wide.as_ptr()), None) };
    }

    pub fn set_muted(&mut self, muted: bool) {
        if self.last_muted == muted {
            return;
        }
        self.last_muted = muted;
        if let Some(wv) = &self.webview
            && let Ok(wv8) = wv.cast::<ICoreWebView2_8>()
        {
            // SAFETY: Valid COM call on `ICoreWebView2_8`.
            let _ = unsafe { wv8.SetIsMuted(muted) };
        }
    }

    pub fn set_suspended(&mut self, suspend: bool) {
        if self.suspended == suspend {
            return;
        }
        self.suspended = suspend;
        let Some(controller) = &self.controller else {
            return;
        };
        if suspend {
            // SAFETY: Hides WebView2 cleanly and enters low-resource suspension.
            let _ = unsafe { controller.SetIsVisible(false) };
            if let Some(wv) = &self.webview
                && let Ok(wv3) = wv.cast::<ICoreWebView2_3>()
            {
                let handler = TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(())));
                // SAFETY: Best-effort suspension while desktop is occluded/held/paused.
                let _ = unsafe { wv3.TrySuspend(&handler) };
            }
        } else {
            if let Some(wv) = &self.webview
                && let Ok(wv3) = wv.cast::<ICoreWebView2_3>()
            {
                // SAFETY: Resumes WebView2 when visible again.
                let _ = unsafe { wv3.Resume() };
            }
            // SAFETY: Restores controller visibility.
            let _ = unsafe { controller.SetIsVisible(true) };
        }
    }

    pub fn is_occluded(&self) -> bool {
        governor::is_hwnd_occluded(self.hwnd)
    }

    pub fn tick(&mut self, config: &Config) -> Result<()> {
        self.set_muted(config.muted || config.volume == 0);
        self.set_fps(config.fps);
        self.set_brightness(config.brightness);
        if self.is_occluded() {
            self.set_suspended(true);
            return Ok(());
        }
        self.set_suspended(false);
        if !self.nav_ready.get() {
            return Ok(());
        }
        let Some(wv) = &self.webview else {
            return Ok(());
        };

        let mut pt = POINT::default();
        // SAFETY: Read-only global cursor query.
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return Ok(());
        }
        let inside = pt.x >= self.bounds.x
            && pt.x < self.bounds.x.saturating_add(self.bounds.width as i32)
            && pt.y >= self.bounds.y
            && pt.y < self.bounds.y.saturating_add(self.bounds.height as i32);
        if !inside {
            self.last_lbutton = false;
            return Ok(());
        }

        let moved = self.last_cursor != Some((pt.x, pt.y));
        // SAFETY: Read-only key state bitmask check.
        let lbutton_now =
            (unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } as u16 & 0x8000) != 0;
        let lbutton_edge = lbutton_now != self.last_lbutton;
        self.last_lbutton = lbutton_now;

        let (down, up) = if lbutton_edge && desktop_background_is_target(pt, self.hwnd) {
            (lbutton_now, !lbutton_now)
        } else {
            (false, false)
        };

        if !moved && !down && !up {
            return Ok(());
        }
        self.last_cursor = Some((pt.x, pt.y));

        let local_x = pt.x - self.bounds.x;
        let local_y = pt.y - self.bounds.y;
        let script = format!(
            "window.__nivoxMouse&&window.__nivoxMouse({local_x},{local_y},{},{});",
            if down { 1 } else { 0 },
            if up { 1 } else { 0 },
        );
        let script_wide = to_wide(script.as_ref());
        // SAFETY: `script_wide` is NUL-terminated UTF-16.
        let _ = unsafe { wv.ExecuteScript(PCWSTR(script_wide.as_ptr()), None) };
        Ok(())
    }
}

impl Drop for DesktopWeb {
    fn drop(&mut self) {
        self.webview.take();
        if let Some(controller) = self.controller.take() {
            // SAFETY: Close the WebView2 controller so `msedgewebview2.exe` begins shutdown.
            unsafe {
                let _ = controller.SetIsVisible(false);
                let _ = controller.Close();
            }
            drop(controller);
            let wait_limit = if self.has_exit_event {
                Duration::from_millis(1500)
            } else {
                Duration::from_millis(150)
            };
            pump_until_flag(&self.browser_exited, wait_limit);
        }
        self.environment.take();
    }
}

fn pump_until_flag(flag: &Cell<bool>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !flag.get() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut msg = MSG::default();
        // SAFETY: Pumps thread messages briefly while WebView2 closes its child processes.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
                if flag.get() {
                    return;
                }
            }
            let wait_ms = u32::try_from(remaining.as_millis()).unwrap_or(20).min(20);
            MsgWaitForMultipleObjectsEx(None, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
    }
}

fn ensure_runtime_installed() -> Result<()> {
    let mut version = PWSTR::null();
    // SAFETY: Queries installed Edge WebView2 Runtime version string; `take_pwstr` frees it.
    let hr = unsafe { GetAvailableCoreWebView2BrowserVersionString(None, &mut version) };
    let text = take_pwstr(version);
    if hr.is_err() || text.trim().is_empty() {
        bail!(
            "Microsoft Edge WebView2 Runtime is not installed. Install Microsoft Edge WebView2 Runtime to run Web/HTML wallpapers."
        );
    }
    Ok(())
}

fn friendly_runtime_error(err: windows::core::Error) -> anyhow::Error {
    if err.code() == windows::core::HRESULT::from_win32(2) {
        anyhow::anyhow!(
            "Microsoft Edge WebView2 Runtime is unavailable. Install Microsoft Edge WebView2 Runtime to run Web/HTML wallpapers."
        )
    } else {
        anyhow::anyhow!("WebView2 startup failed: {err}")
    }
}

fn configure_settings(webview: &ICoreWebView2) -> Result<()> {
    // SAFETY: Retrieves WebView2 settings on live UI thread instance.
    let settings = unsafe { webview.Settings() }.context("Get WebView2 settings")?;
    unsafe {
        let _ = settings.SetIsScriptEnabled(true);
        let _ = settings.SetIsWebMessageEnabled(true);
        let _ = settings.SetAreDefaultContextMenusEnabled(false);
        let _ = settings.SetIsStatusBarEnabled(false);
        let _ = settings.SetIsZoomControlEnabled(false);
        let _ = settings.SetAreHostObjectsAllowed(false);
        #[cfg(not(debug_assertions))]
        let _ = settings.SetAreDevToolsEnabled(false);
    }
    Ok(())
}

fn install_navigation_guards(webview: &ICoreWebView2) -> Result<()> {
    let nav_handler = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            let mut uri_pwstr = PWSTR::null();
            // SAFETY: `take_pwstr` frees the COM-allocated string returned by `Uri`.
            let _ = unsafe { args.Uri(&mut uri_pwstr) };
            let uri = take_pwstr(uri_pwstr);
            if !is_allowed_uri(&uri) {
                let _ = unsafe { args.SetCancel(true) };
            }
        }
        Ok(())
    }));
    // SAFETY: Registers navigation filter callback on WebView2.
    unsafe { webview.add_NavigationStarting(&nav_handler, std::ptr::null_mut()) }
        .context("Install WebView2 navigation filter")?;

    let popup_handler = NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            // SAFETY: Block all popups/new windows from wallpaper scripts.
            let _ = unsafe { args.SetHandled(true) };
        }
        Ok(())
    }));
    // SAFETY: Registers popup blocker on WebView2.
    unsafe { webview.add_NewWindowRequested(&popup_handler, std::ptr::null_mut()) }
        .context("Install WebView2 popup blocker")?;

    let perm_handler = PermissionRequestedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            // SAFETY: Deny camera/mic/geolocation/notification permissions inside wallpapers.
            let _ = unsafe { args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY) };
        }
        Ok(())
    }));
    // SAFETY: Registers permission denial callback on WebView2.
    unsafe { webview.add_PermissionRequested(&perm_handler, std::ptr::null_mut()) }
        .context("Install WebView2 permission guard")?;

    Ok(())
}

fn fps_cap_for(fps: Fps) -> u32 {
    match fps {
        Fps::Auto => 24,
        Fps::Thirty => 30,
        Fps::Sixty => 60,
    }
}

fn install_early_script(
    webview: &ICoreWebView2,
    fps_cap: u32,
    bounds_w: u32,
    bounds_h: u32,
) -> Result<()> {
    let bw = bounds_w.max(1);
    let bh = bounds_h.max(1);
    let js = format!(
        r#"(function(){{
window.__nivoxFpsCap={fps_cap};
window.__nivoxBounds=[{bw},{bh}];
try{{
  Object.defineProperty(window,'devicePixelRatio',{{
    get:function(){{return 1;}},
    configurable:true
  }});
}}catch(_){{}}
var origRAF=window.requestAnimationFrame?window.requestAnimationFrame.bind(window):null;
var origCAF=window.cancelAnimationFrame?window.cancelAnimationFrame.bind(window):null;
if(origRAF){{
  var nextAt=0;
  var timers=new Map();
  var nextId=1;
  window.requestAnimationFrame=function(cb){{
    var cap=window.__nivoxFpsCap||24;
    var minMs=cap>0?(1000/cap):0;
    var now=performance.now();
    var delay=Math.max(0,nextAt-now);
    var id=nextId++;
    if(delay<=2){{
      var r=origRAF(function(ts){{timers.delete(id);nextAt=ts+minMs;cb(ts);}});
      timers.set(id,{{t:0,h:r}});
    }}else{{
      var tid=setTimeout(function(){{
        var r=origRAF(function(ts){{timers.delete(id);nextAt=ts+minMs;cb(ts);}});
        if(timers.has(id))timers.set(id,{{t:0,h:r}});
      }},delay);
      timers.set(id,{{t:1,h:tid}});
    }}
    return id;
  }};
  window.cancelAnimationFrame=function(id){{
    var e=timers.get(id);
    if(!e)return;
    timers.delete(id);
    if(e.t===1)clearTimeout(e.h);
    else if(origCAF)origCAF(e.h);
  }};
}}
}})();"#,
    );
    let wide = to_wide(js.as_ref());
    // SAFETY: `wide` is NUL-terminated UTF-16; executes before page scripts parse.
    unsafe { webview.AddScriptToExecuteOnDocumentCreated(PCWSTR(wide.as_ptr()), None) }
        .context("Install WebView2 DPR/FPS bootstrap")?;
    Ok(())
}

fn format_brightness_script(brightness: f32) -> String {
    let val = sanitize_brightness(brightness);
    format!(
        "(function(){{var d=document.documentElement;if(!d)return;var cur=(d.style.filter||'').replace(/\\bbrightness\\([^)]*\\)/g,'').replace(/\\s+/g,' ').trim();var b={val:.3};d.style.filter=Math.abs(b-1.0)<=0.001?cur:((cur?cur+' ':'')+'brightness('+b.toFixed(3)+')');}})();"
    )
}

fn install_navigation_completed(
    webview: &ICoreWebView2,
    nav_ready: Rc<Cell<bool>>,
    props: Vec<(String, serde_json::Value)>,
    desired_brightness: Rc<Cell<f32>>,
    applied_brightness: Rc<Cell<f32>>,
) -> Result<()> {
    let completed = NavigationCompletedEventHandler::create(Box::new(move |wv, args| {
        let ok = args
            .and_then(|a| {
                let mut success = BOOL(0);
                // SAFETY: Valid COM call on NavigationCompletedEventArgs.
                unsafe { a.IsSuccess(&mut success) }.ok()?;
                Some(success.as_bool())
            })
            .unwrap_or(false);
        if !ok {
            return Ok(());
        }
        let Some(wv) = wv else {
            return Ok(());
        };
        let mut init_js = String::from(
            r#"(function(){
if(!window.__nivoxMouse){
  window.__nivoxMouse=function(px,py,down,up){
    var bw=(window.__nivoxBounds&&window.__nivoxBounds[0])||(window.innerWidth||1920);
    var bh=(window.__nivoxBounds&&window.__nivoxBounds[1])||(window.innerHeight||1080);
    var x=px*((window.innerWidth||bw)/bw);
    var y=py*((window.innerHeight||bh)/bh);
    var target=document.elementFromPoint(x,y)||document.body||document;
    var base={clientX:x,clientY:y,bubbles:true,cancelable:true,view:window};
    try{
      var pm=new PointerEvent('pointermove',Object.assign({pointerId:1,pointerType:'mouse',isPrimary:true},base));
      document.dispatchEvent(pm);
      if(target&&target!==document)target.dispatchEvent(pm);
    }catch(_){}
    var mm=new MouseEvent('mousemove',base);
    document.dispatchEvent(mm);
    if(target&&target!==document)target.dispatchEvent(mm);
    if(down){
      var md=new MouseEvent('mousedown',Object.assign({button:0,buttons:1},base));
      document.dispatchEvent(md);
      if(target&&target!==document)target.dispatchEvent(md);
    }
    if(up){
      var mu=new MouseEvent('mouseup',Object.assign({button:0,buttons:0},base));
      document.dispatchEvent(mu);
      if(target&&target!==document)target.dispatchEvent(mu);
    }
  };
}
"#,
        );
        if !props.is_empty() {
            init_js.push_str("if(typeof window.livelyPropertyListener==='function'){");
            for (k, v) in &props {
                if let (Ok(kj), Ok(vj)) = (serde_json::to_string(k), serde_json::to_string(v)) {
                    init_js.push_str("try{window.livelyPropertyListener(");
                    init_js.push_str(&kj);
                    init_js.push(',');
                    init_js.push_str(&vj);
                    init_js.push_str(");}catch(_){}");
                }
            }
            init_js.push('}');
        }
        init_js.push_str("})();");
        let brightness = sanitize_brightness(desired_brightness.get());
        if (brightness - 1.0).abs() > 0.001 {
            init_js.push_str(&format_brightness_script(brightness));
        }
        applied_brightness.set(brightness);
        let wide = to_wide(init_js.as_ref());
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let _ = unsafe { wv.ExecuteScript(PCWSTR(wide.as_ptr()), None) };
        nav_ready.set(true);
        Ok(())
    }));
    // SAFETY: Registers NavigationCompleted callback on WebView2.
    unsafe { webview.add_NavigationCompleted(&completed, std::ptr::null_mut()) }
        .context("Install WebView2 NavigationCompleted handler")?;
    Ok(())
}

fn is_allowed_uri(uri: &str) -> bool {
    let lower = uri.trim().to_ascii_lowercase();
    lower.starts_with("https://nivox.local/")
        || lower == "https://nivox.local"
        || lower == "about:blank"
        || lower.starts_with("data:")
        || lower.starts_with("blob:")
}

fn desktop_background_is_target(pt: POINT, wallpaper_hwnd: HWND) -> bool {
    // SAFETY: Read-only foreground and hit-test window class checks.
    unsafe {
        let fg = GetForegroundWindow();
        if !is_desktop_class(fg) {
            return false;
        }
        let hit = WindowFromPoint(pt);
        if hit.0.is_null() {
            return false;
        }
        if hit == wallpaper_hwnd {
            return true;
        }
        let root = GetAncestor(hit, GA_ROOT);
        is_desktop_class(hit) || is_desktop_class(root)
    }
}

unsafe fn is_desktop_class(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let mut buf = [0u16; 64];
    // SAFETY: Caller passes valid or null HWND handled above; `buf` is stack-allocated.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    if len == 0 {
        return false;
    }
    matches!(
        String::from_utf16_lossy(&buf[..len]).as_str(),
        "Progman" | "WorkerW" | "SHELLDLL_DefView" | "SysListView32"
    )
}

fn pump_until<T>(rx: &mpsc::Receiver<T>, timeout: Duration) -> Result<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(val) = rx.try_recv() {
            return Ok(val);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("Operation timed out");
        }
        let mut msg = MSG::default();
        // SAFETY: Pumps thread messages while waiting for async COM callback completion.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
                if let Ok(val) = rx.try_recv() {
                    return Ok(val);
                }
            }
            let wait_ms = u32::try_from(remaining.as_millis()).unwrap_or(100).min(25);
            MsgWaitForMultipleObjectsEx(None, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
    }
}

fn encode_uri_segment(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => {
                use std::fmt::Write;
                let _ = write!(&mut out, "%{byte:02X}");
            }
        }
    }
    out
}

fn to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_uri_policy_blocks_external_and_file_urls() {
        assert!(is_allowed_uri("https://nivox.local/index.html"));
        assert!(is_allowed_uri("https://nivox.local/sub/asset.png?x=1"));
        assert!(is_allowed_uri("about:blank"));
        assert!(is_allowed_uri("data:image/png;base64,AAA"));
        assert!(is_allowed_uri("blob:https://nivox.local/123"));
        assert!(!is_allowed_uri("file:///C:/Windows/win.ini"));
        assert!(!is_allowed_uri("https://example.com/"));
        assert!(!is_allowed_uri("http://nivox.local/index.html"));
        assert!(!is_allowed_uri("javascript:alert(1)"));
    }

    #[test]
    fn uri_segment_percent_encodes_spaces_and_specials() {
        assert_eq!(encode_uri_segment("index.html"), "index.html");
        assert_eq!(
            encode_uri_segment("sleepy cat #1.html"),
            "sleepy%20cat%20%231.html"
        );
    }

    #[test]
    fn brightness_script_formats_safe_clamped_filter() {
        let low = format_brightness_script(0.0);
        assert!(low.contains("0.100"));
        let high = format_brightness_script(f32::INFINITY);
        assert!(high.contains("1.000"));
        let max_v = format_brightness_script(9.0);
        assert!(max_v.contains("2.000"));
        let mid = format_brightness_script(0.65);
        assert!(mid.contains("0.650"));
        assert!(mid.contains("d.style.filter="));
    }
}
