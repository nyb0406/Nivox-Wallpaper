use std::{
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use nivox_shared::{Config, Scaling, Wallpaper, sanitize_brightness};
use windows::{
    Win32::{
        Foundation::{E_POINTER, HMODULE, HWND, RECT, RPC_E_CHANGED_MODE, S_FALSE, S_OK},
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN,
                D3D_DRIVER_TYPE_WARP, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, Fxc::D3DCompile,
                ID3DBlob,
            },
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
        Media::MediaFoundation::*,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::Shell::UrlCreateFromPathW,
    },
    core::{BSTR, Interface, PCSTR, PCWSTR, PWSTR, implement, s},
};

use crate::governor;

const OCCLUSION_POLL_INTERVAL: Duration = Duration::from_millis(300);
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);
const EVENT_LOADED_DATA: u32 = 1 << 0;
const EVENT_CAN_PLAY: u32 = 1 << 1;
const EVENT_FIRST_FRAME_READY: u32 = 1 << 2;

static MF_STARTED: std::sync::OnceLock<std::result::Result<(), String>> =
    std::sync::OnceLock::new();

pub struct MediaRuntime {
    com_initialized: bool,
}

impl MediaRuntime {
    pub fn ensure_started() -> Result<()> {
        let res = MF_STARTED.get_or_init(|| {
            // SAFETY: Initializes Media Foundation once per process; never shut down underneath live workers.
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| format!("{e}"))
        });
        match res {
            Ok(()) => Ok(()),
            Err(err) => bail!("Media Foundation startup failed: {err}"),
        }
    }

    pub fn start() -> Result<Self> {
        // SAFETY: Called on the worker/render thread before creating Media Foundation objects.
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let com_initialized = if hr == S_OK || hr == S_FALSE {
                true
            } else if hr == RPC_E_CHANGED_MODE {
                // Keep running when the caller thread already initialized COM as STA.
                false
            } else {
                hr.ok()?;
                true
            };
            if let Err(error) = Self::ensure_started() {
                if com_initialized {
                    CoUninitialize();
                }
                return Err(error);
            }
            Ok(Self { com_initialized })
        }
    }
}

impl Drop for MediaRuntime {
    fn drop(&mut self) {
        // SAFETY: Only balance this thread's COM apartment; never call global MFShutdown()
        // while other threads or subsequent wallpapers may still hold/create MF objects.
        unsafe {
            if self.com_initialized {
                CoUninitialize();
            }
        }
    }
}

#[derive(Default)]
struct EngineState {
    error: AtomicU32,
    error_kind: AtomicU32,
    events: AtomicU32,
}

#[implement(IMFMediaEngineNotify)]
struct Notify(Arc<EngineState>);

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, error: u32) -> windows::core::Result<()> {
        if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
            self.0.error_kind.store(param1 as u32, Ordering::Release);
            self.0.error.store(error.max(1), Ordering::Release);
        } else if event == MF_MEDIA_ENGINE_EVENT_LOADEDDATA.0 as u32 {
            self.0.events.fetch_or(EVENT_LOADED_DATA, Ordering::AcqRel);
        } else if event == MF_MEDIA_ENGINE_EVENT_CANPLAY.0 as u32 {
            self.0.events.fetch_or(EVENT_CAN_PLAY, Ordering::AcqRel);
        } else if event == MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY.0 as u32 {
            self.0
                .events
                .fetch_or(EVENT_FIRST_FRAME_READY, Ordering::AcqRel);
        }
        Ok(())
    }
}

fn is_non_gpu_media_error(code: u32) -> bool {
    matches!(code, 0xC00D_5212 | 0xC00D_36C4 | 0xC00D_36B4 | 0x8004_0154)
}

fn format_mf_error(code: u32, kind: u32) -> String {
    match code {
        0xC00D_5212 => "Windows Media Foundation is missing a decoder for this video (0xC00D5212). Install the required video codec extension (such as HEVC, VP9, or AV1 from the Microsoft Store) or the Windows Media Feature Pack.".into(),
        0xC00D_36C4 => "This video container or file format is unsupported or the file is damaged (0xC00D36C4).".into(),
        0xC00D_36B4 => "The video stream format is invalid or unsupported by the available decoder (0xC00D36B4).".into(),
        0x8004_0154 => "A required Windows Media Foundation codec or component is not registered (0x80040154). Install the Windows Media Feature Pack or required codec extension.".into(),
        _ if kind == MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED.0 as u32 => format!(
            "Windows Media Foundation cannot decode this video format (0x{code:08X}). Install the required codec extension (HEVC, VP9, or AV1) or the Windows Media Feature Pack."
        ),
        _ if kind == MF_MEDIA_ENGINE_ERR_DECODE.0 as u32 => format!(
            "Windows Media Foundation failed while decoding this video (0x{code:08X}). The file may be damaged or require a missing codec."
        ),
        _ => format!(
            "Windows Media Foundation could not play this file (0x{code:08X}). Check the file and its codec."
        ),
    }
}

unsafe fn try_d3d11_device(
    adapter: Option<&IDXGIAdapter>,
    driver: D3D_DRIVER_TYPE,
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> Option<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    // SAFETY: Caller ensures COM/D3D11 state is valid; output options receive COM interfaces.
    unsafe {
        D3D11CreateDevice(
            adapter,
            driver,
            HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .ok()?;
    }
    Some((device?, context?))
}

unsafe fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext, bool)> {
    let bgra_video = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let bgra_only = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    if let Some((dev, ctx)) =
        unsafe { try_d3d11_device(None, D3D_DRIVER_TYPE_HARDWARE, bgra_video) }
    {
        return Ok((dev, ctx, false));
    }
    if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
        let mut adapters = Vec::new();
        let mut index = 0;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
            index += 1;
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            if let Ok(base) = adapter.cast::<IDXGIAdapter>() {
                adapters.push(base);
            }
        }
        for flags in [bgra_video, bgra_only] {
            for adapter in &adapters {
                if let Some((dev, ctx)) =
                    unsafe { try_d3d11_device(Some(adapter), D3D_DRIVER_TYPE_UNKNOWN, flags) }
                {
                    return Ok((dev, ctx, false));
                }
            }
        }
    }
    if let Some((dev, ctx)) = unsafe { try_d3d11_device(None, D3D_DRIVER_TYPE_HARDWARE, bgra_only) }
    {
        return Ok((dev, ctx, false));
    }
    if let Some((dev, ctx)) = unsafe { try_d3d11_device(None, D3D_DRIVER_TYPE_WARP, bgra_video) } {
        return Ok((dev, ctx, true));
    }
    if let Some((dev, ctx)) = unsafe { try_d3d11_device(None, D3D_DRIVER_TYPE_WARP, bgra_only) } {
        return Ok((dev, ctx, true));
    }
    bail!(
        "Create Media Foundation Direct3D 11 device: no compatible hardware or WARP adapter found"
    )
}

unsafe fn create_warp_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext, bool)> {
    let (dev, ctx) =
        unsafe { try_d3d11_device(None, D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT) }
            .context("Create WARP Direct3D 11 device for software video decode")?;
    Ok((dev, ctx, true))
}

struct Source {
    engine: IMFMediaEngine,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    state: Arc<EngineState>,
    is_warp: bool,
}

impl Source {
    fn new(path: &Path, muted: bool, volume: u8, looping: bool) -> Result<Self> {
        Self::new_with_mode(path, muted, volume, looping, false)
    }

    fn new_with_mode(
        path: &Path,
        muted: bool,
        volume: u8,
        looping: bool,
        force_warp: bool,
    ) -> Result<Self> {
        MediaRuntime::ensure_started()?;
        // SAFETY: COM/MF, output pointers, and the DXGI device reference stay live for the call.
        unsafe {
            let (device, context, is_warp) = if force_warp {
                create_warp_d3d11_device()?
            } else {
                create_d3d11_device()?
            };
            if let Ok(dxgi1) = device.cast::<IDXGIDevice1>() {
                let _ = dxgi1.SetMaximumFrameLatency(1);
            }
            let lock: ID3D11Multithread = device.cast()?;
            let _ = lock.SetMultithreadProtected(true);
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("Missing DXGI device manager")?;
            manager.ResetDevice(&device, token)?;
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 4)?;
            let attributes = attributes.context("Missing Media Foundation attributes")?;
            let state = Arc::new(EngineState::default());
            let notify: IMFMediaEngineNotify = Notify(state.clone()).into();
            attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            attributes.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)?;
            attributes.SetUINT32(
                &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
                DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
            )?;
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            let engine = factory.CreateInstance(0, &attributes)?;
            let source = Self {
                engine,
                device,
                context,
                state,
                is_warp,
            };
            source.engine.SetMuted(muted)?;
            source.engine.SetVolume(f64::from(volume) / 100.0)?;
            source.engine.SetLoop(looping)?;
            source.engine.SetSource(&file_url(path)?)?;
            source.engine.Play()?;
            Ok(source)
        }
    }

    fn open_ready(
        path: &Path,
        muted: bool,
        volume: u8,
        looping: bool,
        timeout: Duration,
    ) -> Result<(Self, i64)> {
        let primary = match Self::new(path, muted, volume, looping) {
            Ok(source) => {
                let is_warp = source.is_warp;
                match source.wait_first_frame(timeout) {
                    Ok(ts) => Ok((source, ts)),
                    Err((err, retry_warp)) => Err((err, retry_warp && !is_warp)),
                }
            }
            Err(err) => Err((err, true)),
        };
        match primary {
            Ok(ready) => Ok(ready),
            Err((err, false)) => Err(err),
            Err((first_err, true)) => {
                let warp = Self::new_with_mode(path, muted, volume, looping, true)
                    .map_err(|_| first_err)?;
                match warp.wait_first_frame(timeout) {
                    Ok(ts) => Ok((warp, ts)),
                    Err((err, _)) => Err(err),
                }
            }
        }
    }

    fn wait_first_frame(
        &self,
        timeout: Duration,
    ) -> std::result::Result<i64, (anyhow::Error, bool)> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some((code, kind)) = self.error_info() {
                let retry_warp = !is_non_gpu_media_error(code);
                return Err((anyhow::anyhow!(format_mf_error(code, kind)), retry_warp));
            }
            match self.tick() {
                Ok(Some(ts)) => return Ok(ts),
                Ok(None) => {}
                Err(err) => {
                    let retry_warp = self
                        .error_info()
                        .is_none_or(|(code, _)| !is_non_gpu_media_error(code));
                    return Err((err, retry_warp));
                }
            }
            if Instant::now() >= deadline {
                let events = self.state.events.load(Ordering::Acquire);
                let detail = if events == 0 {
                    format!(
                        "Timed out waiting for the first video frame ({}s; media did not finish loading).",
                        timeout.as_secs()
                    )
                } else {
                    format!(
                        "Timed out waiting for the first video frame ({}s).",
                        timeout.as_secs()
                    )
                };
                return Err((anyhow::anyhow!(detail), false));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn error_info(&self) -> Option<(u32, u32)> {
        let code = self.state.error.load(Ordering::Acquire);
        (code != 0).then(|| (code, self.state.error_kind.load(Ordering::Acquire)))
    }

    fn check(&self) -> Result<()> {
        if let Some((code, kind)) = self.error_info() {
            bail!("{}", format_mf_error(code, kind));
        }
        Ok(())
    }

    fn dimensions(&self) -> Result<(u32, u32)> {
        let (mut w, mut h) = (0, 0);
        // SAFETY: Both output fields are writable for this call.
        unsafe {
            self.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h))?;
        }
        if w == 0 || h == 0 {
            bail!("The file does not contain usable video.");
        }
        Ok((w, h))
    }

    fn tick(&self) -> Result<Option<i64>> {
        self.check()?;
        // SAFETY: The engine is live; S_FALSE means there is no new frame.
        let mut timestamp = 0;
        let status = unsafe {
            (Interface::vtable(&self.engine).OnVideoStreamTick)(
                Interface::as_raw(&self.engine),
                &mut timestamp,
            )
        };
        status.ok()?;
        Ok((status.0 == 0).then_some(timestamp))
    }

    fn transfer(
        &self,
        texture: &ID3D11Texture2D,
        src: &MFVideoNormalizedRect,
        dst: &RECT,
    ) -> Result<()> {
        // SAFETY: Rectangles and texture match the engine target.
        unsafe {
            self.engine.TransferVideoFrame(
                texture,
                Some(src),
                dst,
                Some(&MFARGB {
                    rgbAlpha: 255,
                    ..Default::default()
                }),
            )?;
        }
        Ok(())
    }
}

pub(crate) fn file_url_wide(path: &Path) -> Result<Vec<u16>> {
    let clean = nivox_shared::regular_path(path);
    let wide: Vec<u16> = clean.as_os_str().encode_wide().collect();
    if wide.len() >= 259 {
        bail!(
            "The video path is too long for Windows Media Foundation ({} characters). \
             Move the file to a shorter folder path.",
            wide.len()
        );
    }
    let mut terminated = Vec::with_capacity(wide.len() + 1);
    terminated.extend_from_slice(&wide);
    terminated.push(0);

    let mut url = vec![0u16; terminated.len().saturating_mul(9).saturating_add(64)];
    let mut len = url.len() as u32;
    // SAFETY: The input is null-terminated and the UTF-16 output buffer is writable.
    let first = unsafe {
        UrlCreateFromPathW(
            PCWSTR(terminated.as_ptr()),
            PWSTR(url.as_mut_ptr()),
            &mut len,
            0,
        )
    };
    if let Err(err) = first {
        if err.code() == E_POINTER {
            let needed = (len as usize)
                .max(url.len().saturating_mul(2))
                .saturating_add(64);
            url.resize(needed, 0);
            len = url.len() as u32;
            // SAFETY: Resized output buffer is writable for the retry.
            unsafe {
                UrlCreateFromPathW(
                    PCWSTR(terminated.as_ptr()),
                    PWSTR(url.as_mut_ptr()),
                    &mut len,
                    0,
                )?;
            }
        } else {
            return Err(err.into());
        }
    }
    let end = url.iter().position(|&ch| ch == 0).unwrap_or(url.len());
    url.truncate(end);
    url.push(0);
    Ok(url)
}

pub(crate) fn file_url(path: &Path) -> Result<BSTR> {
    let url = file_url_wide(path)?;
    Ok(BSTR::from_wide(&url[..url.len().saturating_sub(1)]))
}

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: This is the last owner; no engine calls follow Shutdown.
        let _ = unsafe { self.engine.Shutdown() };
    }
}

fn swapchain_dimensions(target_w: u32, target_h: u32, vid_w: u32, vid_h: u32) -> (u32, u32) {
    let tw = target_w.max(2);
    let th = target_h.max(2);
    let mut scale = (f64::from(vid_w) / f64::from(tw))
        .max(f64::from(vid_h) / f64::from(th))
        .min(1.0);
    let mut sw = ((f64::from(tw) * scale).round() as u32).clamp(2, tw);
    let mut sh = ((f64::from(th) * scale).round() as u32).clamp(2, th);
    if dedicated_vram_mb().is_some_and(|mb| mb < 2048) {
        let pixels = u64::from(sw) * u64::from(sh);
        const LITE_MAX_PIXELS: u64 = 1920 * 1080;
        if pixels > LITE_MAX_PIXELS {
            scale *= (LITE_MAX_PIXELS as f64 / pixels as f64).sqrt();
            sw = ((f64::from(tw) * scale).round() as u32).clamp(2, tw);
            sh = ((f64::from(th) * scale).round() as u32).clamp(2, th);
        }
    }
    ((sw & !1).max(2), (sh & !1).max(2))
}

const VIDEO_QUAD_HLSL: &str = r#"
cbuffer Params : register(b0) {
    float4 uv_rect;
    float4 brightness_pad;
};
struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};
VSOut vs_main(uint id : SV_VertexID) {
    float2 quad[4] = {
        float2(-1.0,  1.0),
        float2( 1.0,  1.0),
        float2(-1.0, -1.0),
        float2( 1.0, -1.0)
    };
    float2 uv[4] = {
        float2(uv_rect.x, uv_rect.y),
        float2(uv_rect.z, uv_rect.y),
        float2(uv_rect.x, uv_rect.w),
        float2(uv_rect.z, uv_rect.w)
    };
    VSOut o;
    o.pos = float4(quad[id], 0.0, 1.0);
    o.uv = uv[id];
    return o;
}
Texture2D tex0 : register(t0);
SamplerState samp0 : register(s0);
float4 ps_main(VSOut i) : SV_Target {
    float3 rgb = saturate(tex0.Sample(samp0, i.uv).rgb * brightness_pad.x);
    return float4(rgb, 1.0);
}
"#;

fn compile_quad_shader(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut blob = None;
    let mut err_blob = None;
    // SAFETY: `VIDEO_QUAD_HLSL` is static valid ASCII HLSL; output blobs are COM-managed.
    let hr = unsafe {
        D3DCompile(
            VIDEO_QUAD_HLSL.as_ptr().cast(),
            VIDEO_QUAD_HLSL.len(),
            s!("nivox_video_quad.hlsl"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut blob,
            Some(&mut err_blob),
        )
    };
    if let Err(err) = hr {
        let detail = err_blob
            .map(|b| unsafe {
                let ptr = b.GetBufferPointer().cast::<u8>();
                let len = b.GetBufferSize();
                String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
            })
            .unwrap_or_default();
        bail!("D3DCompile quad shader failed: {err} {detail}");
    }
    blob.context("D3DCompile returned null shader blob")
}

struct QuadBlitter {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    native_size: (u32, u32),
    native_tex: Option<ID3D11Texture2D>,
    native_srv: Option<ID3D11ShaderResourceView>,
}

impl QuadBlitter {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let vs_blob = compile_quad_shader(s!("vs_main"), s!("vs_4_0"))?;
        let ps_blob = compile_quad_shader(s!("ps_main"), s!("ps_4_0"))?;
        // SAFETY: Compiled bytecode blobs remain valid across shader creation.
        unsafe {
            let vs_bytes = std::slice::from_raw_parts(
                vs_blob.GetBufferPointer().cast::<u8>(),
                vs_blob.GetBufferSize(),
            );
            let ps_bytes = std::slice::from_raw_parts(
                ps_blob.GetBufferPointer().cast::<u8>(),
                ps_blob.GetBufferSize(),
            );
            let mut vs = None;
            device.CreateVertexShader(vs_bytes, None, Some(&mut vs))?;
            let vs = vs.context("Missing quad vertex shader")?;

            let mut ps = None;
            device.CreatePixelShader(ps_bytes, None, Some(&mut ps))?;
            let ps = ps.context("Missing quad pixel shader")?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: 32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let initial = [0.0f32, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0];
            let init_data = D3D11_SUBRESOURCE_DATA {
                pSysMem: initial.as_ptr().cast(),
                ..Default::default()
            };
            let mut cb = None;
            device.CreateBuffer(&cb_desc, Some(&init_data), Some(&mut cb))?;
            let cb = cb.context("Missing quad constant buffer")?;

            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            device.CreateSamplerState(&samp_desc, Some(&mut sampler))?;
            let sampler = sampler.context("Missing quad sampler")?;

            Ok(Self {
                vs,
                ps,
                cb,
                sampler,
                native_size: (0, 0),
                native_tex: None,
                native_srv: None,
            })
        }
    }

    fn ensure_native(
        &mut self,
        device: &ID3D11Device,
        w: u32,
        h: u32,
    ) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
        let size = (w.max(1), h.max(1));
        if self.native_size == size
            && let (Some(tex), Some(srv)) = (&self.native_tex, &self.native_srv)
        {
            return Ok((tex.clone(), srv.clone()));
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            ..Default::default()
        };
        // SAFETY: Valid D3D11 texture & SRV creation on live device.
        unsafe {
            let mut tex = None;
            device.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let tex = tex.context("Missing native video texture")?;
            let mut srv = None;
            device.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
            let srv = srv.context("Missing native video SRV")?;
            self.native_size = size;
            self.native_tex = Some(tex.clone());
            self.native_srv = Some(srv.clone());
            Ok((tex, srv))
        }
    }

    fn draw_quad(
        &self,
        context: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        srv: &ID3D11ShaderResourceView,
        dst: RECT,
        src: MFVideoNormalizedRect,
        brightness: f32,
    ) {
        let viewport = D3D11_VIEWPORT {
            TopLeftX: dst.left as f32,
            TopLeftY: dst.top as f32,
            Width: (dst.right - dst.left).max(1) as f32,
            Height: (dst.bottom - dst.top).max(1) as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let params = [
            src.left,
            src.top,
            src.right,
            src.bottom,
            sanitize_brightness(brightness),
            0.0,
            0.0,
            0.0,
        ];
        // SAFETY: All pipeline resources belong to `context`'s device and stay bound only for `Draw`.
        unsafe {
            context.UpdateSubresource(&self.cb, 0, None, params.as_ptr().cast(), 0, 0);
            context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            context.RSSetViewports(Some(&[viewport]));
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            context.VSSetShader(&self.vs, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            context.PSSetShader(&self.ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.Draw(4, 0);
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);
        }
    }
}

pub struct DesktopVideo {
    hwnd: HWND,
    source: Source,
    blitter: QuadBlitter,
    swapchain: IDXGISwapChain1,
    target_width: u32,
    target_height: u32,
    video_size: (u32, u32),
    last_timestamp: Option<i64>,
    sound: (bool, u8),
    scaling: Option<Scaling>,
    last_brightness: f32,
    audio_output: bool,
    paused: bool,
    occluded_paused: bool,
    occlusion_check: (Instant, bool),
    occluded_logged: bool,
    rtvs: [Option<(usize, ID3D11RenderTargetView)>; 2],
}

impl DesktopVideo {
    pub fn new(
        hwnd: HWND,
        width: u32,
        height: u32,
        item: &Wallpaper,
        playback_path: &Path,
        config: &Config,
        audio_output: bool,
    ) -> Result<Self> {
        let sound = (true, config.volume);
        item.path.as_deref().context("Video has no file path")?;
        let (source, first_ts) =
            Source::open_ready(playback_path, sound.0, sound.1, true, FIRST_FRAME_TIMEOUT)?;
        let blitter = QuadBlitter::new(&source.device)?;
        let video_size = source.dimensions()?;
        let (sc_w, sc_h) = swapchain_dimensions(width, height, video_size.0, video_size.1);
        // SAFETY: The device and window outlive the swapchain.
        let swapchain = unsafe {
            let dxgi: IDXGIDevice = source.device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            factory.CreateSwapChainForHwnd(
                &source.device,
                hwnd,
                &DXGI_SWAP_CHAIN_DESC1 {
                    Width: sc_w,
                    Height: sc_h,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    ..Default::default()
                },
                None,
                None,
            )?
        };
        let brightness = sanitize_brightness(config.brightness);
        let mut video = Self {
            hwnd,
            source,
            blitter,
            swapchain,
            target_width: sc_w,
            target_height: sc_h,
            video_size,
            last_timestamp: None,
            sound,
            scaling: None,
            last_brightness: brightness,
            audio_output,
            paused: false,
            occluded_paused: false,
            occlusion_check: (Instant::now() - OCCLUSION_POLL_INTERVAL, false),
            occluded_logged: false,
            rtvs: [None, None],
        };
        video.present_frame(first_ts, config.scaling, true, brightness)?;
        Ok(video)
    }

    /// Pause or resume the underlying media engine (frees decode/GPU work).
    pub fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        // SAFETY: The engine is live on this thread.
        unsafe {
            if paused {
                let _ = self.source.engine.Pause();
                self.occluded_paused = false;
            } else if !self.occluded_paused {
                let _ = self.source.engine.Play();
            }
        }
    }

    // Re-present the next frame blocking (used after ShowWindow).
    pub fn invalidate_frame(&mut self) {
        self.last_timestamp = None;
    }

    fn is_occluded(&mut self) -> bool {
        if self.occlusion_check.0.elapsed() < OCCLUSION_POLL_INTERVAL {
            return self.occlusion_check.1;
        }
        let occluded = governor::is_hwnd_occluded(self.hwnd);
        self.occlusion_check = (Instant::now(), occluded);
        occluded
    }

    fn rtv_for(&mut self, texture: &ID3D11Texture2D) -> Result<ID3D11RenderTargetView> {
        let key = Interface::as_raw(texture) as usize;
        for slot in self.rtvs.iter().flatten() {
            if slot.0 == key {
                return Ok(slot.1.clone());
            }
        }
        let mut view = None;
        // SAFETY: `texture` is a valid backbuffer from this swapchain's D3D11 device.
        unsafe {
            self.source
                .device
                .CreateRenderTargetView(texture, None, Some(&mut view))?;
        }
        let view = view.context("Missing video render target")?;
        if self.rtvs[0].is_none() {
            self.rtvs[0] = Some((key, view.clone()));
        } else {
            self.rtvs[1] = Some((key, view.clone()));
        }
        Ok(view)
    }

    fn present_frame(
        &mut self,
        timestamp: i64,
        scaling: Scaling,
        blocking: bool,
        brightness: f32,
    ) -> Result<()> {
        let (w, h) = self.source.dimensions().unwrap_or(self.video_size);
        self.video_size = (w, h);
        let (src, dst) = rectangles(w, h, self.target_width, self.target_height, scaling);
        let (native_tex, native_srv) = self.blitter.ensure_native(&self.source.device, w, h)?;
        let src_full = MFVideoNormalizedRect {
            left: 0.0,
            top: 0.0,
            right: 1.0,
            bottom: 1.0,
        };
        let dst_native = RECT {
            left: 0,
            top: 0,
            right: w as i32,
            bottom: h as i32,
        };
        self.source.transfer(&native_tex, &src_full, &dst_native)?;
        self.present_srv(
            timestamp,
            scaling,
            blocking,
            brightness,
            &native_srv,
            dst,
            src,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn present_srv(
        &mut self,
        timestamp: i64,
        scaling: Scaling,
        blocking: bool,
        brightness: f32,
        native_srv: &ID3D11ShaderResourceView,
        dst: RECT,
        src: MFVideoNormalizedRect,
    ) -> Result<()> {
        // SAFETY: The back buffer drops before resize or teardown.
        unsafe {
            let texture: ID3D11Texture2D = self.swapchain.GetBuffer(0)?;
            let view = self.rtv_for(&texture)?;
            if dst.left != 0
                || dst.top != 0
                || dst.right != self.target_width as i32
                || dst.bottom != self.target_height as i32
            {
                self.source
                    .context
                    .ClearRenderTargetView(&view, &[0.0, 0.0, 0.0, 1.0]);
            }
            self.blitter.draw_quad(
                &self.source.context,
                &view,
                native_srv,
                dst,
                src,
                brightness,
            );
            let flags = if blocking {
                DXGI_PRESENT(0)
            } else {
                DXGI_PRESENT_DO_NOT_WAIT
            };
            let presented = self.swapchain.Present(1, flags);
            if presented == DXGI_ERROR_WAS_STILL_DRAWING {
                return Ok(());
            }
            if presented.0 == 0x087A_0001 {
                // Keep last_timestamp unset so DXGI_STATUS_OCCLUDED retries next tick.
                if !self.occluded_logged {
                    self.occluded_logged = true;
                    nivox_shared::append_log(
                        "daemon.log",
                        "WARN",
                        "Video swapchain returned DXGI_STATUS_OCCLUDED; retrying presentation",
                    );
                }
                return Ok(());
            }
            presented.ok()?;
        }
        self.occluded_logged = false;
        self.last_timestamp = Some(timestamp);
        self.scaling = Some(scaling);
        self.last_brightness = brightness;
        Ok(())
    }

    pub fn draw(&mut self, config: &Config) -> Result<()> {
        if self.paused {
            return Ok(());
        }
        let sound = (config.muted || !self.audio_output, config.volume);
        if self.sound != sound {
            // SAFETY: The engine is live on this thread.
            unsafe {
                self.source.engine.SetMuted(sound.0)?;
                self.source.engine.SetVolume(f64::from(sound.1) / 100.0)?;
            }
            self.sound = sound;
        }
        if self.is_occluded() {
            if sound.0 {
                if !self.occluded_paused {
                    // SAFETY: The engine is live on this thread.
                    let _ = unsafe { self.source.engine.Pause() };
                    self.occluded_paused = true;
                }
            } else if self.occluded_paused {
                // SAFETY: Unmuted video keeps audio alive while skipping GPU video transfer/present.
                let _ = unsafe { self.source.engine.Play() };
                self.occluded_paused = false;
            }
            return Ok(());
        }
        if self.occluded_paused {
            // SAFETY: The engine is live on this thread.
            let _ = unsafe { self.source.engine.Play() };
            self.occluded_paused = false;
            self.last_timestamp = None;
        }
        let brightness = sanitize_brightness(config.brightness);
        let appearance_changed = (brightness - self.last_brightness).abs() > 0.001
            || self.scaling != Some(config.scaling);
        let Some(timestamp) = self.source.tick()? else {
            if appearance_changed
                && let Some(ts) = self.last_timestamp
                && let Some(srv) = self.blitter.native_srv.clone()
            {
                let (src, dst) = rectangles(
                    self.video_size.0,
                    self.video_size.1,
                    self.target_width,
                    self.target_height,
                    config.scaling,
                );
                return self.present_srv(ts, config.scaling, false, brightness, &srv, dst, src);
            }
            return Ok(());
        };
        if self.last_timestamp == Some(timestamp) && !appearance_changed {
            return Ok(());
        }
        let blocking = self.last_timestamp.is_none();
        self.present_frame(timestamp, config.scaling, blocking, brightness)
    }
}

// First adapter's dedicated VRAM (MiB) for weak-GPU quality tuning.
pub(crate) fn dedicated_vram_mb() -> Option<u64> {
    // SAFETY: DXGI adapter query only; no resources are created.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters(0).ok()?;
        let desc = adapter.GetDesc().ok()?;
        (desc.DedicatedVideoMemory > 0).then_some(desc.DedicatedVideoMemory as u64 / 1048576)
    }
}

fn rectangles(
    w: u32,
    h: u32,
    target_w: u32,
    target_h: u32,
    scaling: Scaling,
) -> (MFVideoNormalizedRect, RECT) {
    let mut src = MFVideoNormalizedRect {
        left: 0.0,
        top: 0.0,
        right: 1.0,
        bottom: 1.0,
    };
    let mut dst = RECT {
        left: 0,
        top: 0,
        right: target_w as i32,
        bottom: target_h as i32,
    };
    let original = w as f32 / h as f32;
    let ratio = target_w as f32 / target_h as f32 / original;
    match scaling {
        Scaling::Fill | Scaling::Span => {
            src.left = (1.0 - ratio.min(1.0)) * 0.5;
            src.right = 1.0 - src.left;
            src.top = (1.0 - ratio.recip().min(1.0)) * 0.5;
            src.bottom = 1.0 - src.top;
        }
        Scaling::Fit => {
            dst.left = (target_w as f32 * (1.0 - ratio.recip().min(1.0)) * 0.5).round() as i32;
            dst.right -= dst.left;
            dst.top = (target_h as f32 * (1.0 - ratio.min(1.0)) * 0.5).round() as i32;
            dst.bottom -= dst.top;
            // Extreme aspect ratios must never produce an empty rectangle.
            dst.right = dst.right.max(dst.left + 1);
            dst.bottom = dst.bottom.max(dst.top + 1);
        }
        Scaling::Stretch => {}
    }
    (src, dst)
}

pub fn thumbnail(path: &Path, output: &Path) -> Result<(u32, u32, Option<f32>)> {
    const THUMB_W: u32 = 640;
    const THUMB_H: u32 = 360;
    let media_engine_result = (|| -> Result<(u32, u32)> {
        let (source, _) = Source::open_ready(path, true, 0, false, FIRST_FRAME_TIMEOUT)?;
        let (w, h) = source.dimensions()?;
        // Skip past dark intro fades on clips >= 3s.
        let dur = unsafe { source.engine.GetDuration() };
        if dur.is_finite() && dur >= 3.0 {
            let seek_to = (dur * 0.15).min(1.5);
            if unsafe { source.engine.SetCurrentTime(seek_to) }.is_ok() {
                let deadline = Instant::now() + Duration::from_millis(2500);
                while Instant::now() < deadline {
                    if let Ok(Some(_)) = source.tick()
                        && unsafe { source.engine.GetCurrentTime() } >= seek_to * 0.5
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
        let width = THUMB_W;
        let height = THUMB_H;
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        // SAFETY: Mapped rows stay within texture bounds and row pitch; unmap before release.
        let pixels = unsafe {
            let mut texture = None;
            source
                .device
                .CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.context("Missing thumbnail texture")?;
            let (src, dst) = rectangles(w, h, width, height, Scaling::Fill);
            source.transfer(&texture, &src, &dst)?;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            source
                .device
                .CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.context("Missing thumbnail staging texture")?;
            source.context.CopyResource(&staging, &texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            source
                .context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            if mapped.pData.is_null() {
                source.context.Unmap(&staging, 0);
                bail!("Thumbnail staging texture returned null data");
            }
            let row_bytes = (width as usize)
                .checked_mul(4)
                .context("Thumbnail row size overflow")?;
            let row_pitch = mapped.RowPitch as usize;
            if row_pitch < row_bytes {
                source.context.Unmap(&staging, 0);
                bail!("Thumbnail staging texture pitch is smaller than row width");
            }
            let total_bytes = row_pitch
                .checked_mul(height as usize)
                .context("Thumbnail buffer size overflow")?;
            let data = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), total_bytes);
            let mut pixels = vec![255u8; row_bytes * height as usize];
            for (src_row, dst_row) in data
                .chunks_exact(row_pitch)
                .zip(pixels.chunks_exact_mut(row_bytes))
            {
                for (bgra, rgba) in src_row[..row_bytes]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    rgba[0] = bgra[2];
                    rgba[1] = bgra[1];
                    rgba[2] = bgra[0];
                }
            }
            source.context.Unmap(&staging, 0);
            pixels
        };
        crate::shader::save_png(output, width, height, &pixels)?;
        Ok((w, h))
    })();
    let (w, h) = match media_engine_result {
        Ok(dims) => dims,
        Err(engine_err) => thumbnail_software_reader(path, output).map_err(|fallback_err| {
            anyhow::anyhow!("{engine_err:#} (software fallback also failed: {fallback_err:#})")
        })?,
    };
    // SAFETY: The URL buffer stays live; this reader only queries metadata.
    let fps = file_url_wide(path).ok().and_then(|url| unsafe {
        MFCreateSourceReaderFromURL(PCWSTR(url.as_ptr()), None)
            .ok()
            .and_then(|reader| {
                reader
                    .GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
                    .ok()
            })
            .and_then(|media_type| media_type.GetUINT64(&MF_MT_FRAME_RATE).ok())
            .filter(|&rate| rate as u32 != 0 && rate >> 32 != 0)
            .map(|rate| (rate >> 32) as f32 / (rate as u32) as f32)
    });
    Ok((w, h, fps))
}

fn thumbnail_software_reader(path: &Path, output: &Path) -> Result<(u32, u32)> {
    let url = file_url_wide(path)?;
    // SAFETY: Encoded file URL stays live; MFSourceReader uses software transforms only.
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.context("Missing source reader attributes")?;
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 0)?;
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(PCWSTR(url.as_ptr()), Some(&attrs))?;
        let out_type = MFCreateMediaType()?;
        out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader.SetCurrentMediaType(
            MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
            None,
            &out_type,
        )?;
        let actual_type =
            reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)?;
        let frame_size = actual_type.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let w = (frame_size >> 32) as u32;
        let h = frame_size as u32;
        if w == 0 || h == 0 {
            bail!("The file does not contain usable video.");
        }
        let mut sample = None;
        for _ in 0..16 {
            let mut flags = 0u32;
            let mut next = None;
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut next),
            )?;
            if let Some(s) = next {
                sample = Some(s);
                break;
            }
            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                break;
            }
        }
        let sample = sample.context("No decoded video sample")?;
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buffer.Lock(&mut ptr, None, Some(&mut len))?;
        let width = 640u32;
        let height = 360u32;
        let (crop, _) = rectangles(w, h, width, height, Scaling::Fill);
        let row_bytes = (w as usize)
            .checked_mul(4)
            .context("Decoded video row size overflow")?;
        let default_stride = i32::try_from(row_bytes).context("Decoded video width too large")?;
        let raw_stride = actual_type
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or(default_stride);
        let bottom_up = raw_stride < 0;
        let src_stride = (raw_stride.unsigned_abs() as usize).max(row_bytes);
        let needed = src_stride
            .checked_mul(h as usize)
            .context("Decoded frame buffer size overflow")?;
        let out_bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .context("Thumbnail buffer size overflow")?;
        let result = (|| {
            if ptr.is_null() || (len as usize) < needed {
                bail!("Decoded frame buffer smaller than expected");
            }
            let raw = std::slice::from_raw_parts(ptr, needed);
            let mut pixels = vec![255u8; out_bytes];
            let x0 = (crop.left * w as f32).clamp(0.0, (w - 1) as f32);
            let y0 = (crop.top * h as f32).clamp(0.0, (h - 1) as f32);
            let x1 = (crop.right * w as f32).clamp(x0 + 1.0, w as f32);
            let y1 = (crop.bottom * h as f32).clamp(y0 + 1.0, h as f32);
            for y in 0..height {
                let sy = ((y0 + ((y as f32 + 0.5) / height as f32) * (y1 - y0)) as usize)
                    .min(h as usize - 1);
                let src_y = if bottom_up { (h as usize - 1) - sy } else { sy };
                let row_start = src_y * src_stride;
                let row = &raw[row_start..row_start + row_bytes];
                for x in 0..width {
                    let sx = ((x0 + ((x as f32 + 0.5) / width as f32) * (x1 - x0)) as usize)
                        .min(w as usize - 1);
                    let src_px = &row[sx * 4..sx * 4 + 4];
                    let dst_idx = ((y * width + x) * 4) as usize;
                    pixels[dst_idx] = src_px[2];
                    pixels[dst_idx + 1] = src_px[1];
                    pixels[dst_idx + 2] = src_px[0];
                }
            }
            crate::shader::save_png(output, width, height, &pixels)?;
            Ok((w, h))
        })();
        let _ = buffer.Unlock();
        result
    }
}

pub(crate) fn validate_proxy_with_runtime(path: &Path, expected: (u32, u32)) -> Result<()> {
    let (source, _) = Source::open_ready(path, true, 0, false, Duration::from_secs(20))?;
    let actual = source.dimensions()?;
    if actual != expected {
        bail!(
            "The encoded proxy is {}x{}, expected {}x{}.",
            actual.0,
            actual.1,
            expected.0,
            expected.1
        );
    }
    Ok(())
}
