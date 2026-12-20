use std::{
    borrow::Cow,
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant, UNIX_EPOCH},
};

use eframe::{
    egui::{CornerRadius, Rect, Ui, epaint::PaintCallbackInfo},
    egui_wgpu::{Callback, CallbackResources, CallbackTrait, RenderState, ScreenDescriptor},
};
use nivox_shared::{
    Kind, Scaling, Snapshot, Wallpaper,
    shaders::{
        MAX_SHADER_BYTES, VERTEX, VERTEX_HLSL, compile_hlsl, find_precompiled_spirv, read_hlsl,
        uniforms, validate_wgsl_source,
    },
    validate_local_file,
};
use wgpu::*;

use crate::video_preview::VideoPreview;

const HOVER_DEBOUNCE: Duration = Duration::from_millis(45);
const SHADER_REPAINT_INTERVAL: Duration = Duration::from_millis(45);
const MAX_PIPELINE_CACHE: usize = 16;

#[derive(Clone, Eq, PartialEq)]
struct CacheKey {
    path: PathBuf,
    len: u64,
    modified_nanos: u128,
}

impl CacheKey {
    fn from_path(path: &PathBuf) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let modified_nanos = meta
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos();
        Some(Self {
            path: path.clone(),
            len: meta.len(),
            modified_nanos,
        })
    }
}

type CompiledPipelineMsg = (String, Option<(CacheKey, Arc<Pipeline>)>);

pub struct Preview {
    gpu: RenderState,
    selected: String,
    pipeline: Option<Arc<Pipeline>>,
    pipeline_cache: HashMap<String, (CacheKey, Arc<Pipeline>, Instant)>,
    video: Option<VideoPreview>,
    start: Instant,
    hovered: bool,
    started: bool,
    worker: Option<JoinHandle<()>>,
    shader_result: Option<mpsc::Receiver<CompiledPipelineMsg>>,
}

impl Preview {
    pub fn new(gpu: RenderState) -> Self {
        Self {
            gpu,
            selected: String::new(),
            pipeline: None,
            pipeline_cache: HashMap::new(),
            video: None,
            start: Instant::now(),
            hovered: false,
            started: false,
            worker: None,
            shader_result: None,
        }
    }

    pub fn clear(&mut self) {
        self.selected.clear();
        self.pipeline = None;
        self.video = None;
        self.shader_result = None;
        self.started = false;
    }

    pub fn finish_frame(&mut self) {
        if !self.hovered && !self.selected.is_empty() {
            self.clear();
        }
        self.hovered = false;
    }

    fn insert_cached(&mut self, id: String, key: CacheKey, pipeline: Arc<Pipeline>) {
        if self.pipeline_cache.len() >= MAX_PIPELINE_CACHE
            && !self.pipeline_cache.contains_key(&id)
            && let Some(oldest_id) = self
                .pipeline_cache
                .iter()
                .min_by_key(|(_, (_, _, used))| *used)
                .map(|(k, _)| k.clone())
        {
            self.pipeline_cache.remove(&oldest_id);
        }
        self.pipeline_cache
            .insert(id, (key, pipeline, Instant::now()));
    }

    pub fn paint(
        &mut self,
        ui: &Ui,
        rect: Rect,
        radius: CornerRadius,
        item: &Wallpaper,
        snapshot: &Snapshot,
    ) -> bool {
        let focused = ui.input(|i| i.focused && i.viewport().minimized != Some(true));
        if item.kind.web() || (!item.kind.video() && !item.kind.shader()) {
            return false;
        }
        if item.id != self.selected {
            self.clear();
            self.selected.clone_from(&item.id);
            self.start = Instant::now();
        }
        self.hovered = true;
        if let Some(video) = &self.video {
            video.set_paused(!focused);
        }
        if !focused {
            if item.kind.video() {
                return self
                    .video
                    .as_mut()
                    .is_some_and(|preview| preview.paint(ui, rect, radius));
            }
            if let Some(pipeline) = self.pipeline.clone() {
                paint_shader(ui, rect, item, snapshot, &self.start, pipeline);
                return true;
            }
            return false;
        }
        if !self.started {
            if self.worker.as_ref().is_some_and(|w| w.is_finished())
                && let Some(worker) = self.worker.take()
            {
                let _ = worker.join();
            }
            let elapsed = self.start.elapsed();
            if elapsed < HOVER_DEBOUNCE || self.worker.is_some() {
                let wait = HOVER_DEBOUNCE
                    .saturating_sub(elapsed)
                    .max(Duration::from_millis(16));
                ui.ctx().request_repaint_after(wait);
                return false;
            }
            self.started = true;
            let Some(path) = item.path.clone() else {
                return false;
            };
            if !item.kind.video()
                && let Some(key) = CacheKey::from_path(&path)
                && let Some((cached_key, cached_pipe, last_used)) =
                    self.pipeline_cache.get_mut(&item.id)
                && *cached_key == key
            {
                *last_used = Instant::now();
                self.pipeline = Some(cached_pipe.clone());
            } else {
                let ctx = ui.ctx().clone();
                if item.kind.video() {
                    let (video, worker) = VideoPreview::new(
                        path,
                        [item.width, item.height],
                        snapshot.displays.first().map(|d| [d.width, d.height]),
                        ctx,
                    );
                    self.video = Some(video);
                    self.worker = Some(worker);
                } else {
                    let gpu = self.gpu.clone();
                    let kind = item.kind;
                    let id = item.id.clone();
                    let (tx, rx) = mpsc::channel();
                    self.shader_result = Some(rx);
                    self.worker = Some(thread::spawn(move || {
                        let compiled =
                            compile_preview_pipeline(&gpu, &path, kind).and_then(|pipeline| {
                                Some((CacheKey::from_path(&path)?, Arc::new(pipeline)))
                            });
                        let _ = tx.send((id, compiled));
                        ctx.request_repaint();
                    }));
                }
            }
        }
        if let Some((id, result)) = self
            .shader_result
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        {
            self.shader_result = None;
            if let Some((key, pipeline)) = result {
                if id == self.selected {
                    self.pipeline = Some(pipeline.clone());
                }
                self.insert_cached(id, key, pipeline);
            }
        }
        if item.kind.video() {
            return self
                .video
                .as_mut()
                .is_some_and(|preview| preview.paint(ui, rect, radius));
        }
        let Some(pipeline) = self.pipeline.clone() else {
            return false;
        };
        paint_shader(ui, rect, item, snapshot, &self.start, pipeline);
        ui.ctx().request_repaint_after(SHADER_REPAINT_INTERVAL);
        true
    }
}

fn paint_shader(
    ui: &Ui,
    rect: Rect,
    item: &Wallpaper,
    snapshot: &Snapshot,
    start: &Instant,
    pipeline: Arc<Pipeline>,
) {
    let scale = ui.ctx().pixels_per_point();
    let pointer = ui.input(|i| i.pointer.hover_pos());
    let inside = pointer.is_some_and(|position| rect.contains(position));
    let mouse = pointer.map_or([0.0, 0.0], |position| {
        [
            (position.x - rect.left()) / rect.width().max(1.0),
            (position.y - rect.top()) / rect.height().max(1.0),
        ]
    });
    let config = &snapshot.config;
    let data = uniforms(
        [
            (rect.width() * scale).round() as u32,
            (rect.height() * scale).round() as u32,
        ],
        start.elapsed().as_secs_f32() * config.shader_speed,
        config.shader_color,
        snapshot.telemetry.audio,
        [
            mouse[0],
            mouse[1],
            ui.input(|i| i.pointer.primary_down()) as u8 as f32,
            inside as u8 as f32,
        ],
        Scaling::Fill,
        item.width as f32 / item.height.max(1) as f32,
    );
    ui.painter()
        .add(Callback::new_paint_callback(rect, Draw { pipeline, data }));
}

enum PreviewCode {
    Wgsl(String),
    SpirV(Vec<u32>),
    Hlsl(String),
}

fn compile_preview_pipeline(gpu: &RenderState, path: &Path, kind: Kind) -> Option<Pipeline> {
    let path = validate_local_file(path, Some(MAX_SHADER_BYTES)).ok()?;
    let allow_passthrough = gpu
        .device
        .features()
        .contains(Features::PASSTHROUGH_SHADERS);
    let code = if kind == Kind::Wgsl {
        let source = fs::read_to_string(&path).ok()?;
        validate_wgsl_source(&source).ok()?;
        PreviewCode::Wgsl(source)
    } else {
        let source = read_hlsl(&path).ok()?;
        if let Some(words) = find_precompiled_spirv(&path) {
            PreviewCode::SpirV(words)
        } else if let Ok(words) = compile_hlsl(&path) {
            PreviewCode::SpirV(words)
        } else if allow_passthrough {
            PreviewCode::Hlsl(source)
        } else {
            return None;
        }
    };
    Pipeline::new(gpu, &code)
}

struct Pipeline {
    shader: RenderPipeline,
    group: BindGroup,
    uniform: Buffer,
}

impl Pipeline {
    fn new(gpu: &RenderState, code: &PreviewCode) -> Option<Self> {
        let device = &gpu.device;
        let validation = device.push_error_scope(ErrorFilter::Validation);
        let (vertex, fragment) = match code {
            PreviewCode::Wgsl(wgsl) => (
                device.create_shader_module(ShaderModuleDescriptor {
                    label: Some("Preview triangle"),
                    source: ShaderSource::Wgsl(VERTEX.into()),
                }),
                device.create_shader_module(ShaderModuleDescriptor {
                    label: Some("Preview fragment"),
                    source: ShaderSource::Wgsl(Cow::Borrowed(wgsl)),
                }),
            ),
            PreviewCode::SpirV(words) => (
                device.create_shader_module(ShaderModuleDescriptor {
                    label: Some("Preview triangle"),
                    source: ShaderSource::Wgsl(VERTEX.into()),
                }),
                device.create_shader_module(ShaderModuleDescriptor {
                    label: Some("Preview fragment"),
                    source: ShaderSource::SpirV(Cow::Borrowed(words)),
                }),
            ),
            PreviewCode::Hlsl(hlsl) => {
                // SAFETY: Validated HLSL with matching cbuffer (b0) and SV_VertexID/TEXCOORD0.
                unsafe {
                    (
                        device.create_shader_module_passthrough(
                            ShaderModuleDescriptorPassthrough {
                                label: Some("Preview triangle HLSL"),
                                entry_points: Cow::Borrowed(&[PassthroughShaderEntryPoint {
                                    name: Cow::Borrowed("vs_main"),
                                    workgroup_size: (0, 0, 0),
                                }]),
                                hlsl: Some(Cow::Borrowed(VERTEX_HLSL)),
                                ..Default::default()
                            },
                        ),
                        device.create_shader_module_passthrough(
                            ShaderModuleDescriptorPassthrough {
                                label: Some("Preview fragment HLSL"),
                                entry_points: Cow::Borrowed(&[PassthroughShaderEntryPoint {
                                    name: Cow::Borrowed("fs_main"),
                                    workgroup_size: (0, 0, 0),
                                }]),
                                hlsl: Some(Cow::Borrowed(hlsl)),
                                ..Default::default()
                            },
                        ),
                    )
                }
            }
        };
        let uniform = device.create_buffer(&BufferDescriptor {
            label: Some("Preview uniforms"),
            size: 80,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bindings = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: None,
            entries: &[BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::FRAGMENT,
                count: None,
                ty: BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: BufferSize::new(80),
                },
            }],
        });
        let group = device.create_bind_group(&BindGroupDescriptor {
            label: None,
            layout: &bindings,
            entries: &[BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            }],
        });
        let layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&bindings)],
            immediate_size: 0,
        });
        let shader = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("Live studio preview"),
            layout: Some(&layout),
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
                targets: &[Some(gpu.target_format.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        pollster::block_on(validation.pop())
            .is_none()
            .then_some(Self {
                shader,
                group,
                uniform,
            })
    }
}

struct Draw {
    pipeline: Arc<Pipeline>,
    data: [f32; 20],
}

impl CallbackTrait for Draw {
    fn prepare(
        &self,
        _: &Device,
        queue: &Queue,
        _: &ScreenDescriptor,
        _: &mut CommandEncoder,
        _: &mut CallbackResources,
    ) -> Vec<CommandBuffer> {
        queue.write_buffer(&self.pipeline.uniform, 0, bytemuck::cast_slice(&self.data));
        Vec::new()
    }

    fn paint(&self, _: PaintCallbackInfo, pass: &mut RenderPass<'static>, _: &CallbackResources) {
        pass.set_pipeline(&self.pipeline.shader);
        pass.set_bind_group(0, &self.pipeline.group, &[]);
        pass.draw(0..3, 0..1);
    }
}
