use crate::{CursorEffectKind, CursorSettings};

const TRAIL_CAP: usize = 64;

/// Lightweight deterministic PRNG (zero external crate overhead).
#[derive(Clone, Debug)]
struct Xorshift64(u64);

impl Xorshift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / ((1u64 << 24) as f32)
    }

    fn range(&mut self, min: f32, max: f32) -> f32 {
        min + (max - min) * self.next_f32()
    }
}

/// Premultiplied-alpha 32-bit ARGB pixel buffer suitable for Win32 `UpdateLayeredWindow` and `egui::ColorImage`.
pub struct Canvas {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u32>,
}

impl Canvas {
    pub fn new(width: i32, height: i32) -> Self {
        let w = width.max(1) as usize;
        let h = height.max(1) as usize;
        Self {
            width: width.max(1),
            height: height.max(1),
            pixels: vec![0; w * h],
        }
    }

    pub fn resize(&mut self, width: i32, height: i32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width != w || self.height != h {
            self.width = w;
            self.height = h;
            self.pixels.resize((w as usize) * (h as usize), 0);
        }
    }

    pub fn release_memory(&mut self) {
        self.pixels = Vec::new();
        self.width = 0;
        self.height = 0;
    }

    pub fn clear(&mut self, bg_argb: u32) {
        self.pixels.fill(bg_argb);
    }

    #[inline]
    fn blend_pixel(&mut self, x: i32, y: i32, r: u32, g: u32, b: u32, a: u32) {
        if x < 0 || y < 0 || x >= self.width || y >= self.height || a == 0 {
            return;
        }
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        let dst = self.pixels[idx];
        let src_r = (r * a + 127) / 255;
        let src_g = (g * a + 127) / 255;
        let src_b = (b * a + 127) / 255;

        if dst == 0 {
            self.pixels[idx] = (a << 24) | (src_r << 16) | (src_g << 8) | src_b;
            return;
        }

        let inv_a = 255 - a;
        let dst_a = (dst >> 24) & 0xFF;
        let dst_r = (dst >> 16) & 0xFF;
        let dst_g = (dst >> 8) & 0xFF;
        let dst_b = dst & 0xFF;

        let out_a = (a + (dst_a * inv_a + 127) / 255).min(255);
        let out_r = (src_r + (dst_r * inv_a + 127) / 255).min(255);
        let out_g = (src_g + (dst_g * inv_a + 127) / 255).min(255);
        let out_b = (src_b + (dst_b * inv_a + 127) / 255).min(255);

        self.pixels[idx] = (out_a << 24) | (out_r << 16) | (out_g << 8) | out_b;
    }

    pub fn draw_soft_disc(&mut self, cx: f32, cy: f32, radius: f32, rgb: u32, alpha: f32) {
        if radius <= 0.4 || alpha <= 0.004 || self.pixels.is_empty() {
            return;
        }
        let r_col = (rgb >> 16) & 0xFF;
        let g_col = (rgb >> 8) & 0xFF;
        let b_col = rgb & 0xFF;

        let x0 = ((cx - radius).floor() as i32).max(0);
        let y0 = ((cy - radius).floor() as i32).max(0);
        let x1 = ((cx + radius).ceil() as i32).min(self.width - 1);
        let y1 = ((cy + radius).ceil() as i32).min(self.height - 1);
        let inv_r2 = 1.0 / (radius * radius);

        for y in y0..=y1 {
            let dy = (y as f32) - cy;
            let dy2 = dy * dy;
            for x in x0..=x1 {
                let dx = (x as f32) - cx;
                let d2 = (dx * dx + dy2) * inv_r2;
                if d2 < 1.0 {
                    let falloff = 1.0 - d2;
                    let a = ((falloff * falloff * alpha) * 255.0).clamp(0.0, 255.0) as u32;
                    self.blend_pixel(x, y, r_col, g_col, b_col, a);
                }
            }
        }
    }

    /// Smooth SDF tapered capsule between `(x0, y0)` (radius `r0`) and `(x1, y1)` (radius `r1`).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_soft_capsule(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        r0: f32,
        r1: f32,
        rgb: u32,
        alpha: f32,
    ) {
        let max_r = r0.max(r1);
        if max_r <= 0.35 || alpha <= 0.004 || self.pixels.is_empty() {
            return;
        }
        let r_col = (rgb >> 16) & 0xFF;
        let g_col = (rgb >> 8) & 0xFF;
        let b_col = rgb & 0xFF;

        let min_x = (x0.min(x1) - max_r).floor() as i32;
        let max_x = (x0.max(x1) + max_r).ceil() as i32;
        let min_y = (y0.min(y1) - max_r).floor() as i32;
        let max_y = (y0.max(y1) + max_r).ceil() as i32;

        let bx = x0.max(0.0).min((self.width - 1) as f32);
        let _ = bx;
        let sx = min_x.max(0);
        let ex = max_x.min(self.width - 1);
        let sy = min_y.max(0);
        let ey = max_y.min(self.height - 1);

        let abx = x1 - x0;
        let aby = y1 - y0;
        let len_sq = abx * abx + aby * aby;

        for py in sy..=ey {
            let apy = (py as f32) - y0;
            for px in sx..=ex {
                let apx = (px as f32) - x0;
                let t = if len_sq > 0.0001 {
                    ((apx * abx + apy * aby) / len_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let cx = x0 + abx * t;
                let cy = y0 + aby * t;
                let r = r0 + (r1 - r0) * t;
                if r <= 0.25 {
                    continue;
                }
                let dx = (px as f32) - cx;
                let dy = (py as f32) - cy;
                let d2 = (dx * dx + dy * dy) / (r * r);
                if d2 < 1.0 {
                    let falloff = 1.0 - d2;
                    let a = ((falloff * falloff * alpha) * 255.0).clamp(0.0, 255.0) as u32;
                    self.blend_pixel(px, py, r_col, g_col, b_col, a);
                }
            }
        }
    }

    pub fn draw_ring(
        &mut self,
        cx: f32,
        cy: f32,
        radius: f32,
        thickness: f32,
        rgb: u32,
        alpha: f32,
    ) {
        if radius <= 0.5 || thickness <= 0.2 || alpha <= 0.004 || self.pixels.is_empty() {
            return;
        }
        let r_col = (rgb >> 16) & 0xFF;
        let g_col = (rgb >> 8) & 0xFF;
        let b_col = rgb & 0xFF;

        let outer = radius + thickness;
        let inner = (radius - thickness).max(0.0);
        let x0 = ((cx - outer).floor() as i32).max(0);
        let y0 = ((cy - outer).floor() as i32).max(0);
        let x1 = ((cx + outer).ceil() as i32).min(self.width - 1);
        let y1 = ((cy + outer).ceil() as i32).min(self.height - 1);

        for y in y0..=y1 {
            let dy = (y as f32) - cy;
            for x in x0..=x1 {
                let dx = (x as f32) - cx;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist >= inner && dist <= outer {
                    let norm = 1.0 - ((dist - radius).abs() / thickness);
                    let a = ((norm.clamp(0.0, 1.0) * alpha) * 255.0).clamp(0.0, 255.0) as u32;
                    self.blend_pixel(x, y, r_col, g_col, b_col, a);
                }
            }
        }
    }

    pub fn draw_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, rgb: u32, alpha: f32) {
        if alpha <= 0.004 || self.pixels.is_empty() {
            return;
        }
        let r_col = (rgb >> 16) & 0xFF;
        let g_col = (rgb >> 8) & 0xFF;
        let b_col = rgb & 0xFF;

        let dx = x1 - x0;
        let dy = y1 - y0;
        let steps = dx.abs().max(dy.abs()).ceil().max(1.0) as i32;
        let a = (alpha * 255.0).clamp(0.0, 255.0) as u32;
        for i in 0..=steps {
            let t = (i as f32) / (steps as f32);
            let px = (x0 + dx * t).round() as i32;
            let py = (y0 + dy * t).round() as i32;
            self.blend_pixel(px, py, r_col, g_col, b_col, a);
        }
    }

    pub fn draw_sparkle(&mut self, cx: f32, cy: f32, radius: f32, rgb: u32, alpha: f32) {
        self.draw_soft_disc(cx, cy, radius * 0.55, rgb, alpha);
        self.draw_line(cx - radius, cy, cx + radius, cy, 0xFFFFFF, alpha * 0.85);
        self.draw_line(cx, cy - radius, cx, cy + radius, 0xFFFFFF, alpha * 0.85);
    }

    pub fn draw_petal(&mut self, cx: f32, cy: f32, size: f32, angle: f32, rgb: u32, alpha: f32) {
        if size <= 0.5 || alpha <= 0.004 || self.pixels.is_empty() {
            return;
        }
        let r_col = (rgb >> 16) & 0xFF;
        let g_col = (rgb >> 8) & 0xFF;
        let b_col = rgb & 0xFF;
        let cos_a = angle.cos();
        let sin_a = angle.sin();
        let bound = size * 1.4;
        let x0 = ((cx - bound).floor() as i32).max(0);
        let y0 = ((cy - bound).floor() as i32).max(0);
        let x1 = ((cx + bound).ceil() as i32).min(self.width - 1);
        let y1 = ((cy + bound).ceil() as i32).min(self.height - 1);

        for y in y0..=y1 {
            let dy = (y as f32) - cy;
            for x in x0..=x1 {
                let dx = (x as f32) - cx;
                let lx = (dx * cos_a + dy * sin_a).abs() / size;
                let ly = (-dx * sin_a + dy * cos_a).abs() / (size * 0.55);
                let diamond = lx + ly;
                if diamond < 1.0 {
                    let soft = (1.0 - diamond).powf(0.8);
                    let a = ((soft * alpha) * 255.0).clamp(0.0, 255.0) as u32;
                    self.blend_pixel(x, y, r_col, g_col, b_col, a);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct TrailNode {
    x: f32,
    y: f32,
    life: f32,
    max_life: f32,
}

#[derive(Clone, Debug)]
struct Particle {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    size: f32,
    angle: f32,
    spin: f32,
    tint_shift: bool,
    life: f32,
    max_life: f32,
}

#[derive(Clone, Debug)]
struct Ripple {
    x: f32,
    y: f32,
    radius: f32,
    max_radius: f32,
    life: f32,
    max_life: f32,
}

#[derive(Clone, Debug)]
struct ArcBolt {
    pts: [(f32, f32); 5],
    life: f32,
    max_life: f32,
}

pub struct EffectEngine {
    rng: Xorshift64,
    cursor_x: f32,
    cursor_y: f32,
    smooth_x: f32,
    smooth_y: f32,
    vel_x: f32,
    vel_y: f32,
    has_cursor: bool,
    idle_time: f32,
    pulse_boost: f32,
    pulse_phase: f32,
    orbit_phase: f32,
    dist_accum: f32,
    // Fixed-size ring buffer for Glow Trail (zero per-frame heap allocation)
    trail_ring: [TrailNode; TRAIL_CAP],
    trail_head: usize,
    trail_len: usize,
    particles: Vec<Particle>,
    ripples: Vec<Ripple>,
    bolts: Vec<ArcBolt>,
}

impl EffectEngine {
    pub fn new(seed: u64) -> Self {
        Self {
            rng: Xorshift64::new(seed),
            cursor_x: 0.0,
            cursor_y: 0.0,
            smooth_x: 0.0,
            smooth_y: 0.0,
            vel_x: 0.0,
            vel_y: 0.0,
            has_cursor: false,
            idle_time: 0.0,
            pulse_boost: 0.0,
            pulse_phase: 0.0,
            orbit_phase: 0.0,
            dist_accum: 0.0,
            trail_ring: [TrailNode::default(); TRAIL_CAP],
            trail_head: 0,
            trail_len: 0,
            particles: Vec::with_capacity(96),
            ripples: Vec::with_capacity(24),
            bolts: Vec::with_capacity(16),
        }
    }

    pub fn clear(&mut self) {
        self.trail_head = 0;
        self.trail_len = 0;
        self.particles.clear();
        self.ripples.clear();
        self.bolts.clear();
        self.pulse_boost = 0.0;
        self.dist_accum = 0.0;
        self.vel_x = 0.0;
        self.vel_y = 0.0;
    }

    fn push_trail_node(&mut self, x: f32, y: f32, life: f32) {
        let idx = (self.trail_head + self.trail_len) % TRAIL_CAP;
        self.trail_ring[idx] = TrailNode {
            x,
            y,
            life,
            max_life: life,
        };
        if self.trail_len < TRAIL_CAP {
            self.trail_len += 1;
        } else {
            self.trail_head = (self.trail_head + 1) % TRAIL_CAP;
        }
    }

    fn trail_node(&self, i: usize) -> TrailNode {
        self.trail_ring[(self.trail_head + i) % TRAIL_CAP]
    }

    pub fn on_pointer_move(&mut self, x: f32, y: f32, settings: &CursorSettings) {
        if settings.effect == CursorEffectKind::None {
            return;
        }
        if !self.has_cursor {
            self.cursor_x = x;
            self.cursor_y = y;
            self.smooth_x = x;
            self.smooth_y = y;
            self.has_cursor = true;
            return;
        }

        let dx = x - self.cursor_x;
        let dy = y - self.cursor_y;
        let dist = (dx * dx + dy * dy).sqrt();
        self.cursor_x = x;
        self.cursor_y = y;
        self.vel_x = self.vel_x * 0.65 + dx * 0.35;
        self.vel_y = self.vel_y * 0.65 + dy * 0.35;

        if dist < 0.4 {
            return;
        }
        self.idle_time = 0.0;
        self.dist_accum += dist;

        // Light EMA smoothing for ribbon & orbit responsiveness
        self.smooth_x += (x - self.smooth_x) * 0.68;
        self.smooth_y += (y - self.smooth_y) * 0.68;

        match settings.effect {
            CursorEffectKind::None => {}
            CursorEffectKind::GlowTrail => {
                let life = 0.42 / settings.speed.max(0.3);
                // Subdivide very fast sweeps so Catmull-Rom control points stay well spaced
                if dist > 48.0 {
                    let steps = (dist / 28.0).ceil().min(6.0) as usize;
                    let prev_x = self.smooth_x - (self.smooth_x - (x - dx));
                    let prev_y = self.smooth_y - (self.smooth_y - (y - dy));
                    for s in 1..=steps {
                        let t = (s as f32) / (steps as f32);
                        let ix = prev_x + (self.smooth_x - prev_x) * t;
                        let iy = prev_y + (self.smooth_y - prev_y) * t;
                        self.push_trail_node(ix, iy, life);
                    }
                } else {
                    self.push_trail_node(self.smooth_x, self.smooth_y, life);
                }
            }
            CursorEffectKind::StardustSparkles => {
                let count = ((dist / 10.0) as usize).clamp(1, 3);
                for _ in 0..count {
                    if self.particles.len() < 80 {
                        let angle = self.rng.range(0.0, std::f32::consts::TAU);
                        let spd = self.rng.range(12.0, 55.0) * settings.speed;
                        let max_life = self.rng.range(0.35, 0.75) / settings.speed.max(0.4);
                        self.particles.push(Particle {
                            x: x + self.rng.range(-6.0, 6.0),
                            y: y + self.rng.range(-6.0, 6.0),
                            vx: angle.cos() * spd,
                            vy: angle.sin() * spd + 14.0,
                            size: self.rng.range(3.0, 7.0) * settings.size,
                            angle: 0.0,
                            spin: 0.0,
                            tint_shift: false,
                            life: max_life,
                            max_life,
                        });
                    }
                }
            }
            CursorEffectKind::RippleRings => {
                if self.dist_accum >= 52.0 && self.ripples.len() < 16 {
                    self.dist_accum = 0.0;
                    let max_life = 0.65 / settings.speed.max(0.4);
                    self.ripples.push(Ripple {
                        x,
                        y,
                        radius: 4.0 * settings.size,
                        max_radius: 42.0 * settings.size,
                        life: max_life,
                        max_life,
                    });
                }
            }
            CursorEffectKind::PulseHalo | CursorEffectKind::MagneticOrbit => {}
            CursorEffectKind::FloatingOrbs => {
                if self.dist_accum >= 16.0 && self.particles.len() < 64 {
                    self.dist_accum = 0.0;
                    let max_life = self.rng.range(0.7, 1.3) / settings.speed.max(0.4);
                    self.particles.push(Particle {
                        x: x + self.rng.range(-8.0, 8.0),
                        y: y + self.rng.range(-4.0, 4.0),
                        vx: self.rng.range(-14.0, 14.0),
                        vy: self.rng.range(-55.0, -24.0) * settings.speed,
                        size: self.rng.range(6.0, 14.0) * settings.size,
                        angle: 0.0,
                        spin: 0.0,
                        tint_shift: false,
                        life: max_life,
                        max_life,
                    });
                }
            }
            CursorEffectKind::MiniConstellation => {
                if self.dist_accum >= 22.0 && self.particles.len() < 28 {
                    self.dist_accum = 0.0;
                    let max_life = self.rng.range(1.0, 1.8) / settings.speed.max(0.4);
                    let angle = self.rng.range(0.0, std::f32::consts::TAU);
                    let spd = self.rng.range(6.0, 22.0) * settings.speed;
                    self.particles.push(Particle {
                        x: x + self.rng.range(-18.0, 18.0),
                        y: y + self.rng.range(-18.0, 18.0),
                        vx: angle.cos() * spd,
                        vy: angle.sin() * spd,
                        size: self.rng.range(2.5, 4.5) * settings.size,
                        angle: 0.0,
                        spin: 0.0,
                        tint_shift: false,
                        life: max_life,
                        max_life,
                    });
                }
            }
            CursorEffectKind::ElectricArc => {
                if self.dist_accum >= 18.0 && self.bolts.len() < 12 {
                    self.dist_accum = 0.0;
                    self.spawn_bolt(x - dx * 0.85, y - dy * 0.85, x, y, settings);
                }
            }
            CursorEffectKind::PetalDrift => {
                if self.dist_accum >= 14.0 && self.particles.len() < 56 {
                    self.dist_accum = 0.0;
                    let max_life = self.rng.range(0.9, 1.6) / settings.speed.max(0.4);
                    self.particles.push(Particle {
                        x: x + self.rng.range(-7.0, 7.0),
                        y: y + self.rng.range(-5.0, 5.0),
                        vx: self.rng.range(-24.0, 24.0) + dx * 0.3,
                        vy: self.rng.range(16.0, 44.0) * settings.speed,
                        size: self.rng.range(5.0, 9.5) * settings.size,
                        angle: self.rng.range(0.0, std::f32::consts::TAU),
                        spin: self.rng.range(-3.2, 3.2) * settings.speed,
                        tint_shift: self.rng.next_f32() > 0.5,
                        life: max_life,
                        max_life,
                    });
                }
            }
            CursorEffectKind::AuroraMist => {
                if self.dist_accum >= 16.0 && self.particles.len() < 36 {
                    self.dist_accum = 0.0;
                    let max_life = self.rng.range(0.85, 1.45) / settings.speed.max(0.4);
                    self.particles.push(Particle {
                        x: x + self.rng.range(-10.0, 10.0),
                        y: y + self.rng.range(-10.0, 10.0),
                        vx: self.rng.range(-10.0, 10.0),
                        vy: self.rng.range(-16.0, 8.0) * settings.speed,
                        size: self.rng.range(20.0, 34.0) * settings.size,
                        angle: 0.0,
                        spin: 0.0,
                        tint_shift: self.rng.next_f32() > 0.45,
                        life: max_life,
                        max_life,
                    });
                }
            }
        }
    }

    fn spawn_bolt(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, settings: &CursorSettings) {
        let jitter = 9.0 * settings.size;
        let mut pts = [(0.0f32, 0.0f32); 5];
        for (i, pt) in pts.iter_mut().enumerate() {
            let t = (i as f32) / 4.0;
            let bx = x0 + (x1 - x0) * t;
            let by = y0 + (y1 - y0) * t;
            if i == 0 || i == 4 {
                *pt = (bx, by);
            } else {
                *pt = (
                    bx + self.rng.range(-jitter, jitter),
                    by + self.rng.range(-jitter, jitter),
                );
            }
        }
        let max_life = self.rng.range(0.16, 0.28) / settings.speed.max(0.4);
        self.bolts.push(ArcBolt {
            pts,
            life: max_life,
            max_life,
        });
    }

    pub fn on_click(&mut self, x: f32, y: f32, settings: &CursorSettings) {
        if settings.effect == CursorEffectKind::None {
            return;
        }
        self.cursor_x = x;
        self.cursor_y = y;
        self.smooth_x = x;
        self.smooth_y = y;
        self.has_cursor = true;
        self.idle_time = 0.0;
        self.pulse_boost = 1.0;

        match settings.effect {
            CursorEffectKind::RippleRings | CursorEffectKind::PulseHalo => {
                if self.ripples.len() < 16 {
                    let max_life = 0.6 / settings.speed.max(0.4);
                    self.ripples.push(Ripple {
                        x,
                        y,
                        radius: 6.0 * settings.size,
                        max_radius: 64.0 * settings.size,
                        life: max_life,
                        max_life,
                    });
                }
            }
            CursorEffectKind::StardustSparkles => {
                for _ in 0..8 {
                    if self.particles.len() < 80 {
                        let angle = self.rng.range(0.0, std::f32::consts::TAU);
                        let spd = self.rng.range(35.0, 95.0) * settings.speed;
                        let max_life = self.rng.range(0.4, 0.8) / settings.speed.max(0.4);
                        self.particles.push(Particle {
                            x,
                            y,
                            vx: angle.cos() * spd,
                            vy: angle.sin() * spd,
                            size: self.rng.range(4.0, 8.0) * settings.size,
                            angle: 0.0,
                            spin: 0.0,
                            tint_shift: false,
                            life: max_life,
                            max_life,
                        });
                    }
                }
            }
            CursorEffectKind::ElectricArc => {
                for _ in 0..4 {
                    if self.bolts.len() < 16 {
                        let angle = self.rng.range(0.0, std::f32::consts::TAU);
                        let len = self.rng.range(24.0, 48.0) * settings.size;
                        self.spawn_bolt(
                            x,
                            y,
                            x + angle.cos() * len,
                            y + angle.sin() * len,
                            settings,
                        );
                    }
                }
            }
            CursorEffectKind::AuroraMist => {
                for _ in 0..3 {
                    if self.particles.len() < 36 {
                        let angle = self.rng.range(0.0, std::f32::consts::TAU);
                        let spd = self.rng.range(12.0, 30.0) * settings.speed;
                        let max_life = self.rng.range(0.8, 1.3) / settings.speed.max(0.4);
                        self.particles.push(Particle {
                            x,
                            y,
                            vx: angle.cos() * spd,
                            vy: angle.sin() * spd,
                            size: self.rng.range(24.0, 36.0) * settings.size,
                            angle: 0.0,
                            spin: 0.0,
                            tint_shift: self.rng.next_f32() > 0.5,
                            life: max_life,
                            max_life,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    pub fn update(&mut self, dt: f32, settings: &CursorSettings) {
        if settings.effect == CursorEffectKind::None {
            self.clear();
            return;
        }
        let dt = dt.clamp(0.001, 0.05);
        self.idle_time += dt;
        self.pulse_phase = (self.pulse_phase + dt * 3.0 * settings.speed) % std::f32::consts::TAU;
        self.orbit_phase = (self.orbit_phase + dt * 3.6 * settings.speed) % std::f32::consts::TAU;
        self.pulse_boost = (self.pulse_boost - dt * 2.8).max(0.0);
        self.vel_x *= 0.88;
        self.vel_y *= 0.88;
        self.smooth_x += (self.cursor_x - self.smooth_x) * (dt * 18.0).min(1.0);
        self.smooth_y += (self.cursor_y - self.smooth_y) * (dt * 18.0).min(1.0);

        // Age fixed-size ring buffer in place without allocations
        let mut alive = 0usize;
        for i in 0..self.trail_len {
            let mut node = self.trail_node(i);
            node.life -= dt;
            if node.life > 0.0 {
                let dst = (self.trail_head + alive) % TRAIL_CAP;
                self.trail_ring[dst] = node;
                alive += 1;
            }
        }
        self.trail_len = alive;

        for p in &mut self.particles {
            p.x += p.vx * dt;
            p.y += p.vy * dt;
            p.angle += p.spin * dt;
            p.life -= dt;
        }
        self.particles.retain(|p| p.life > 0.0);

        for r in &mut self.ripples {
            r.life -= dt;
            let progress = 1.0 - (r.life / r.max_life).clamp(0.0, 1.0);
            r.radius = (6.0 + (r.max_radius - 6.0) * progress).max(1.0);
        }
        self.ripples.retain(|r| r.life > 0.0);

        for b in &mut self.bolts {
            b.life -= dt;
        }
        self.bolts.retain(|b| b.life > 0.0);
    }

    pub fn is_idle(&self, settings: &CursorSettings) -> bool {
        if settings.effect == CursorEffectKind::None {
            return true;
        }
        if matches!(
            settings.effect,
            CursorEffectKind::PulseHalo | CursorEffectKind::MagneticOrbit
        ) && self.has_cursor
            && self.idle_time < 2.0
        {
            return false;
        }
        self.trail_len == 0
            && self.particles.is_empty()
            && self.ripples.is_empty()
            && self.bolts.is_empty()
            && self.pulse_boost <= 0.001
            && self.idle_time > 0.35
    }

    pub fn render(
        &self,
        canvas: &mut Canvas,
        settings: &CursorSettings,
        offset_x: f32,
        offset_y: f32,
    ) {
        if settings.effect == CursorEffectKind::None || !self.has_cursor {
            return;
        }
        let color = settings.accent_color;
        let alt_color = complementary_tint(color);
        let core_color = brighten_rgb(color, 0.55);
        let alpha = settings.opacity;

        match settings.effect {
            CursorEffectKind::None => {}
            CursorEffectKind::GlowTrail => {
                if self.trail_len >= 2 {
                    let count = self.trail_len;
                    for i in 0..(count - 1) {
                        let p0 = self.trail_node(if i == 0 { 0 } else { i - 1 });
                        let p1 = self.trail_node(i);
                        let p2 = self.trail_node(i + 1);
                        let p3 = self.trail_node(if i + 2 < count { i + 2 } else { count - 1 });

                        let f1 = (p1.life / p1.max_life).clamp(0.0, 1.0);
                        let f2 = (p2.life / p2.max_life).clamp(0.0, 1.0);
                        let r1 = (13.0 * settings.size) * f1.powf(0.75);
                        let r2 = (13.0 * settings.size) * f2.powf(0.75);

                        const SUBDIVS: usize = 3;
                        let mut prev_x = p1.x - offset_x;
                        let mut prev_y = p1.y - offset_y;
                        let mut prev_r = r1;
                        let mut prev_f = f1;
                        for s in 1..=SUBDIVS {
                            let t = (s as f32) / (SUBDIVS as f32);
                            let sx = catmull_rom(p0.x, p1.x, p2.x, p3.x, t) - offset_x;
                            let sy = catmull_rom(p0.y, p1.y, p2.y, p3.y, t) - offset_y;
                            let sf = f1 + (f2 - f1) * t;
                            let sr = r1 + (r2 - r1) * t;

                            // Outer wide soft aura
                            canvas.draw_soft_capsule(
                                prev_x,
                                prev_y,
                                sx,
                                sy,
                                prev_r * 1.9,
                                sr * 1.9,
                                color,
                                alpha * sf * 0.22,
                            );
                            // Inner crisp glowing core
                            canvas.draw_soft_capsule(
                                prev_x,
                                prev_y,
                                sx,
                                sy,
                                prev_r * 0.72,
                                sr * 0.72,
                                core_color,
                                alpha * prev_f.max(sf) * 0.78,
                            );

                            prev_x = sx;
                            prev_y = sy;
                            prev_r = sr;
                            prev_f = sf;
                        }
                    }
                }
                let head_fade = if self.idle_time > 0.15 {
                    (1.0 - (self.idle_time - 0.15) / 0.25).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if head_fade > 0.01 {
                    let hx = self.smooth_x - offset_x;
                    let hy = self.smooth_y - offset_y;
                    canvas.draw_soft_disc(
                        hx,
                        hy,
                        22.0 * settings.size,
                        color,
                        alpha * 0.26 * head_fade,
                    );
                    canvas.draw_soft_disc(
                        hx,
                        hy,
                        10.0 * settings.size,
                        core_color,
                        alpha * 0.85 * head_fade,
                    );
                }
            }
            CursorEffectKind::StardustSparkles => {
                for p in &self.particles {
                    let frac = (p.life / p.max_life).clamp(0.0, 1.0);
                    canvas.draw_sparkle(
                        p.x - offset_x,
                        p.y - offset_y,
                        p.size,
                        color,
                        alpha * frac,
                    );
                }
            }
            CursorEffectKind::RippleRings => {
                for r in &self.ripples {
                    let frac = (r.life / r.max_life).clamp(0.0, 1.0);
                    canvas.draw_ring(
                        r.x - offset_x,
                        r.y - offset_y,
                        r.radius,
                        2.5 * settings.size,
                        color,
                        alpha * frac,
                    );
                }
            }
            CursorEffectKind::PulseHalo => {
                let breathe = 1.0 + 0.14 * self.pulse_phase.sin() + 0.65 * self.pulse_boost;
                let base_r = 24.0 * settings.size * breathe;
                let fade = if self.idle_time > 1.2 {
                    (1.0 - (self.idle_time - 1.2) / 0.8).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if fade > 0.01 {
                    canvas.draw_soft_disc(
                        self.cursor_x - offset_x,
                        self.cursor_y - offset_y,
                        base_r,
                        color,
                        alpha * 0.25 * fade,
                    );
                    canvas.draw_ring(
                        self.cursor_x - offset_x,
                        self.cursor_y - offset_y,
                        base_r,
                        2.6 * settings.size,
                        color,
                        alpha * 0.85 * fade,
                    );
                }
                for r in &self.ripples {
                    let frac = (r.life / r.max_life).clamp(0.0, 1.0);
                    canvas.draw_ring(
                        r.x - offset_x,
                        r.y - offset_y,
                        r.radius,
                        2.0 * settings.size,
                        color,
                        alpha * frac,
                    );
                }
            }
            CursorEffectKind::FloatingOrbs => {
                for p in &self.particles {
                    let frac = (p.life / p.max_life).clamp(0.0, 1.0);
                    canvas.draw_soft_disc(
                        p.x - offset_x,
                        p.y - offset_y,
                        p.size,
                        color,
                        alpha * frac * 0.75,
                    );
                }
            }
            CursorEffectKind::MiniConstellation => {
                let max_link_dist = 82.0 * settings.size;
                for i in 0..self.particles.len() {
                    let a = &self.particles[i];
                    let fa = (a.life / a.max_life).clamp(0.0, 1.0);
                    for b in &self.particles[i + 1..] {
                        let dx = b.x - a.x;
                        let dy = b.y - a.y;
                        let d = (dx * dx + dy * dy).sqrt();
                        if d < max_link_dist {
                            let fb = (b.life / b.max_life).clamp(0.0, 1.0);
                            let line_a = (1.0 - d / max_link_dist) * fa.min(fb) * alpha * 0.65;
                            canvas.draw_line(
                                a.x - offset_x,
                                a.y - offset_y,
                                b.x - offset_x,
                                b.y - offset_y,
                                color,
                                line_a,
                            );
                        }
                    }
                    canvas.draw_soft_disc(
                        a.x - offset_x,
                        a.y - offset_y,
                        a.size,
                        color,
                        alpha * fa,
                    );
                }
            }
            CursorEffectKind::MagneticOrbit => {
                let fade = if self.idle_time > 1.2 {
                    (1.0 - (self.idle_time - 1.2) / 0.8).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if fade > 0.01 {
                    let cx = self.smooth_x - offset_x;
                    let cy = self.smooth_y - offset_y;
                    let orbit_r = 24.0 * settings.size;
                    let stretch_x = (self.vel_x * 0.45).clamp(-22.0, 22.0);
                    let stretch_y = (self.vel_y * 0.45).clamp(-22.0, 22.0);
                    for i in 0..4 {
                        let base_a = self.orbit_phase + (i as f32) * std::f32::consts::FRAC_PI_2;
                        let ox = cx + base_a.cos() * orbit_r;
                        let oy = cy + base_a.sin() * orbit_r;
                        let tail_a = base_a - 0.55;
                        let tx = cx + tail_a.cos() * orbit_r - stretch_x;
                        let ty = cy + tail_a.sin() * orbit_r - stretch_y;
                        let dot_col = if i % 2 == 0 { color } else { alt_color };
                        canvas.draw_soft_capsule(
                            tx,
                            ty,
                            ox,
                            oy,
                            1.5 * settings.size,
                            4.5 * settings.size,
                            dot_col,
                            alpha * 0.45 * fade,
                        );
                        canvas.draw_soft_disc(
                            ox,
                            oy,
                            5.5 * settings.size,
                            core_color,
                            alpha * 0.9 * fade,
                        );
                    }
                }
            }
            CursorEffectKind::ElectricArc => {
                for b in &self.bolts {
                    let frac = (b.life / b.max_life).clamp(0.0, 1.0);
                    for w in 0..4 {
                        let (x0, y0) = b.pts[w];
                        let (x1, y1) = b.pts[w + 1];
                        canvas.draw_soft_capsule(
                            x0 - offset_x,
                            y0 - offset_y,
                            x1 - offset_x,
                            y1 - offset_y,
                            3.2 * settings.size,
                            3.2 * settings.size,
                            color,
                            alpha * frac * 0.4,
                        );
                        canvas.draw_line(
                            x0 - offset_x,
                            y0 - offset_y,
                            x1 - offset_x,
                            y1 - offset_y,
                            0xFFFFFF,
                            alpha * frac * 0.95,
                        );
                    }
                }
            }
            CursorEffectKind::PetalDrift => {
                for p in &self.particles {
                    let frac = (p.life / p.max_life).clamp(0.0, 1.0);
                    let col = if p.tint_shift { alt_color } else { color };
                    canvas.draw_petal(
                        p.x - offset_x,
                        p.y - offset_y,
                        p.size,
                        p.angle,
                        col,
                        alpha * frac * 0.85,
                    );
                }
            }
            CursorEffectKind::AuroraMist => {
                for p in &self.particles {
                    let frac = (p.life / p.max_life).clamp(0.0, 1.0);
                    let col = if p.tint_shift { alt_color } else { color };
                    canvas.draw_soft_disc(
                        p.x - offset_x,
                        p.y - offset_y,
                        p.size,
                        col,
                        alpha * frac * 0.34,
                    );
                }
            }
        }
    }
}

fn catmull_rom(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * p1)
        + (-p0 + p2) * t
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3)
}

fn brighten_rgb(rgb: u32, amount: f32) -> u32 {
    let r = ((rgb >> 16) & 0xFF) as f32;
    let g = ((rgb >> 8) & 0xFF) as f32;
    let b = (rgb & 0xFF) as f32;
    let nr = (r + (255.0 - r) * amount).round().clamp(0.0, 255.0) as u32;
    let ng = (g + (255.0 - g) * amount).round().clamp(0.0, 255.0) as u32;
    let nb = (b + (255.0 - b) * amount).round().clamp(0.0, 255.0) as u32;
    (nr << 16) | (ng << 8) | nb
}

fn complementary_tint(rgb: u32) -> u32 {
    let r = (rgb >> 16) & 0xFF;
    let g = (rgb >> 8) & 0xFF;
    let b = rgb & 0xFF;
    // Rotate channels smoothly for dual-tint Aurora/Petal/Orbit accents
    ((g / 2 + 40) << 16) | ((b / 2 + 100).min(255) << 8) | (r / 2 + 110).min(255)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_ten_effects_render_and_idle_cleanly() {
        let mut canvas = Canvas::new(200, 140);
        for kind in CursorEffectKind::ALL {
            let mut settings = CursorSettings::default();
            settings.set_effect(kind);
            let mut engine = EffectEngine::new(42);
            engine.on_pointer_move(30.0, 40.0, &settings);
            engine.on_pointer_move(95.0, 75.0, &settings);
            engine.on_pointer_move(145.0, 50.0, &settings);
            engine.on_click(145.0, 50.0, &settings);
            engine.update(0.016, &settings);
            canvas.clear(0);
            engine.render(&mut canvas, &settings, 0.0, 0.0);

            let has_pixels = canvas.pixels.iter().any(|&p| p != 0);
            if kind == CursorEffectKind::None {
                assert!(!has_pixels);
                assert!(engine.is_idle(&settings));
            } else {
                assert!(has_pixels, "expected rendered pixels for {kind:?}");
            }

            for _ in 0..180 {
                engine.update(0.05, &settings);
            }
            assert!(
                engine.is_idle(&settings),
                "expected idle after fade for {kind:?}"
            );
        }
    }

    #[test]
    fn glow_trail_ring_buffer_wraps_and_interpolates_smoothly() {
        let mut settings = CursorSettings::default();
        settings.set_effect(CursorEffectKind::GlowTrail);
        let mut engine = EffectEngine::new(7);

        // Rapid sweep exceeding TRAIL_CAP (64) to verify ring wrap & spline continuity
        for i in 0..100 {
            let x = (i as f32) * 14.0;
            let y = 50.0 + ((i as f32) * 0.2).sin() * 25.0;
            engine.on_pointer_move(x, y, &settings);
        }
        assert_eq!(engine.trail_len, TRAIL_CAP);

        let mut canvas = Canvas::new(400, 120);
        canvas.clear(0);
        engine.render(&mut canvas, &settings, 1000.0, 0.0);
        assert!(canvas.pixels.iter().any(|&p| p != 0));
    }
}
