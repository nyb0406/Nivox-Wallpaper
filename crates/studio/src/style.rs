use eframe::egui::{
    self, Align, Align2, Color32, FontFamily, FontId, Image, Layout, Mesh, Painter, Pos2, Rect,
    Response, Sense, Stroke, StrokeKind, TextWrapMode, Ui, UiBuilder, Vec2, pos2, vec2,
};

pub const TEXT: Color32 = Color32::from_rgb(247, 245, 253);
pub const MUTED: Color32 = Color32::from_rgb(169, 169, 189);
pub const EDGE: Color32 = Color32::from_rgb(65, 61, 87);
pub const ACCENT: Color32 = Color32::from_rgb(156, 90, 255);
const HOVER: Color32 = Color32::from_rgba_premultiplied(18, 18, 18, 18);

pub fn style(ctx: &egui::Context) {
    if let Some(windows) = std::env::var_os("WINDIR")
        && let Ok(font) = std::fs::read(std::path::PathBuf::from(windows).join("Fonts/segoeui.ttf"))
    {
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "Segoe UI".into(),
            std::sync::Arc::new(egui::FontData::from_owned(font)),
        );
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "Segoe UI".into());
        ctx.set_fonts(fonts);
    }
    let mut value = (*ctx.global_style()).clone();
    value.visuals = egui::Visuals::dark();
    value.visuals.override_text_color = Some(TEXT);
    value.visuals.panel_fill = Color32::TRANSPARENT;
    value.visuals.window_fill = Color32::from_rgb(28, 25, 42);
    value.visuals.extreme_bg_color = Color32::from_rgb(27, 25, 39);
    value.visuals.selection.bg_fill = Color32::from_rgb(112, 51, 193);
    value.visuals.widgets.inactive.bg_fill = Color32::from_rgb(39, 36, 56);
    value.visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(39, 36, 56);
    value.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, EDGE);
    value.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    value.visuals.slider_trailing_fill = true;
    value.spacing.item_spacing = vec2(8.0, 8.0);
    value.spacing.button_padding = vec2(9.0, 5.0);
    value.spacing.slider_width = 115.0;
    ctx.set_global_style(value);
}

pub fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::from_min_size(pos2(x, y), vec2(w, h))
}

pub fn text(painter: &Painter, at: Pos2, align: Align2, label: &str, size: f32, color: Color32) {
    painter.text(
        at,
        align,
        label,
        FontId::new(size, FontFamily::Proportional),
        color,
    );
}

pub fn clipped_text(painter: &Painter, r: Rect, label: &str, size: f32, color: Color32) {
    let galley = painter.layout_job(egui::text::LayoutJob {
        wrap: egui::text::TextWrapping {
            max_width: r.width(),
            max_rows: 1,
            break_anywhere: true,
            overflow_character: Some('…'),
        },
        ..egui::text::LayoutJob::simple_singleline(label.into(), FontId::proportional(size), color)
    });
    painter.galley(
        pos2(r.left(), r.center().y - galley.size().y * 0.5),
        galley,
        color,
    );
}

pub fn background(p: &Painter, r: Rect, nav: Rect, inspector: Rect, header: Rect) {
    let mesh_color = |x: f32, y: f32| {
        let blobs = [
            (0.15, 0.57, 23.0, [17.0, 8.0, 34.0]),
            (0.77, 0.13, 29.0, [17.0, 7.0, 28.0]),
            (0.82, 0.95, 19.0, [10.0, 7.0, 31.0]),
        ];
        let mut rgb = [16.0, 17.0, 28.0];
        for (cx, cy, falloff, shade) in blobs {
            let glow = (-(f32::powi(x - cx, 2) + f32::powi(y - cy, 2)) * falloff).exp();
            for i in 0..3 {
                rgb[i] += shade[i] * glow;
            }
        }
        Color32::from_rgba_unmultiplied(rgb[0] as u8, rgb[1] as u8, rgb[2] as u8, 235)
    };
    let mut mesh = Mesh::default();
    const STEPS: u32 = 12;
    for j in 0..=STEPS {
        for i in 0..=STEPS {
            let (x, y) = (i as f32 / STEPS as f32, j as f32 / STEPS as f32);
            mesh.colored_vertex(r.min + r.size() * vec2(x, y), mesh_color(x, y));
            if i < STEPS && j < STEPS {
                let index = j * (STEPS + 1) + i;
                mesh.add_triangle(index, index + 1, index + STEPS + 1);
                mesh.add_triangle(index + 1, index + STEPS + 2, index + STEPS + 1);
            }
        }
    }
    p.add(egui::Shape::mesh(mesh));
    p.rect_filled(nav, 0.0, Color32::from_white_alpha(8));
    p.rect_filled(inspector, 0.0, Color32::from_white_alpha(7));
    p.rect_filled(header, 0.0, Color32::from_black_alpha(68));
    let divider = Stroke::new(1.0, Color32::from_white_alpha(33));
    p.line_segment([header.left_bottom(), header.right_bottom()], divider);
    p.line_segment([nav.right_top(), nav.right_bottom()], divider);
    p.line_segment([inspector.left_top(), inspector.left_bottom()], divider);
}

pub fn panel(p: &Painter, r: Rect, radius: u8) {
    p.rect(
        r,
        radius,
        Color32::from_rgba_unmultiplied(40, 38, 56, 224),
        Stroke::new(1.0, EDGE),
        StrokeKind::Inside,
    );
}

pub fn purple(p: &Painter, r: Rect, radius: u8, quiet: bool) {
    let (from, to) = if quiet {
        ([91, 56, 150], [58, 39, 100])
    } else {
        ([125, 55, 224], [86, 36, 156])
    };
    p.rect_filled(r, radius, Color32::from_rgb(to[0], to[1], to[2]));
    let mut mesh = Mesh::default();
    let corner = radius as f32;
    for step in 0..=10 {
        let v = step as f32 / 10.0;
        let delta = (corner - (v * r.height()).min((1.0 - v) * r.height())).max(0.0);
        let inset = corner - (corner * corner - delta * delta).max(0.0).sqrt();
        let color =
            |channel: usize| (from[channel] as f32 * (1.0 - v) + to[channel] as f32 * v) as u8;
        let color = Color32::from_rgb(color(0), color(1), color(2));
        let y = r.top() + v * r.height();
        mesh.colored_vertex(pos2(r.left() + inset, y), color);
        mesh.colored_vertex(pos2(r.right() - inset, y), color);
        if step < 10 {
            let i = step * 2;
            mesh.add_triangle(i, i + 1, i + 2);
            mesh.add_triangle(i + 1, i + 3, i + 2);
        }
    }
    p.add(egui::Shape::mesh(mesh));
    p.rect_stroke(
        r,
        radius,
        Stroke::new(1.0, Color32::from_white_alpha(35)),
        StrokeKind::Inside,
    );
}

pub fn button(ui: &mut Ui, r: Rect, label: &str, symbol: Option<&str>, tone: Tone) -> Response {
    let response = ui.interact(
        r,
        ui.scope_id().with(("button", label, symbol)),
        Sense::click(),
    );
    let accessible = if label.is_empty() {
        match symbol.unwrap_or_default() {
            "win_minimize" => "Minimize",
            "win_maximize" => "Maximize",
            "win_restore" => "Restore",
            "win_close" => "Close Studio",
            "more_dots" => "Wallpaper options",
            "star_filled" => "Remove from Favorites",
            "star_outline" => "Add to Favorites",
            "play" => "Resume wallpaper",
            "pause" => "Pause wallpaper",
            "volume_high" => "Mute wallpaper",
            "volume_mute" => "Unmute wallpaper",
            _ => "",
        }
    } else {
        label
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, accessible));
    let p = ui.painter();
    let radius = if tone == Tone::Selected { 7 } else { 6 };
    match tone {
        Tone::Primary => purple(p, r, radius, false),
        Tone::Selected => purple(p, r, radius, true),
        Tone::Neutral => panel(p, r, radius),
        Tone::Bare => {}
    }
    if response.hovered() || response.has_focus() {
        p.rect_filled(r, radius, HOVER);
        if tone != Tone::Bare {
            p.rect_stroke(
                r,
                radius,
                Stroke::new(1.0, Color32::from_white_alpha(45)),
                StrokeKind::Inside,
            );
        }
    }
    let size = if tone == Tone::Selected { 15.0 } else { 13.5 };
    let icon_size = if label.is_empty() { 19.0 } else { 15.0 };
    if let Some(symbol) = symbol {
        let width = if label.is_empty() {
            icon_size
        } else {
            p.layout_no_wrap(label.to_string(), FontId::proportional(size), TEXT)
                .size()
                .x
                + icon_size
                + 7.0
        };
        let x = r.center().x - width / 2.0;
        icon(
            ui,
            Rect::from_center_size(
                pos2(x + icon_size / 2.0, r.center().y),
                Vec2::splat(icon_size),
            ),
            symbol,
        );
        if !label.is_empty() {
            text(
                p,
                pos2(x + icon_size + 7.0, r.center().y),
                Align2::LEFT_CENTER,
                label,
                size,
                TEXT,
            );
        }
    } else {
        text(p, r.center(), Align2::CENTER_CENTER, label, size, TEXT);
    }
    response
}

#[derive(Clone, Copy, PartialEq)]
pub enum Tone {
    Primary,
    Selected,
    Neutral,
    Bare,
}

pub fn navigation(ui: &mut Ui, r: Rect, label: &str, symbol: &str, active: bool) -> Response {
    let response = ui.interact(r, ui.scope_id().with(("navigation", label)), Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, active, label));
    if active {
        purple(ui.painter(), r, 7, true);
    }
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(r, 7, HOVER);
        if !active {
            ui.painter().rect_stroke(
                r,
                7,
                Stroke::new(1.0, Color32::from_white_alpha(28)),
                StrokeKind::Inside,
            );
        }
    }
    icon(
        ui,
        rect(r.left() + 12.0, r.center().y - 10.0, 20.0, 20.0),
        symbol,
    );
    text(
        ui.painter(),
        pos2(r.left() + 46.0, r.center().y),
        Align2::LEFT_CENTER,
        label,
        15.5,
        TEXT,
    );
    response
}

pub fn tag(ui: &mut Ui, at: Pos2, label: &str, size: f32) -> f32 {
    let width = ui
        .painter()
        .layout_no_wrap(label.into(), FontId::proportional(size), TEXT)
        .size()
        .x
        + 14.0;
    let r = rect(at.x, at.y, width, 21.0);
    panel(ui.painter(), r, 5);
    text(
        ui.painter(),
        r.center(),
        Align2::CENTER_CENTER,
        label,
        size,
        TEXT,
    );
    width + 6.0
}

pub fn active(p: &Painter, at: Pos2) {
    let r = rect(at.x, at.y, 59.0, 22.0);
    p.rect(
        r,
        6,
        Color32::from_rgb(6, 51, 42),
        Stroke::new(1.0, Color32::from_rgb(16, 112, 81)),
        StrokeKind::Inside,
    );
    p.circle_filled(
        pos2(r.left() + 11.0, r.center().y),
        3.2,
        Color32::from_rgb(53, 222, 138),
    );
    text(
        p,
        pos2(r.left() + 20.0, r.center().y),
        Align2::LEFT_CENTER,
        "Active",
        12.0,
        TEXT,
    );
}

pub fn toggle(ui: &mut Ui, r: Rect, key: &str, selected: bool) -> Response {
    let id = ui.scope_id().with(key);
    let response = ui.interact(r, id, Sense::click()).on_hover_text(key);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, selected, key));
    let animation = ui
        .ctx()
        .animate_bool_with_time(id.with("position"), selected, 0.16);
    let off = Color32::from_rgb(76, 75, 95);
    let fill = egui::lerp(egui::Rgba::from(off)..=egui::Rgba::from(ACCENT), animation);
    ui.painter().rect_filled(r, 10, Color32::from(fill));
    if response.hovered() || response.has_focus() {
        ui.painter().rect_stroke(
            r,
            10,
            Stroke::new(1.0, Color32::from_white_alpha(70)),
            StrokeKind::Inside,
        );
    }
    ui.painter().circle_filled(
        pos2(
            r.left() + 10.0 + (r.width() - 20.0) * animation,
            r.center().y,
        ),
        7.5,
        TEXT,
    );
    response
}

pub fn child(ui: &mut Ui, r: Rect, id: &str) -> Ui {
    let mut child = ui.new_child(
        UiBuilder::new()
            .id_salt(id)
            .max_rect(r)
            .layout(Layout::top_down(Align::Min)),
    );
    child.set_clip_rect(ui.clip_rect().intersect(r));
    child.style_mut().wrap_mode = Some(TextWrapMode::Truncate);
    child
}

pub fn icon(ui: &Ui, r: Rect, name: &str) {
    let bytes: &'static [u8] = match name {
        "library" => include_bytes!("../../../assets/icons/library.svg"),
        "shaders" => include_bytes!("../../../assets/icons/shaders.svg"),
        "gaming" => include_bytes!("../../../assets/icons/gaming.svg"),
        "audio" => include_bytes!("../../../assets/icons/audio.svg"),
        "displays" => include_bytes!("../../../assets/icons/displays.svg"),
        "settings" => include_bytes!("../../../assets/icons/settings.svg"),
        "play" => include_bytes!("../../../assets/icons/play.svg"),
        "pause" => include_bytes!("../../../assets/icons/pause.svg"),
        "volume_high" => include_bytes!("../../../assets/icons/volume_high.svg"),
        "volume_mute" => include_bytes!("../../../assets/icons/volume_mute.svg"),
        "plus" => include_bytes!("../../../assets/icons/plus.svg"),
        "search" => include_bytes!("../../../assets/icons/search.svg"),
        "star_outline" => include_bytes!("../../../assets/icons/star_outline.svg"),
        "star_filled" => include_bytes!("../../../assets/icons/star_filled.svg"),
        "more_dots" => include_bytes!("../../../assets/icons/more_dots.svg"),
        "folder_open" => include_bytes!("../../../assets/icons/folder_open.svg"),
        "trash" => include_bytes!("../../../assets/icons/trash.svg"),
        "check" => include_bytes!("../../../assets/icons/check.svg"),
        "chevron_down" => include_bytes!("../../../assets/icons/chevron_down.svg"),
        "win_minimize" => include_bytes!("../../../assets/icons/win_minimize.svg"),
        "win_maximize" => include_bytes!("../../../assets/icons/win_maximize.svg"),
        "win_restore" => include_bytes!("../../../assets/icons/win_restore.svg"),
        "win_close" => include_bytes!("../../../assets/icons/win_close.svg"),
        "battery" => include_bytes!("../../../assets/icons/battery.svg"),
        "bolt" => include_bytes!("../../../assets/icons/bolt.svg"),
        _ => return,
    };
    Image::from_bytes(format!("bytes://nivox-{name}.svg"), bytes).paint_at(ui, r);
}

pub fn drag_region(ui: &mut Ui, r: Rect) {
    let drag = ui.interact(r, ui.scope_id().with("caption"), Sense::click_and_drag());
    if drag.drag_started() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
}
