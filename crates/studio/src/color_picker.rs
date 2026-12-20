use std::time::Duration;

use eframe::egui::{
    self, Align, Color32, FontId, Id, Layout, Mesh, Pos2, Rect, Sense, Stroke, StrokeKind,
    TextEdit, Ui, pos2, vec2,
};
use nivox_shared::{format_hex_rgb, parse_hex_rgb};
use windows::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{GetDC, GetPixel, ReleaseDC},
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON},
        WindowsAndMessaging::GetCursorPos,
    },
};

use crate::style::{EDGE, MUTED, TEXT};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ChannelMode {
    #[default]
    Rgb,
    Hsv,
}

#[derive(Clone, Debug)]
struct PickerState {
    hsv: [f32; 3],
    mode: ChannelMode,
    hex_buf: String,
    last_rgb: [u8; 3],
}

impl PickerState {
    fn from_rgb(rgb: [u8; 3]) -> Self {
        Self {
            hsv: rgb_to_hsv(rgb),
            mode: ChannelMode::Rgb,
            hex_buf: format_hex_rgb(rgb),
            last_rgb: rgb,
        }
    }
}

#[derive(Clone, Debug)]
pub struct EyedropperSession {
    pub target_id: Id,
    pub original: [u8; 3],
    pub armed: bool,
    pub current: [u8; 3],
}

/// Draw a full-viewport click-shield over Studio while an eyedropper pick is active
/// so clicking a color inside Studio never activates buttons or sliders underneath.
pub fn draw_eyedropper_overlay(ctx: &egui::Context, session: &Option<EyedropperSession>) {
    let Some(active) = session.as_ref() else {
        return;
    };
    let screen = ctx.content_rect();
    egui::Area::new(Id::from(ctx.viewport_id()).with("nivox-eyedropper-shield"))
        .order(egui::Order::Tooltip)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let resp = ui
                .allocate_exact_size(screen.size(), Sense::click_and_drag())
                .1;
            let _ = resp.on_hover_cursor(egui::CursorIcon::Crosshair);
            if let Some(pointer) = ctx.pointer_hover_pos() {
                let c = active.current;
                let hex = format_hex_rgb(c);
                let pill = Rect::from_min_size(
                    pos2(
                        (pointer.x + 16.0).min(screen.right() - 188.0),
                        (pointer.y + 18.0).min(screen.bottom() - 34.0),
                    ),
                    vec2(178.0, 26.0),
                );
                ui.painter().rect(
                    pill,
                    6,
                    Color32::from_rgb(26, 23, 40),
                    Stroke::new(1.0, Color32::from_rgb(176, 128, 255)),
                    StrokeKind::Inside,
                );
                let swatch = Rect::from_min_size(
                    pos2(pill.left() + 5.0, pill.top() + 5.0),
                    vec2(16.0, 16.0),
                );
                ui.painter().rect(
                    swatch,
                    3,
                    Color32::from_rgb(c[0], c[1], c[2]),
                    Stroke::new(1.0, Color32::WHITE),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    pos2(swatch.right() + 6.0, pill.center().y),
                    egui::Align2::LEFT_CENTER,
                    format!("{hex} · Click · Esc"),
                    FontId::proportional(11.5),
                    TEXT,
                );
            }
        });
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ColorPickResult {
    pub changed: bool,
    pub committed: bool,
}

/// Shared WinUI-style color swatch trigger + eyedropper + full HSV/RGB spectrum popup.
pub fn show_color_picker(
    ui: &mut Ui,
    id_source: impl std::hash::Hash + std::fmt::Debug,
    rgb: &mut [u8; 3],
    eyedropper: &mut Option<EyedropperSession>,
) -> ColorPickResult {
    let picker_id = ui.make_persistent_id(id_source);
    let mut result = ColorPickResult::default();

    // Handle active screen eyedropper capture if targeting this control.
    if let Some(active) = eyedropper
        && active.target_id == picker_id
    {
        ui.ctx().request_repaint_after(Duration::from_millis(16));
        match poll_eyedropper(active) {
            EyedropperTick::Hover(sampled) => {
                active.current = sampled;
                if *rgb != sampled {
                    *rgb = sampled;
                    sync_picker_state(ui.ctx(), picker_id, *rgb);
                    result.changed = true;
                }
            }
            EyedropperTick::Picked(sampled) => {
                active.current = sampled;
                *rgb = sampled;
                sync_picker_state(ui.ctx(), picker_id, *rgb);
                *eyedropper = None;
                result.changed = true;
                result.committed = true;
            }
            EyedropperTick::Canceled => {
                *rgb = active.original;
                sync_picker_state(ui.ctx(), picker_id, *rgb);
                *eyedropper = None;
                result.changed = true;
                result.committed = true;
            }
        }
    }

    let swatch_color = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    let mut trigger_resp: Option<egui::Response> = None;
    let mut eye_clicked = false;
    let is_dropping = eyedropper
        .as_ref()
        .is_some_and(|e| e.target_id == picker_id);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (rect, resp) = ui.allocate_exact_size(vec2(58.0, 26.0), Sense::click());
        let stroke_col = if resp.hovered() || resp.has_focus() {
            Color32::from_rgb(176, 128, 255)
        } else {
            EDGE
        };
        ui.painter().rect(
            rect,
            6,
            Color32::from_rgb(38, 35, 56),
            Stroke::new(1.0, stroke_col),
            StrokeKind::Inside,
        );
        let fill_rect = Rect::from_min_max(
            pos2(rect.left() + 4.0, rect.top() + 4.0),
            pos2(rect.right() - 18.0, rect.bottom() - 4.0),
        );
        ui.painter().rect(
            fill_rect,
            4,
            swatch_color,
            Stroke::new(1.0, Color32::from_black_alpha(95)),
            StrokeKind::Inside,
        );
        // Compact downward chevron on the right side of the trigger.
        let cx = rect.right() - 9.5;
        let cy = rect.center().y;
        ui.painter().add(egui::Shape::closed_line(
            vec![
                pos2(cx - 3.5, cy - 1.5),
                pos2(cx + 3.5, cy - 1.5),
                pos2(cx, cy + 2.5),
            ],
            Stroke::new(1.0, MUTED),
        ));

        let (eye_rect, eye_resp) = ui
            .allocate_exact_size(vec2(26.0, 26.0), Sense::click())
            .on_hover_text_pair("Pick color from screen (Esc to cancel)");
        let eye_bg = if is_dropping {
            Color32::from_rgb(112, 51, 193)
        } else if eye_resp.hovered() {
            Color32::from_rgb(52, 48, 76)
        } else {
            Color32::from_rgb(38, 35, 56)
        };
        ui.painter().rect(
            eye_rect,
            6,
            eye_bg,
            Stroke::new(
                1.0,
                if is_dropping {
                    Color32::from_rgb(190, 145, 255)
                } else {
                    EDGE
                },
            ),
            StrokeKind::Inside,
        );
        paint_eyedropper_icon(ui.painter(), eye_rect.center(), TEXT);
        if eye_resp.clicked() {
            eye_clicked = true;
        }
        trigger_resp = Some(resp);
    });

    if eye_clicked {
        if is_dropping {
            *eyedropper = None;
        } else {
            *eyedropper = Some(EyedropperSession {
                target_id: picker_id,
                original: *rgb,
                armed: false,
                current: *rgb,
            });
        }
    }

    let Some(trigger_resp) = trigger_resp else {
        return result;
    };
    let popup = egui::Popup::from_toggle_button_response(&trigger_resp)
        .id(picker_id.with("popup"))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);

    let was_open = popup.is_open();
    let popup_res = popup.show(|ui| {
        ui.set_width(272.0);
        let frame = egui::Frame::new()
            .fill(Color32::from_rgb(28, 25, 42))
            .stroke(Stroke::new(1.0, EDGE))
            .corner_radius(10)
            .inner_margin(10);
        frame.show(ui, |ui| {
            let mut state = ui.data_mut(|d| {
                d.get_temp::<PickerState>(picker_id)
                    .unwrap_or_else(|| PickerState::from_rgb(*rgb))
            });
            if state.last_rgb != *rgb {
                state.hsv = rgb_to_hsv(*rgb);
                state.hex_buf = format_hex_rgb(*rgb);
                state.last_rgb = *rgb;
            }

            let mut local_changed = false;
            let mut local_committed = false;

            // 1. Top row: 2D Rainbow Spectrum Square (Hue x Sat) + Vertical Live Preview Bar.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let spec_size = vec2(204.0, 188.0);
                let (spec_rect, spec_resp) =
                    ui.allocate_exact_size(spec_size, Sense::click_and_drag());
                paint_spectrum_square(ui.painter(), spec_rect);
                if (spec_resp.dragged() || spec_resp.clicked())
                    && let Some(pointer) = spec_resp.interact_pointer_pos()
                {
                    let u = ((pointer.x - spec_rect.left()) / spec_rect.width()).clamp(0.0, 1.0);
                    let v = ((pointer.y - spec_rect.top()) / spec_rect.height()).clamp(0.0, 1.0);
                    state.hsv[0] = u * 360.0;
                    state.hsv[1] = 1.0 - v;
                    local_changed = true;
                }
                if spec_resp.drag_stopped() || spec_resp.clicked() {
                    local_committed = true;
                }
                // Selector handle on spectrum square.
                let hx =
                    spec_rect.left() + (state.hsv[0] / 360.0).clamp(0.0, 1.0) * spec_rect.width();
                let hy =
                    spec_rect.top() + (1.0 - state.hsv[1].clamp(0.0, 1.0)) * spec_rect.height();
                let handle_pos = pos2(hx, hy);
                let sample_col = Color32::from_rgb(
                    hsv_to_rgb([state.hsv[0], state.hsv[1], 1.0])[0],
                    hsv_to_rgb([state.hsv[0], state.hsv[1], 1.0])[1],
                    hsv_to_rgb([state.hsv[0], state.hsv[1], 1.0])[2],
                );
                ui.painter().circle_filled(handle_pos, 7.0, sample_col);
                ui.painter()
                    .circle_stroke(handle_pos, 7.0, Stroke::new(2.0, Color32::WHITE));
                ui.painter().circle_stroke(
                    handle_pos,
                    8.2,
                    Stroke::new(1.0, Color32::from_black_alpha(180)),
                );

                // Right vertical preview bar.
                let bar_rect = ui.allocate_exact_size(vec2(38.0, 188.0), Sense::hover()).0;
                let live_rgb = hsv_to_rgb(state.hsv);
                ui.painter().rect(
                    bar_rect,
                    6,
                    Color32::from_rgb(live_rgb[0], live_rgb[1], live_rgb[2]),
                    Stroke::new(1.0, Color32::from_white_alpha(45)),
                    StrokeKind::Inside,
                );
            });

            ui.add_space(10.0);

            // 2. Horizontal Value / Brightness Slider (#000000 -> pure hue/sat).
            let (val_rect, val_resp) =
                ui.allocate_exact_size(vec2(252.0, 16.0), Sense::click_and_drag());
            let max_val_rgb = hsv_to_rgb([state.hsv[0], state.hsv[1], 1.0]);
            paint_value_slider(ui.painter(), val_rect, max_val_rgb);
            if (val_resp.dragged() || val_resp.clicked())
                && let Some(pointer) = val_resp.interact_pointer_pos()
            {
                state.hsv[2] = ((pointer.x - val_rect.left()) / val_rect.width()).clamp(0.0, 1.0);
                local_changed = true;
            }
            if val_resp.drag_stopped() || val_resp.clicked() {
                local_committed = true;
            }
            let vx = val_rect.left() + state.hsv[2].clamp(0.0, 1.0) * val_rect.width();
            let v_center = pos2(vx, val_rect.center().y);
            let cur_rgb = hsv_to_rgb(state.hsv);
            ui.painter().circle_filled(
                v_center,
                8.0,
                Color32::from_rgb(cur_rgb[0], cur_rgb[1], cur_rgb[2]),
            );
            ui.painter()
                .circle_stroke(v_center, 8.0, Stroke::new(2.0, Color32::WHITE));
            ui.painter().circle_stroke(
                v_center,
                9.0,
                Stroke::new(1.0, Color32::from_black_alpha(180)),
            );

            ui.add_space(10.0);

            // Update hex buffer when slider/spectrum moved.
            if local_changed {
                let new_rgb = hsv_to_rgb(state.hsv);
                *rgb = new_rgb;
                state.last_rgb = new_rgb;
                state.hex_buf = format_hex_rgb(new_rgb);
            }

            // 3. Mode toggle pills (RGB / HSV) + editable #RRGGBB Hex box.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (mode, label) in [(ChannelMode::Rgb, "RGB"), (ChannelMode::Hsv, "HSV")] {
                    let active = state.mode == mode;
                    let fill = if active {
                        Color32::from_rgb(103, 47, 179)
                    } else {
                        Color32::from_rgb(38, 35, 56)
                    };
                    let stroke = Stroke::new(
                        1.0,
                        if active {
                            Color32::from_rgb(176, 128, 255)
                        } else {
                            EDGE
                        },
                    );
                    let btn = egui::Button::new(egui::RichText::new(label).size(12.0).color(TEXT))
                        .fill(fill)
                        .stroke(stroke)
                        .min_size(vec2(57.0, 26.0))
                        .corner_radius(6);
                    if ui.add(btn).clicked() {
                        state.mode = mode;
                    }
                }
                ui.add_space(4.0);
                let hex_edit = ui.add(
                    TextEdit::singleline(&mut state.hex_buf)
                        .desired_width(114.0)
                        .font(FontId::monospace(12.5)),
                );
                if hex_edit.changed()
                    && let Some(parsed) = parse_hex_rgb(&state.hex_buf)
                {
                    *rgb = parsed;
                    state.hsv = rgb_to_hsv(parsed);
                    state.last_rgb = parsed;
                    local_changed = true;
                }
                if hex_edit.lost_focus() {
                    if let Some(parsed) = parse_hex_rgb(&state.hex_buf) {
                        *rgb = parsed;
                        state.hsv = rgb_to_hsv(parsed);
                        state.last_rgb = parsed;
                        state.hex_buf = format_hex_rgb(parsed);
                        local_changed = true;
                        local_committed = true;
                    } else {
                        state.hex_buf = format_hex_rgb(*rgb);
                    }
                }
            });

            ui.add_space(8.0);

            // 4. Stacked Numeric Channel Rows.
            match state.mode {
                ChannelMode::Rgb => {
                    let labels = ["Red", "Green", "Blue"];
                    for (idx, label) in labels.into_iter().enumerate() {
                        let mut val = i32::from((*rgb)[idx]);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 12.0;
                            let drag = ui.add_sized(
                                [120.0, 26.0],
                                egui::DragValue::new(&mut val).range(0..=255).speed(1),
                            );
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.label(egui::RichText::new(label).size(12.5).color(TEXT));
                            });
                            if drag.changed() {
                                (*rgb)[idx] = val.clamp(0, 255) as u8;
                                state.hsv = rgb_to_hsv(*rgb);
                                state.last_rgb = *rgb;
                                state.hex_buf = format_hex_rgb(*rgb);
                                local_changed = true;
                            }
                            if drag.drag_stopped() || drag.lost_focus() {
                                local_committed = true;
                            }
                        });
                        if idx < 2 {
                            ui.add_space(4.0);
                        }
                    }
                }
                ChannelMode::Hsv => {
                    let specs = [
                        ("Hue", 0i32, 360i32, state.hsv[0].round() as i32),
                        ("Saturation", 0, 100, (state.hsv[1] * 100.0).round() as i32),
                        ("Value", 0, 100, (state.hsv[2] * 100.0).round() as i32),
                    ];
                    for (idx, (label, min_v, max_v, mut val)) in specs.into_iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 12.0;
                            let drag = ui.add_sized(
                                [120.0, 26.0],
                                egui::DragValue::new(&mut val).range(min_v..=max_v).speed(1),
                            );
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.label(egui::RichText::new(label).size(12.5).color(TEXT));
                            });
                            if drag.changed() {
                                match idx {
                                    0 => state.hsv[0] = (val.clamp(0, 360)) as f32,
                                    1 => state.hsv[1] = (val.clamp(0, 100)) as f32 / 100.0,
                                    _ => state.hsv[2] = (val.clamp(0, 100)) as f32 / 100.0,
                                }
                                let next = hsv_to_rgb(state.hsv);
                                *rgb = next;
                                state.last_rgb = next;
                                state.hex_buf = format_hex_rgb(next);
                                local_changed = true;
                            }
                            if drag.drag_stopped() || drag.lost_focus() {
                                local_committed = true;
                            }
                        });
                        if idx < 2 {
                            ui.add_space(4.0);
                        }
                    }
                }
            }

            ui.data_mut(|d| d.insert_temp(picker_id, state));
            if local_changed {
                result.changed = true;
            }
            if local_committed {
                result.committed = true;
            }
        });
    });

    if was_open && popup_res.is_none() {
        result.committed = true;
    }

    result
}

trait ResponsePairExt {
    fn on_hover_text_pair(self, text: &str) -> Self;
}

impl ResponsePairExt for (Rect, egui::Response) {
    fn on_hover_text_pair(self, text: &str) -> Self {
        (self.0, self.1.on_hover_text(text))
    }
}

fn sync_picker_state(ctx: &egui::Context, picker_id: Id, rgb: [u8; 3]) {
    ctx.data_mut(|d| {
        if let Some(mut state) = d.get_temp::<PickerState>(picker_id) {
            state.hsv = rgb_to_hsv(rgb);
            state.hex_buf = format_hex_rgb(rgb);
            state.last_rgb = rgb;
            d.insert_temp(picker_id, state);
        }
    });
}

enum EyedropperTick {
    Hover([u8; 3]),
    Picked([u8; 3]),
    Canceled,
}

fn poll_eyedropper(session: &mut EyedropperSession) -> EyedropperTick {
    // SAFETY: Read-only key state and desktop pixel query; HDC is released immediately.
    unsafe {
        let esc = (GetAsyncKeyState(i32::from(VK_ESCAPE.0)) as u16 & 0x8000) != 0;
        if esc {
            return EyedropperTick::Canceled;
        }
        let lbtn = (GetAsyncKeyState(i32::from(VK_LBUTTON.0)) as u16 & 0x8000) != 0;
        if !session.armed {
            if !lbtn {
                session.armed = true;
            }
            return EyedropperTick::Hover(session.original);
        }
        let sampled = sample_screen_pixel().unwrap_or(session.original);
        if lbtn {
            EyedropperTick::Picked(sampled)
        } else {
            EyedropperTick::Hover(sampled)
        }
    }
}

fn sample_screen_pixel() -> Option<[u8; 3]> {
    let mut pt = POINT::default();
    // SAFETY: `pt` is stack-allocated and `GetDC(None)` is balanced by `ReleaseDC(None, hdc)`.
    unsafe {
        GetCursorPos(&mut pt).ok()?;
        let hdc = GetDC(None);
        if hdc.is_invalid() {
            return None;
        }
        let colorref = GetPixel(hdc, pt.x, pt.y);
        let _ = ReleaseDC(None, hdc);
        if colorref.0 == u32::MAX {
            return None;
        }
        let r = (colorref.0 & 0xFF) as u8;
        let g = ((colorref.0 >> 8) & 0xFF) as u8;
        let b = ((colorref.0 >> 16) & 0xFF) as u8;
        Some([r, g, b])
    }
}

fn paint_spectrum_square(painter: &egui::Painter, rect: Rect) {
    const H_STEPS: usize = 36;
    const V_STEPS: usize = 16;
    let mut mesh = Mesh::default();
    for j in 0..=V_STEPS {
        let v = j as f32 / V_STEPS as f32;
        let sat = 1.0 - v;
        let y = rect.top() + v * rect.height();
        for i in 0..=H_STEPS {
            let u = i as f32 / H_STEPS as f32;
            let hue = u * 360.0;
            let x = rect.left() + u * rect.width();
            let [r, g, b] = hsv_to_rgb([hue, sat, 1.0]);
            mesh.colored_vertex(pos2(x, y), Color32::from_rgb(r, g, b));
            if i < H_STEPS && j < V_STEPS {
                let row = H_STEPS as u32 + 1;
                let a = j as u32 * row + i as u32;
                let b_idx = a + 1;
                let c = a + row;
                let d = c + 1;
                mesh.add_triangle(a, b_idx, d);
                mesh.add_triangle(a, d, c);
            }
        }
    }
    painter.add(egui::Shape::mesh(mesh));
    painter.rect_stroke(
        rect,
        4,
        Stroke::new(1.0, Color32::from_white_alpha(35)),
        StrokeKind::Inside,
    );
}

fn paint_value_slider(painter: &egui::Painter, rect: Rect, top_rgb: [u8; 3]) {
    let mut mesh = Mesh::default();
    let left_col = Color32::BLACK;
    let right_col = Color32::from_rgb(top_rgb[0], top_rgb[1], top_rgb[2]);
    let bar = Rect::from_min_max(
        pos2(rect.left(), rect.center().y - 5.0),
        pos2(rect.right(), rect.center().y + 5.0),
    );
    mesh.colored_vertex(bar.left_top(), left_col);
    mesh.colored_vertex(bar.right_top(), right_col);
    mesh.colored_vertex(bar.left_bottom(), left_col);
    mesh.colored_vertex(bar.right_bottom(), right_col);
    mesh.add_triangle(0, 1, 3);
    mesh.add_triangle(0, 3, 2);
    painter.add(egui::Shape::mesh(mesh));
    painter.rect_stroke(
        bar,
        5,
        Stroke::new(1.0, Color32::from_white_alpha(40)),
        StrokeKind::Inside,
    );
}

fn paint_eyedropper_icon(painter: &egui::Painter, center: Pos2, color: Color32) {
    let stroke = Stroke::new(1.3, color);
    painter.line_segment(
        [
            pos2(center.x - 4.5, center.y + 4.5),
            pos2(center.x + 2.5, center.y - 2.5),
        ],
        stroke,
    );
    painter.line_segment(
        [
            pos2(center.x + 0.5, center.y - 4.5),
            pos2(center.x + 4.5, center.y - 0.5),
        ],
        stroke,
    );
    painter.circle_filled(pos2(center.x + 3.5, center.y - 3.5), 2.1, color);
    painter.line_segment(
        [
            pos2(center.x - 5.0, center.y + 5.0),
            pos2(center.x - 3.0, center.y + 5.0),
        ],
        stroke,
    );
}

pub fn rgb_to_hsv(rgb: [u8; 3]) -> [f32; 3] {
    let r = f32::from(rgb[0]) / 255.0;
    let g = f32::from(rgb[1]) / 255.0;
    let b = f32::from(rgb[2]) / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let h = if delta <= 1e-6 {
        0.0
    } else if (max - r).abs() <= 1e-6 {
        60.0 * (((g - b) / delta).rem_euclid(6.0))
    } else if (max - g).abs() <= 1e-6 {
        60.0 * (((b - r) / delta) + 2.0)
    } else {
        60.0 * (((r - g) / delta) + 4.0)
    };
    let s = if max <= 1e-6 { 0.0 } else { delta / max };
    [h, s, max]
}

pub fn hsv_to_rgb(hsv: [f32; 3]) -> [u8; 3] {
    let h = hsv[0].rem_euclid(360.0);
    let s = hsv[1].clamp(0.0, 1.0);
    let v = hsv[2].clamp(0.0, 1.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    [
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_hsv_roundtrip_preserves_colors() {
        for sample in [
            [0x8D, 0x8F, 0x9F],
            [0x9C, 0x5A, 0xFF],
            [0xCC, 0x7A, 0x3D],
            [0xFE, 0xFE, 0xFE],
            [0x00, 0x00, 0x00],
            [0xFF, 0x00, 0x7F],
        ] {
            let back = hsv_to_rgb(rgb_to_hsv(sample));
            for i in 0..3 {
                assert!(sample[i].abs_diff(back[i]) <= 1);
            }
        }
    }
}
