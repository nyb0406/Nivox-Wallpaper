use std::time::Instant;

use eframe::egui::{self, Color32, ColorImage, Context, TextureHandle, TextureOptions};
use nivox_shared::{
    CursorEffectKind, CursorSettings,
    effects::{Canvas, EffectEngine},
};

pub struct CursorPreview {
    canvas: Canvas,
    engine: EffectEngine,
    texture: Option<TextureHandle>,
    phase: f32,
    last_tick: Instant,
}

impl CursorPreview {
    pub const WIDTH: i32 = 340;
    pub const HEIGHT: i32 = 160;

    pub fn new() -> Self {
        Self {
            canvas: Canvas::new(Self::WIDTH, Self::HEIGHT),
            engine: EffectEngine::new(0x1337_CAFE_BEEF),
            texture: None,
            phase: 0.0,
            last_tick: Instant::now(),
        }
    }

    pub fn clear(&mut self) {
        self.engine.clear();
    }

    pub fn on_pointer_move(&mut self, x: f32, y: f32, settings: &CursorSettings) {
        self.engine.on_pointer_move(x, y, settings);
    }

    pub fn on_click(&mut self, x: f32, y: f32, settings: &CursorSettings) {
        self.engine.on_click(x, y, settings);
    }

    pub fn update_and_texture(
        &mut self,
        ctx: &Context,
        settings: &CursorSettings,
        hovered: bool,
    ) -> egui::TextureId {
        let now = Instant::now();
        let dt = (now - self.last_tick).as_secs_f32().clamp(0.001, 0.05);
        self.last_tick = now;

        if !hovered && settings.effect != CursorEffectKind::None {
            self.phase = (self.phase + dt * 1.7) % std::f32::consts::TAU;
            let cx = (Self::WIDTH as f32) * 0.5 + (Self::WIDTH as f32 * 0.30) * self.phase.cos();
            let cy = (Self::HEIGHT as f32) * 0.5
                + (Self::HEIGHT as f32 * 0.24) * (self.phase * 2.0).sin();
            self.engine.on_pointer_move(cx, cy, settings);
        }

        self.engine.update(dt, settings);

        self.canvas.clear(0xFF1B_1927);
        for gx in (24..Self::WIDTH).step_by(34) {
            self.canvas.draw_line(
                gx as f32,
                0.0,
                gx as f32,
                Self::HEIGHT as f32,
                0x35314B,
                0.45,
            );
        }
        for gy in (24..Self::HEIGHT).step_by(34) {
            self.canvas.draw_line(
                0.0,
                gy as f32,
                Self::WIDTH as f32,
                gy as f32,
                0x35314B,
                0.45,
            );
        }
        self.engine.render(&mut self.canvas, settings, 0.0, 0.0);

        let pixels: Vec<Color32> = self
            .canvas
            .pixels
            .iter()
            .map(|&p| {
                let a = ((p >> 24) & 0xFF) as u8;
                let r = ((p >> 16) & 0xFF) as u8;
                let g = ((p >> 8) & 0xFF) as u8;
                let b = (p & 0xFF) as u8;
                Color32::from_rgba_premultiplied(r, g, b, a)
            })
            .collect();
        let img = ColorImage::new([Self::WIDTH as usize, Self::HEIGHT as usize], pixels);
        let tex = self.texture.get_or_insert_with(|| {
            ctx.load_texture("nivox-cursor-preview", img.clone(), TextureOptions::LINEAR)
        });
        tex.set(img, TextureOptions::LINEAR);
        if settings.effect != CursorEffectKind::None {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
        tex.id()
    }
}
