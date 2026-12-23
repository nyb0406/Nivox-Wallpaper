use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    fs,
    num::NonZeroIsize,
    path::Path,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use nivox_shared::{
    Config, Kind, Scaling, ShaderScale, Wallpaper, sanitize_brightness,
    shaders::{
        MAX_SHADER_BYTES, VERTEX, VERTEX_HLSL, compile_hlsl, find_precompiled_spirv, read_hlsl,
        uniforms, validate_wgsl_source,
    },
    validate_local_file,
};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, Win32WindowHandle, WindowsDisplayHandle,
};
use wgpu::*;
use windows::Win32::{
    Foundation::{HWND, POINT},
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GetCursorPos, GetWindowLongPtrW, SWP_FRAMECHANGED, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos,
            WS_EX_NOREDIRECTIONBITMAP,
        },
    },
};

use crate::{governor, shell::Bounds};

const OCCLUSION_POLL_INTERVAL: Duration = Duration::from_millis(300);

enum Code {
    Wgsl(String),
    SpirV(Vec<u32>),
    Hlsl(String),
}

impl Code {
    fn read(item: &Wallpaper, allow_passthrough: bool) -> Result<Self> {
        let path = item
            .path
            .as_deref()
            .context("Wallpaper source file is unavailable")?;
        let path = validate_local_file(path, Some(MAX_SHADER_BYTES))?;
        if item.kind == Kind::Wgsl {
            let source = fs::read_to_string(&path).context("Shader file must be valid UTF-8")?;
            validate_wgsl_source(&source)?;
            return Ok(Self::Wgsl(source));
        }
        let source = read_hlsl(&path)?;
        if let Some(words) = find_precompiled_spirv(&path) {
            return Ok(Self::SpirV(words));
        }
        match compile_hlsl(&path) {
            Ok(words) => Ok(Self::SpirV(words)),
            Err(_) if allow_passthrough => {
                // Universal Windows fallback: compile HLSL in-process via built-in d3dcompiler_47.dll
                // when no SPIR-V-capable dxc.exe is present on the user's machine.
                Ok(Self::Hlsl(source))
            }
            Err(dxc_err) => Err(dxc_err),
        }
    }
}

pub(crate) struct Gpu {
    pub(crate) instance: Instance,
    pub(crate) adapter: Adapter,
    pub(crate) device: Device,
    pub(crate) queue: Queue,
}

impl Gpu {
    pub(crate) fn instance() -> Instance {
        // Probe DX12 alone first so Windows never loads unused Vulkan/OpenGL ICDs (~100 MB RAM).
        let make = |backends| {
            let mut desc = InstanceDescriptor::new_without_display_handle();
            desc.backends = backends;
            Instance::new(desc)
        };
        let dx12 = make(Backends::DX12);
        if !pollster::block_on(dx12.enumerate_adapters(Backends::DX12)).is_empty() {
            return dx12;
        }
        make(Backends::VULKAN | Backends::GL)
    }

    pub(crate) fn new(instance: Instance, surface: Option<&Surface<'_>>) -> Result<Self> {
        let adapter = pollster::block_on(instance.request_adapter(&RequestAdapterOptions {
            power_preference: PowerPreference::LowPower,
            compatible_surface: surface,
            ..Default::default()
        }))
        .or_else(|_| {
            pollster::block_on(instance.request_adapter(&RequestAdapterOptions {
                power_preference: PowerPreference::None,
                compatible_surface: surface,
                ..Default::default()
            }))
        })
        .or_else(|_| {
            pollster::block_on(instance.request_adapter(&RequestAdapterOptions {
                power_preference: PowerPreference::None,
                compatible_surface: surface,
                force_fallback_adapter: true,
                ..Default::default()
            }))
        })
        .context("No compatible graphics adapter found")?;
        let required_features = if adapter.features().contains(Features::PASSTHROUGH_SHADERS) {
            Features::PASSTHROUGH_SHADERS
        } else {
            Features::empty()
        };
        let memory_hints = MemoryHints::Manual {
            suballocated_device_memory_block_size: 1024 * 1024..4 * 1024 * 1024,
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&DeviceDescriptor {
            required_features,
            // SAFETY: Passthrough shaders only run validated local HLSL compiled by D3DCompile.
            experimental_features: unsafe { ExperimentalFeatures::enabled() },
            memory_hints: memory_hints.clone(),
            ..Default::default()
        }))
        .or_else(|_| {
            pollster::block_on(adapter.request_device(&DeviceDescriptor {
                required_features,
                required_limits: Limits::downlevel_defaults().using_resolution(adapter.limits()),
                // SAFETY: Passthrough shaders only run validated local HLSL compiled by D3DCompile.
                experimental_features: unsafe { ExperimentalFeatures::enabled() },
                memory_hints,
                ..Default::default()
            }))
        })?;
        Ok(Self {
            instance,
            adapter,
            device,
            queue,
        })
    }
}

pub struct Shader {
    pipeline: RenderPipeline,
    uniforms: Buffer,
    group: BindGroup,
}

impl Shader {
    fn new(gpu: &Gpu, item: &Wallpaper, format: TextureFormat) -> Result<Self> {
        let allow_passthrough = gpu
            .device
            .features()
            .contains(Features::PASSTHROUGH_SHADERS);
        let code = Code::read(item, allow_passthrough)?;
        let d = &gpu.device;
        let errors = d.push_error_scope(ErrorFilter::Validation);
        let (vertex, fragment) = match &code {
            Code::Wgsl(wgsl) => (
                d.create_shader_module(ShaderModuleDescriptor {
                    label: Some("Fullscreen triangle"),
                    source: ShaderSource::Wgsl(VERTEX.into()),
                }),
                d.create_shader_module(ShaderModuleDescriptor {
                    label: Some(&item.title),
                    source: ShaderSource::Wgsl(Cow::Borrowed(wgsl)),
                }),
            ),
            Code::SpirV(words) => (
                d.create_shader_module(ShaderModuleDescriptor {
                    label: Some("Fullscreen triangle"),
                    source: ShaderSource::Wgsl(VERTEX.into()),
                }),
                d.create_shader_module(ShaderModuleDescriptor {
                    label: Some(&item.title),
                    source: ShaderSource::SpirV(Cow::Borrowed(words)),
                }),
            ),
            Code::Hlsl(hlsl) => {
                // SAFETY: Both HLSL shaders have been validated (no null bytes / #include) and
                // match the fixed M7Uniforms cbuffer (b0) and SV_VertexID/TEXCOORD0 signature.
                unsafe {
                    (
                        d.create_shader_module_passthrough(ShaderModuleDescriptorPassthrough {
                            label: Some("Fullscreen triangle HLSL"),
                            entry_points: Cow::Borrowed(&[PassthroughShaderEntryPoint {
                                name: Cow::Borrowed("vs_main"),
                                workgroup_size: (0, 0, 0),
                            }]),
                            hlsl: Some(Cow::Borrowed(VERTEX_HLSL)),
                            ..Default::default()
                        }),
                        d.create_shader_module_passthrough(ShaderModuleDescriptorPassthrough {
                            label: Some(&item.title),
                            entry_points: Cow::Borrowed(&[PassthroughShaderEntryPoint {
                                name: Cow::Borrowed("fs_main"),
                                workgroup_size: (0, 0, 0),
                            }]),
                            hlsl: Some(Cow::Borrowed(hlsl)),
                            ..Default::default()
                        }),
                    )
                }
            }
        };
        let uniforms = d.create_buffer(&BufferDescriptor {
            label: Some("Wallpaper uniforms"),
            size: 80,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let layout = d.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: None,
            entries: &[BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: BufferSize::new(80),
                },
                count: None,
            }],
        });
        let group = d.create_bind_group(&BindGroupDescriptor {
            label: None,
            layout: &layout,
            entries: &[BindGroupEntry {
                binding: 0,
                resource: uniforms.as_entire_binding(),
            }],
        });
        let pipeline_layout = d.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = d.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some(&item.title),
            layout: Some(&pipeline_layout),
            vertex: VertexState {
                module: &vertex,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(FragmentState {
                module: &fragment,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(format.into())],
            }),
            primitive: PrimitiveState::default(),
            depth_stencil: None,
            multisample: MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        if let Some(error) = pollster::block_on(errors.pop()) {
            bail!("{}: {error}", item.title);
        }
        Ok(Self {
            pipeline,
            uniforms,
            group,
        })
    }

    fn draw(&self, gpu: &Gpu, target: &Texture, data: [f32; 20], encoder: &mut CommandEncoder) {
        gpu.queue
            .write_buffer(&self.uniforms, 0, bytemuck::cast_slice(&data));
        let view = target.create_view(&TextureViewDescriptor::default());
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                depth_slice: None,
                ops: Operations {
                    load: LoadOp::Clear(Color::BLACK),
                    store: StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.group, &[]);
        pass.draw(0..3, 0..1);
    }
}

const BRIGHTNESS_BLIT_WGSL: &str = r"
struct Varyings {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}
struct BlitParams {
    brightness: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
}
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_samp: sampler;
@group(0) @binding(2) var<uniform> params: BlitParams;
@vertex fn vs_main(@builtin(vertex_index) index: u32) -> Varyings {
    let uv = vec2f(f32((index << 1u) & 2u), f32(index & 2u));
    return Varyings(vec4f(uv * vec2f(2, -2) + vec2f(-1, 1), 0, 1), uv);
}
@fragment fn fs_main(in: Varyings) -> @location(0) vec4f {
    let c = textureSample(src_tex, src_samp, in.uv);
    let rgb = clamp(c.rgb * params.brightness, vec3f(0.0), vec3f(1.0));
    return vec4f(rgb, 1.0);
}
";

struct BrightnessPass {
    pipeline: RenderPipeline,
    bind_group_layout: BindGroupLayout,
    sampler: Sampler,
    uniforms: Buffer,
    offscreen: Texture,
    offscreen_view: TextureView,
    bind_group: BindGroup,
    width: u32,
    height: u32,
    format: TextureFormat,
}

impl BrightnessPass {
    fn new(gpu: &Gpu, width: u32, height: u32, format: TextureFormat) -> Self {
        let d = &gpu.device;
        let module = d.create_shader_module(ShaderModuleDescriptor {
            label: Some("Shader brightness blit"),
            source: ShaderSource::Wgsl(BRIGHTNESS_BLIT_WGSL.into()),
        });
        let bind_group_layout = d.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture {
                        sample_type: TextureSampleType::Float { filterable: true },
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Sampler(SamplerBindingType::Filtering),
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Buffer {
                        ty: BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: BufferSize::new(16),
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = d.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = d.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("Shader brightness pipeline"),
            layout: Some(&pipeline_layout),
            vertex: VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(format.into())],
            }),
            primitive: PrimitiveState::default(),
            depth_stencil: None,
            multisample: MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = d.create_sampler(&SamplerDescriptor {
            label: None,
            mag_filter: FilterMode::Nearest,
            min_filter: FilterMode::Nearest,
            ..Default::default()
        });
        let uniforms = d.create_buffer(&BufferDescriptor {
            label: Some("Brightness uniforms"),
            size: 16,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let (offscreen, offscreen_view, bind_group) = Self::create_target(
            d,
            &bind_group_layout,
            &sampler,
            &uniforms,
            width,
            height,
            format,
        );
        Self {
            pipeline,
            bind_group_layout,
            sampler,
            uniforms,
            offscreen,
            offscreen_view,
            bind_group,
            width: width.max(1),
            height: height.max(1),
            format,
        }
    }

    fn create_target(
        device: &Device,
        layout: &BindGroupLayout,
        sampler: &Sampler,
        uniforms: &Buffer,
        width: u32,
        height: u32,
        format: TextureFormat,
    ) -> (Texture, TextureView, BindGroup) {
        let texture = device.create_texture(&TextureDescriptor {
            label: Some("Shader brightness offscreen"),
            size: Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&TextureViewDescriptor::default());
        let group = device.create_bind_group(&BindGroupDescriptor {
            label: None,
            layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(sampler),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: uniforms.as_entire_binding(),
                },
            ],
        });
        (texture, view, group)
    }

    fn ensure_target(&mut self, gpu: &Gpu, width: u32, height: u32, format: TextureFormat) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h && self.format == format {
            return;
        }
        let (offscreen, offscreen_view, bind_group) = Self::create_target(
            &gpu.device,
            &self.bind_group_layout,
            &self.sampler,
            &self.uniforms,
            w,
            h,
            format,
        );
        self.offscreen = offscreen;
        self.offscreen_view = offscreen_view;
        self.bind_group = bind_group;
        self.width = w;
        self.height = h;
        self.format = format;
    }

    fn blit(&self, gpu: &Gpu, target: &Texture, brightness: f32, encoder: &mut CommandEncoder) {
        let data = [sanitize_brightness(brightness), 0.0f32, 0.0, 0.0];
        gpu.queue
            .write_buffer(&self.uniforms, 0, bytemuck::cast_slice(&data));
        let view = target.create_view(&TextureViewDescriptor::default());
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                depth_slice: None,
                ops: Operations {
                    load: LoadOp::Clear(Color::BLACK),
                    store: StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

pub struct DesktopShader {
    hwnd: HWND,
    surface: Surface<'static>,
    surface_config: SurfaceConfiguration,
    shader: Shader,
    gpu: Arc<Gpu>,
    started: Instant,
    source_aspect: f32,
    origin: [i32; 2],
    window_size: [u32; 2],
    occlusion: Cell<(Instant, bool)>,
    brightness_pass: RefCell<Option<BrightnessPass>>,
}

fn client_dimensions(hwnd: HWND, fallback: Bounds) -> (u32, u32) {
    let mut rect = windows::Win32::Foundation::RECT::default();
    // SAFETY: Read-only client rect query on a live daemon-owned window.
    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rect) }.is_ok() {
        let w = rect.right.saturating_sub(rect.left);
        let h = rect.bottom.saturating_sub(rect.top);
        if w > 0 && h > 0 {
            return (w as u32, h as u32);
        }
    }
    (fallback.width.max(1), fallback.height.max(1))
}

fn surface_render_size(
    width: u32,
    height: u32,
    backend: Backend,
    lite: bool,
    max_dim: u32,
    shader_scale: ShaderScale,
) -> (u32, u32) {
    let max_dim = max_dim.max(1);
    let w = width.clamp(1, max_dim);
    let h = height.clamp(1, max_dim);
    // Vulkan and OpenGL swapchains render 1:1 into the window without stretching,
    // so only apply render scale when DXGI_SCALING_STRETCH (DX12) handles upscale cleanly.
    if backend != Backend::Dx12 {
        return (w, h);
    }
    let factor = f64::from(shader_scale.factor());
    let scaled_w = ((w as f64 * factor).round() as u32).clamp(64.min(w), max_dim);
    let scaled_h = ((h as f64 * factor).round() as u32).clamp(64.min(h), max_dim);
    let _ = lite;
    let max_w = 1920u32.min(max_dim);
    let max_h = 1080u32.min(max_dim);
    if scaled_w <= max_w && scaled_h <= max_h {
        return (scaled_w, scaled_h);
    }
    let cap_scale = (max_w as f64 / scaled_w as f64).min(max_h as f64 / scaled_h as f64);
    (
        ((scaled_w as f64 * cap_scale).round() as u32).clamp(1, max_dim),
        ((scaled_h as f64 * cap_scale).round() as u32).clamp(1, max_dim),
    )
}

impl DesktopShader {
    pub fn new(
        shared_gpu: Option<&Arc<Gpu>>,
        hwnd: HWND,
        bounds: Bounds,
        item: &Wallpaper,
        lite: bool,
        shader_scale: ShaderScale,
    ) -> Result<(Self, Arc<Gpu>)> {
        let hwnd_raw = hwnd;
        let hwnd = NonZeroIsize::new(hwnd.0 as isize).context("Missing desktop window")?;
        let instance = shared_gpu.map_or_else(Gpu::instance, |g| g.instance.clone());
        // SAFETY: The window and renderer outlive this surface.
        let surface = unsafe {
            instance.create_surface_unsafe(SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: Some(RawDisplayHandle::Windows(WindowsDisplayHandle::new())),
                raw_window_handle: RawWindowHandle::Win32(Win32WindowHandle::new(hwnd)),
            })
        }?;
        let gpu = match shared_gpu {
            Some(existing) if existing.adapter.is_surface_supported(&surface) => existing.clone(),
            _ => Arc::new(Gpu::new(instance, Some(&surface))?),
        };
        let info = gpu.adapter.get_info();
        if info.backend == Backend::Gl {
            // OpenGL/WGL presents via GDI redirection and is invisible when
            // WS_EX_NOREDIRECTIONBITMAP is set on the target window.
            // SAFETY: hwnd_raw is a live daemon-owned child window on this thread.
            unsafe {
                let ex_style = GetWindowLongPtrW(hwnd_raw, GWL_EXSTYLE);
                let stripped = ex_style & !(WS_EX_NOREDIRECTIONBITMAP.0 as isize);
                if stripped != ex_style {
                    SetWindowLongPtrW(hwnd_raw, GWL_EXSTYLE, stripped);
                    let _ = SetWindowPos(
                        hwnd_raw,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                    );
                }
            }
        }
        let effective_lite = lite
            || matches!(
                info.device_type,
                DeviceType::IntegratedGpu | DeviceType::Cpu | DeviceType::VirtualGpu
            );
        let max_dim = gpu.device.limits().max_texture_dimension_2d;
        let (client_w, client_h) = client_dimensions(hwnd_raw, bounds);
        let (render_w, render_h) = surface_render_size(
            client_w,
            client_h,
            info.backend,
            effective_lite,
            max_dim,
            shader_scale,
        );
        let mut surface_config = surface
            .get_default_config(&gpu.adapter, render_w, render_h)
            .context("Wallpaper surface is incompatible with this GPU")?;
        let caps = surface.get_capabilities(&gpu.adapter);
        if caps.alpha_modes.contains(&CompositeAlphaMode::Opaque) {
            surface_config.alpha_mode = CompositeAlphaMode::Opaque;
        }
        surface_config.desired_maximum_frame_latency = 1;
        surface_config.present_mode = PresentMode::Fifo;
        surface.configure(&gpu.device, &surface_config);
        let shader = Shader::new(&gpu, item, surface_config.format)?;
        let desktop = Self {
            hwnd: hwnd_raw,
            surface,
            surface_config,
            shader,
            gpu: gpu.clone(),
            started: Instant::now(),
            source_aspect: item.width as f32 / item.height.max(1) as f32,
            origin: [bounds.x, bounds.y],
            window_size: [bounds.width.max(1), bounds.height.max(1)],
            occlusion: Cell::new((Instant::now() - OCCLUSION_POLL_INTERVAL, false)),
            brightness_pass: RefCell::new(None),
        };
        // Present frame 0 before ShowWindow so newly attached surfaces never flash blank.
        desktop.draw_inner(&Config::default(), [0.0; 4], false)?;
        Ok((desktop, gpu))
    }

    pub fn is_occluded(&self) -> bool {
        let (last_at, last_val) = self.occlusion.get();
        if last_at.elapsed() < OCCLUSION_POLL_INTERVAL {
            return last_val;
        }
        let occluded = governor::is_hwnd_occluded(self.hwnd);
        self.occlusion.set((Instant::now(), occluded));
        occluded
    }

    pub fn draw(&self, config: &Config, audio: [f32; 4]) -> Result<()> {
        self.draw_inner(config, audio, true)
    }

    fn draw_inner(&self, config: &Config, audio: [f32; 4], check_occlusion: bool) -> Result<()> {
        if self.surface_config.width == 0
            || self.surface_config.height == 0
            || (check_occlusion && self.is_occluded())
        {
            return Ok(());
        }
        use CurrentSurfaceTexture::*;
        let frame = match self.surface.get_current_texture() {
            Success(frame) | Suboptimal(frame) => frame,
            Timeout | Occluded => return Ok(()),
            Outdated => {
                self.surface
                    .configure(&self.gpu.device, &self.surface_config);
                return Ok(());
            }
            Lost => bail!("The desktop graphics surface was lost"),
            Validation => bail!("The desktop graphics surface failed validation"),
        };
        let (w, h) = (self.surface_config.width, self.surface_config.height);
        let mouse = cursor_uniform(self.origin, self.window_size);
        let data = uniforms(
            [w, h],
            self.started.elapsed().as_secs_f32() * config.shader_speed,
            config.shader_color,
            audio,
            mouse,
            config.scaling,
            self.source_aspect,
        );
        let mut encoder = self.gpu.device.create_command_encoder(&Default::default());
        let brightness = sanitize_brightness(config.brightness);
        if (brightness - 1.0).abs() <= 0.001 {
            self.shader
                .draw(&self.gpu, &frame.texture, data, &mut encoder);
        } else {
            let mut slot = self.brightness_pass.borrow_mut();
            let pass = slot.get_or_insert_with(|| {
                BrightnessPass::new(&self.gpu, w, h, self.surface_config.format)
            });
            pass.ensure_target(&self.gpu, w, h, self.surface_config.format);
            self.shader
                .draw(&self.gpu, &pass.offscreen, data, &mut encoder);
            pass.blit(&self.gpu, &frame.texture, brightness, &mut encoder);
        }
        self.gpu.queue.submit([encoder.finish()]);
        self.gpu.queue.present(frame);
        Ok(())
    }
}

fn cursor_uniform(origin: [i32; 2], dimensions: [u32; 2]) -> [f32; 4] {
    let mut point = POINT::default();
    // SAFETY: The pointer is a valid writable Win32 point.
    if unsafe { GetCursorPos(&mut point) }.is_err() {
        return [0.0; 4];
    }
    let [width, height] = dimensions;
    let x = point.x - origin[0];
    let y = point.y - origin[1];
    let inside = x >= 0 && y >= 0 && x < width as i32 && y < height as i32;
    [
        x as f32 / width.max(1) as f32,
        y as f32 / height.max(1) as f32,
        // SAFETY: This query only reads the left mouse-button state.
        (unsafe { GetAsyncKeyState(VK_LBUTTON.0.into()) } as u16 & 0x8000 != 0) as u8 as f32,
        inside as u8 as f32,
    ]
}

pub fn thumbnail(item: &Wallpaper, path: &Path) -> Result<()> {
    const W: u32 = 320;
    const H: u32 = 180;
    let gpu = Gpu::new(Gpu::instance(), None)?;
    let format = TextureFormat::Rgba8Unorm;
    let shader = Shader::new(&gpu, item, format)?;
    let size = Extent3d {
        width: W,
        height: H,
        depth_or_array_layers: 1,
    };
    let texture = gpu.device.create_texture(&TextureDescriptor {
        label: None,
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let buffer = gpu.device.create_buffer(&BufferDescriptor {
        label: None,
        size: (W * H * 4) as u64,
        usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device.create_command_encoder(&Default::default());
    shader.draw(
        &gpu,
        &texture,
        uniforms(
            [W, H],
            0.65,
            [255; 3],
            [0.0; 4],
            [0.0; 4],
            Scaling::Fill,
            16.0 / 9.0,
        ),
        &mut encoder,
    );
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        TexelCopyBufferInfo {
            buffer: &buffer,
            layout: TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(W * 4),
                rows_per_image: Some(H),
            },
        },
        size,
    );
    let index = gpu.queue.submit([encoder.finish()]);
    let (tx, rx) = mpsc::channel();
    buffer.slice(..).map_async(MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    gpu.device.poll(PollType::Wait {
        submission_index: index,
        timeout: Some(Duration::from_secs(5)),
    })?;
    rx.recv_timeout(Duration::from_secs(2))??;
    let pixels = buffer.slice(..).get_mapped_range()?;
    save_png(path, W, H, &pixels)
}

pub fn save_png(path: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<()> {
    let file = fs::File::create(path)?;
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(pixels)?;
    Ok(())
}
