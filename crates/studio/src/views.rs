use std::{
    os::windows::process::CommandExt,
    process::Command as Process,
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align2, Button, Color32, ComboBox, CornerRadius, Key, Rect, RichText, ScrollArea, Sense,
    Slider, Stroke, StrokeKind, TextEdit, Ui, Vec2, pos2, vec2,
};
use nivox_shared::{
    Command, CursorEffectKind, DEFAULT_BRIGHTNESS, Fps, LivelyControlKind, MAX_BRIGHTNESS,
    MAX_ROTATION_SECS, MIN_BRIGHTNESS, MIN_ROTATION_SECS, OverlayScope, Scaling, ShaderScale,
    Wallpaper, config_dir, format_hex_rgb, parse_hex_rgb, read_lively_property_schema,
    sanitize_brightness, system_executable, validate_local_file,
};

use crate::{
    Dialog, Filter, Page, RotationUnit, Studio, UpdateState,
    style::{self, ACCENT, EDGE, MUTED, TEXT, Tone, button, child, icon, rect, tag, text, toggle},
};

impl Studio {
    pub(super) fn content(&mut self, ui: &mut Ui, bounds: Rect) {
        let (x, y, w) = (bounds.left(), bounds.top(), bounds.width());
        text(
            ui.painter(),
            pos2(x, y + 1.0),
            Align2::LEFT_TOP,
            self.page.title(),
            26.0,
            TEXT,
        );
        match self.page {
            Page::Library | Page::Shaders => self.library(ui, bounds),
            Page::Audio | Page::CursorEffects | Page::Displays | Page::Settings => {
                let area = Rect::from_min_max(pos2(x, y + 46.0), bounds.max);
                let mut body = child(ui, area, "tools");
                ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .max_height(area.height())
                    .show(&mut body, |ui| {
                        ui.set_min_width(w - 10.0);
                        match self.page {
                            Page::Audio => self.audio(ui),
                            Page::CursorEffects => self.cursor_effects(ui),
                            Page::Displays => self.displays(ui),
                            Page::Settings => self.settings(ui),
                            _ => {}
                        }
                        ui.add_space(44.0);
                    });
            }
        }
    }

    fn library(&mut self, ui: &mut Ui, bounds: Rect) {
        let shaders = self.page == Page::Shaders;
        let (x, y, width) = (bounds.left(), bounds.top(), bounds.width());
        let y_search = y + 45.0;
        let filters = [
            (Filter::All, "All", None, 44.0),
            (Filter::Videos, "Videos", Some("play"), 72.0),
            (Filter::Shaders, "Shaders", Some("shaders"), 79.0),
            (Filter::Web, "Web", Some("displays"), 64.0),
            (Filter::Favorites, "Favorites", Some("star_outline"), 87.0),
        ];
        let search_width = if shaders {
            width
        } else {
            (width - 375.0).max(120.0)
        };
        let search = rect(x, y_search, search_width, 34.0);
        style::panel(ui.painter(), search, 6);
        icon(ui, rect(x + 11.0, y_search + 9.0, 16.0, 16.0), "search");
        ui.put(
            rect(x + 32.0, y_search + 3.0, search_width - 39.0, 28.0),
            TextEdit::singleline(&mut self.search)
                .hint_text("Search wallpapers…")
                .frame(egui::Frame::NONE)
                .desired_width(f32::INFINITY)
                .align(Align2::LEFT_CENTER),
        );
        if !shaders {
            let mut next = search.right() + 9.0;
            for (filter, label, symbol, button_width) in filters {
                let tone = if self.filter == filter {
                    Tone::Primary
                } else {
                    Tone::Neutral
                };
                if button(
                    ui,
                    rect(next, y_search, button_width, 34.0),
                    label,
                    symbol,
                    tone,
                )
                .clicked()
                {
                    self.filter = filter;
                }
                next += button_width + 5.0;
            }
        }

        let add_y = y_search + 51.0;
        let label = if self.importing {
            "Importing…"
        } else if shaders {
            "Add Shader"
        } else {
            "Add Wallpaper"
        };
        if button(
            ui,
            rect(x, add_y, 145.0, 34.0),
            label,
            Some("plus"),
            Tone::Primary,
        )
        .clicked()
        {
            self.pick(shaders);
        }
        let hint = if shaders {
            "WGSL and HLSL"
        } else {
            "MP4, WebM, MKV, WGSL, HLSL, or HTML/Lively"
        };
        text(
            ui.painter(),
            pos2(x + 157.0, add_y + 17.0),
            Align2::LEFT_CENTER,
            hint,
            12.0,
            MUTED,
        );

        let y_grid = add_y + 53.0;
        let mut grid = child(
            ui,
            Rect::from_min_max(pos2(x - 2.0, y_grid), bounds.max),
            "gallery",
        );
        let query = self.search.trim().to_lowercase();
        let items: Vec<_> = self
            .snapshot
            .config
            .library
            .iter()
            .filter(|item| {
                let format = if shaders {
                    item.kind.shader()
                } else {
                    match self.filter {
                        Filter::All => true,
                        Filter::Videos => item.kind.video(),
                        Filter::Shaders => item.kind.shader(),
                        Filter::Web => item.kind.web(),
                        Filter::Favorites => item.favorite,
                    }
                };
                format
                    && (query.is_empty()
                        || item.title.to_lowercase().contains(&query)
                        || item.kind.label().to_lowercase().contains(&query))
            })
            .cloned()
            .collect();
        ScrollArea::vertical()
            .max_height(bounds.bottom() - y_grid)
            .auto_shrink([false; 2])
            .show(&mut grid, |ui| {
                if items.is_empty() {
                    ui.add_space(22.0);
                    if self.snapshot.config.library.is_empty() && !shaders {
                        ui.label(
                            RichText::new("Your library is empty")
                                .size(18.0)
                                .color(TEXT),
                        );
                        ui.label(
                            RichText::new("Add a video or custom shader to get started.")
                                .color(MUTED),
                        );
                    } else {
                        ui.label(
                            RichText::new(
                                if query.is_empty() && self.filter == Filter::Favorites {
                                    "Star a wallpaper to see it here."
                                } else if shaders && self.snapshot.config.library.is_empty() {
                                    "No shaders added yet."
                                } else {
                                    "No matching wallpapers"
                                },
                            )
                            .color(MUTED),
                        );
                    }
                    return;
                }
                let gap = 9.0;
                let card_width = (width - 2.0 * gap - 1.0) / 3.0;
                let preview_height = card_width * 0.625;
                let height = preview_height + 54.0;
                let (allocated, _) = ui.allocate_exact_size(
                    vec2(width, items.len().div_ceil(3) as f32 * (height + gap)),
                    Sense::hover(),
                );
                for (row, cards) in items.chunks(3).enumerate() {
                    for (column, item) in cards.iter().enumerate() {
                        let x = allocated.left() + 2.0 + column as f32 * (card_width + gap);
                        let y = allocated.top() + 2.0 + row as f32 * (height + gap);
                        let r = rect(x, y, card_width, height);
                        if ui.clip_rect().intersects(r) {
                            self.card(&mut child(ui, r, &item.id), r, preview_height, item);
                        }
                    }
                }
                ui.add_space(44.0);
            });
    }

    fn card(&mut self, ui: &mut Ui, r: Rect, preview_height: f32, item: &Wallpaper) {
        let selected = self.selected == item.id;
        let applied = self.snapshot.config.current == item.id
            || self
                .snapshot
                .config
                .assignments
                .values()
                .any(|id| id == &item.id);
        let active = applied && self.snapshot.telemetry.status == nivox_shared::RESUME_MESSAGE;
        style::panel(ui.painter(), r, 10);
        let image = rect(
            r.left() + 1.0,
            r.top() + 1.0,
            r.width() - 2.0,
            preview_height,
        );
        let target = ui
            .interact(image, ui.scope_id().with("preview"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        target.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::Button, true, selected, &item.title)
        });
        let radius = CornerRadius {
            nw: 9,
            ne: 9,
            sw: 0,
            se: 0,
        };
        let popup_open = egui::Popup::is_any_open(ui.ctx());
        let live = !popup_open
            && self.dialog.is_none()
            && ui.rect_contains_pointer(r)
            && self
                .live
                .as_mut()
                .is_some_and(|preview| preview.paint(ui, image, radius, item, &self.snapshot));
        if !live {
            self.preview(ui, image, item, radius);
        }
        if target.clicked() {
            self.select_or_apply(item.id.clone(), true);
        }
        if active {
            style::active(ui.painter(), pos2(r.left() + 8.0, r.top() + 8.0));
        }
        let media = rect(r.right() - 29.0, r.top() + 7.0, 22.0, 22.0);
        ui.painter()
            .rect_filled(media, 5, Color32::from_black_alpha(147));
        icon(
            ui,
            media.shrink(3.0),
            if item.kind.shader() {
                "shaders"
            } else if item.kind.web() {
                "displays"
            } else {
                "play"
            },
        );
        let title = rect(r.left() + 9.0, image.bottom() + 3.0, r.width() - 18.0, 23.0);
        style::clipped_text(ui.painter(), title, &item.title, 15.0, TEXT);
        if ui
            .interact(title, ui.scope_id().with("title"), Sense::click())
            .clicked()
        {
            self.select_or_apply(item.id.clone(), true);
        }
        let small = r.width() < 173.0;
        let meta_y = r.bottom() - 25.0;
        let resolution = item.resolution();
        let meta_x = r.left() + 7.0;
        let offset = tag(
            ui,
            pos2(meta_x, meta_y),
            &resolution,
            if small { 9.8 } else { 10.5 },
        );
        let fps = item.frame_rate();
        if !small {
            tag(ui, pos2(meta_x + offset, meta_y), &fps, 10.5);
        }
        let star = rect(r.right() - 50.0, meta_y - 1.0, 22.0, 22.0);
        let star_resp = button(
            ui,
            star,
            "",
            Some(if item.favorite {
                "star_filled"
            } else {
                "star_outline"
            }),
            Tone::Bare,
        )
        .on_hover_text(if item.favorite {
            "Remove from Favorites"
        } else {
            "Add to Favorites"
        });
        if star_resp.clicked() {
            self.command(Command::Favorite(item.id.clone()));
        }
        let mut custom_hovered = false;
        if item.kind.web() {
            let custom_rect = rect(r.right() - 74.0, meta_y - 1.0, 22.0, 22.0);
            let custom_resp =
                button(ui, custom_rect, "", None, Tone::Bare).on_hover_text("Customise");
            draw_sliders_icon(ui.painter(), custom_rect.center(), TEXT);
            custom_hovered = custom_resp.hovered();
            if custom_resp.clicked() {
                self.customise_id = Some(item.id.clone());
            }
        }
        let menu = button(
            ui,
            rect(r.right() - 26.0, meta_y - 1.0, 22.0, 22.0),
            "",
            Some("more_dots"),
            Tone::Bare,
        )
        .on_hover_text("Wallpaper options");
        let menu_id = menu.id;
        egui::Popup::menu(&menu)
            .id(menu_id.with("menu"))
            .show(|ui| {
                if item.kind.web() && ui.button("Customise").clicked() {
                    self.customise_id = Some(item.id.clone());
                    ui.close();
                }
                if ui.button("Rename").clicked() {
                    self.dialog = Some(Dialog::Rename {
                        id: item.id.clone(),
                        title: item.title.clone(),
                    });
                    ui.close();
                }
                if let Some(path) = &item.path
                    && ui.button("Open file location").clicked()
                {
                    let result = system_executable("explorer.exe").and_then(|explorer| {
                        let safe_path = validate_local_file(path, None)?;
                        let display_path = nivox_shared::regular_path(&safe_path);
                        let arg = display_path
                            .to_str()
                            .filter(|s| !s.contains('"'))
                            .ok_or_else(|| anyhow::anyhow!("Invalid file path"))?;
                        Process::new(explorer)
                            .raw_arg(format!("/select,\"{arg}\""))
                            .spawn()
                            .map_err(anyhow::Error::from)
                    });
                    if let Err(error) = result {
                        self.external_error(error.to_string());
                    }
                    ui.close();
                }
                if ui.button("Remove from library").clicked() {
                    self.dialog = Some(Dialog::Remove {
                        id: item.id.clone(),
                        title: item.title.clone(),
                    });
                    ui.close();
                }
            });
        let card_hovered = !popup_open
            && self.dialog.is_none()
            && ui.rect_contains_pointer(r)
            && !star_resp.hovered()
            && !custom_hovered
            && !menu.hovered();
        if selected {
            ui.painter()
                .rect_stroke(r, 10, Stroke::new(2.0, ACCENT), StrokeKind::Inside);
        } else if card_hovered {
            ui.painter()
                .rect_stroke(r, 10, Stroke::new(1.0, MUTED), StrokeKind::Inside);
        }
    }

    pub(super) fn inspector(&mut self, ui: &mut Ui, bounds: Rect) {
        let mut scroll = child(ui, bounds, "inspector-scroll");
        ScrollArea::vertical()
            .max_height(bounds.height())
            .auto_shrink([false; 2])
            .show(&mut scroll, |ui| {
                let w = bounds.width();
                let item = self.snapshot.config.wallpaper(&self.selected).cloned();
                let show_shader_scale = item.as_ref().is_some_and(|w| w.kind.shader());
                let show_customise = item.as_ref().is_some_and(|w| w.kind.web());
                let playback_height = if show_shader_scale { 268.0 } else { 232.0 };
                let preview_space = if item.is_some() { 64.0 } else { 0.0 };
                let customise_space = if show_customise { 44.0 } else { 0.0 };
                let content_height = if item.is_some() {
                    preview_space + playback_height + customise_space + 6.0
                } else {
                    250.0
                };
                let (stack, _) = ui.allocate_exact_size(vec2(w, content_height), Sense::hover());
                let ui = &mut child(ui, stack, "sections");
                if let Some(item) = item {
                    let r = rect(stack.left(), stack.top(), w, preview_space);
                    let title_y = r.top();
                    let active = self.snapshot.config.assigned(&self.target) == item.id
                        && self.snapshot.telemetry.status == nivox_shared::RESUME_MESSAGE;
                    style::clipped_text(
                        ui.painter(),
                        rect(r.left(), title_y, w - if active { 68.0 } else { 1.0 }, 25.0),
                        &item.title,
                        21.5,
                        TEXT,
                    );
                    if active {
                        style::active(ui.painter(), pos2(r.right() - 59.0, title_y + 2.0));
                    }
                    let mut x = r.left();
                    let y = title_y + 30.0;
                    for label in [
                        item.kind.label().into(),
                        item.resolution(),
                        item.frame_rate(),
                    ] {
                        x += tag(ui, pos2(x, y), &label, 11.2);
                    }
                    let playback = rect(
                        stack.left(),
                        stack.top() + preview_space,
                        w,
                        playback_height,
                    );
                    self.playback(ui, playback, show_shader_scale, item.kind.web());
                    if item.kind.web() {
                        let customise_rect = rect(stack.left(), playback.bottom() + 8.0, w, 34.0);
                        let resp = button(ui, customise_rect, "Customise", None, Tone::Neutral)
                            .on_hover_text("Customise interactive wallpaper properties");
                        if resp.clicked() {
                            self.customise_id = Some(item.id.clone());
                        }
                    }
                } else {
                    style::panel(ui.painter(), stack, 10);
                    let logo = rect(stack.center().x - 42.0, stack.top() + 30.0, 84.0, 84.0);
                    ui.put(
                        logo,
                        egui::Image::from_bytes(
                            "bytes://nivox-empty-brand.png",
                            include_bytes!("../../../assets/brand/nivox_logo_512.png"),
                        )
                        .fit_to_exact_size(logo.size()),
                    );
                    text(
                        ui.painter(),
                        pos2(stack.center().x, stack.top() + 139.0),
                        Align2::CENTER_CENTER,
                        "No wallpaper selected",
                        16.0,
                        TEXT,
                    );
                    text(
                        ui.painter(),
                        pos2(stack.center().x, stack.top() + 169.0),
                        Align2::CENTER_CENTER,
                        "Add a video or custom shader to get started.",
                        12.0,
                        MUTED,
                    );
                }
            });
    }

    fn playback(&mut self, ui: &mut Ui, r: Rect, show_shader_scale: bool, is_web: bool) {
        style::panel(ui.painter(), r, 10);
        section_heading(ui, r, "play", "Playback & Performance");
        let (x, y) = (r.left() + 10.0, r.top());
        let config = self.snapshot.config.clone();
        let paused = config.paused;
        let volume = self.volume;
        if button(
            ui,
            rect(x, y + 36.0, 50.0, 32.0),
            "",
            Some(if paused { "play" } else { "pause" }),
            Tone::Primary,
        )
        .on_hover_text(if paused {
            "Resume wallpaper"
        } else {
            "Pause wallpaper"
        })
        .clicked()
        {
            self.command(Command::Pause(!paused));
        }
        if button(
            ui,
            rect(x + 63.0, y + 36.0, 31.0, 32.0),
            "",
            Some(if config.muted {
                "volume_mute"
            } else {
                "volume_high"
            }),
            Tone::Bare,
        )
        .on_hover_text(if config.muted { "Unmute" } else { "Mute" })
        .clicked()
        {
            self.command(Command::SetMuted(!config.muted));
        }
        let vol_width = (r.width() - 150.0).max(70.0);
        let mut vol_ui = child(ui, rect(x + 102.0, y + 43.0, vol_width, 24.0), "volume");
        vol_ui.spacing_mut().slider_width = vol_width;
        let change = vol_ui
            .add(Slider::new(&mut self.volume, 0..=100).show_value(false))
            .on_hover_text("Volume");
        if slider_commit(ui, &change) && self.volume != config.volume {
            self.command(Command::SetVolume(self.volume));
        }
        text(
            ui.painter(),
            pos2(r.right() - 10.0, y + 52.0),
            Align2::RIGHT_CENTER,
            &format!("{volume}%"),
            11.0,
            MUTED,
        );
        let control_x = x + 83.0;
        let control_width = r.right() - control_x - 9.0;
        text(
            ui.painter(),
            pos2(x, y + 90.0),
            Align2::LEFT_CENTER,
            "Brightness",
            12.8,
            TEXT,
        );
        let reset_r = rect(r.right() - 32.0, y + 79.0, 22.0, 22.0);
        let pct_right = reset_r.left() - 6.0;
        let bright_width = (pct_right - 40.0 - control_x).max(52.0);
        let mut bright_ui = child(
            ui,
            rect(control_x, y + 78.0, bright_width, 24.0),
            "brightness",
        );
        bright_ui.spacing_mut().slider_width = bright_width;
        let bright_resp = bright_ui
            .add(
                Slider::new(&mut self.brightness, MIN_BRIGHTNESS..=MAX_BRIGHTNESS)
                    .step_by(0.01)
                    .show_value(false),
            )
            .on_hover_text("Wallpaper brightness (10% - 200%)");
        let clean_brightness = sanitize_brightness(self.brightness);
        let now = Instant::now();
        let commit_now = slider_commit(ui, &bright_resp);
        let throttled_drag = bright_resp.changed()
            && self.last_brightness_send.is_none_or(|(at, prev)| {
                now.duration_since(at) >= Duration::from_millis(50)
                    && (prev - clean_brightness).abs() > 0.005
            });
        if (commit_now && (clean_brightness - config.brightness).abs() > 0.001) || throttled_drag {
            self.last_brightness_send = Some((now, clean_brightness));
            self.command(Command::SetBrightness(clean_brightness));
        }
        let pct = (clean_brightness * 100.0).round() as u32;
        text(
            ui.painter(),
            pos2(pct_right, y + 90.0),
            Align2::RIGHT_CENTER,
            &format!("{pct}%"),
            11.0,
            MUTED,
        );
        let reset_resp = ui
            .interact(
                reset_r,
                ui.scope_id().with("brightness-reset"),
                Sense::click(),
            )
            .on_hover_text("Reset brightness to 100%");
        let reset_active = (clean_brightness - DEFAULT_BRIGHTNESS).abs() > 0.01;
        if reset_resp.hovered() {
            ui.painter().rect_filled(
                reset_r,
                CornerRadius::same(6),
                Color32::from_white_alpha(16),
            );
        }
        draw_reset_icon(
            ui.painter(),
            reset_r.center(),
            if reset_active { TEXT } else { MUTED },
        );
        if reset_resp.clicked() && (config.brightness - DEFAULT_BRIGHTNESS).abs() > 0.001 {
            self.brightness = DEFAULT_BRIGHTNESS;
            self.last_brightness_send = Some((now, DEFAULT_BRIGHTNESS));
            self.command(Command::SetBrightness(DEFAULT_BRIGHTNESS));
        }

        let row = |at: f32| rect(control_x, y + at, control_width, 27.0);
        for (label, offset) in [("FPS Limiter", 116.0), ("Scaling", 153.0)] {
            text(
                ui.painter(),
                pos2(x, y + offset + 13.5),
                Align2::LEFT_CENTER,
                label,
                12.8,
                TEXT,
            );
        }
        let fps_row = row(116.0);
        for (i, fps) in Fps::ALL.into_iter().enumerate() {
            if segment(ui, fps_row, i, 3, fps.label(), config.fps == fps) {
                self.command(Command::SetFps(fps));
            }
        }
        let scaling_row = row(153.0);
        for (i, scaling) in Scaling::ALL.into_iter().enumerate() {
            let disabled_for_web = is_web && scaling != Scaling::Span;
            if disabled_for_web {
                let w = (scaling_row.width() - 3.0 * 4.0) / 4.0;
                let seg_r = rect(
                    scaling_row.left() + i as f32 * (w + 4.0),
                    scaling_row.top(),
                    w,
                    scaling_row.height(),
                );
                style::panel(ui.painter(), seg_r, 6);
                text(
                    ui.painter(),
                    seg_r.center(),
                    Align2::CENTER_CENTER,
                    scaling.label(),
                    11.5,
                    Color32::from_rgba_unmultiplied(169, 169, 189, 110),
                );
                ui.interact(
                    seg_r,
                    ui.scope_id().with(("web-scale-disabled", i)),
                    Sense::hover(),
                )
                .on_hover_text("Web wallpapers fill the assigned screen");
            } else if segment(
                ui,
                scaling_row,
                i,
                4,
                scaling.label(),
                config.scaling == scaling,
            ) {
                self.command(Command::SetScaling(scaling));
            }
        }
        icon(ui, rect(x + 1.0, y + 193.0, 17.0, 17.0), "displays");
        text(
            ui.painter(),
            pos2(x + 25.0, y + 202.0),
            Align2::LEFT_CENTER,
            "Displays",
            12.8,
            TEXT,
        );
        let mut select = child(ui, row(189.0), "display-target");
        let total = self.snapshot.displays.len();
        let all = format!("All Monitors ({total})");
        let display_label = self
            .snapshot
            .displays
            .iter()
            .find(|display| display.id == self.target)
            .map_or(all.as_str(), |display| display.label());
        ComboBox::from_id_salt("target")
            .selected_text(display_label)
            .width(control_width)
            .show_ui(&mut select, |ui| {
                ui.selectable_value(&mut self.target, String::new(), &all);
                for display in &self.snapshot.displays {
                    ui.selectable_value(&mut self.target, display.id.clone(), display.label());
                }
            });
        if show_shader_scale {
            text(
                ui.painter(),
                pos2(x, y + 239.5),
                Align2::LEFT_CENTER,
                "Shader Scale",
                12.8,
                TEXT,
            );
            let scale_row = row(226.0);
            for (i, scale) in ShaderScale::ALL.into_iter().enumerate() {
                if segment(
                    ui,
                    scale_row,
                    i,
                    3,
                    scale.short_label(),
                    config.shader_scale == scale,
                ) {
                    self.command(Command::SetShaderScale(scale));
                }
            }
        }
    }

    fn audio(&mut self, ui: &mut Ui) {
        group(ui, "System audio", |ui| {
            let enabled = self.snapshot.config.audio_reactive;
            if setting(ui, "WASAPI loopback", enabled) {
                self.command(Command::SetAudio(!enabled));
            }
            ui.label(
                RichText::new("Send playback-device audio levels to wallpaper shaders.")
                    .color(MUTED),
            );
            let response = ui.add(
                Slider::new(&mut self.gain, 0.0..=3.0)
                    .fixed_decimals(2)
                    .text("Reactivity gain"),
            );
            if slider_commit(ui, &response) && self.gain != self.snapshot.config.audio_gain {
                self.command(Command::SetAudioGain(self.gain));
            }
        });
        group(ui, "Live audio levels", |ui| {
            for (label, value) in ["Bass", "Mid", "Treble"]
                .into_iter()
                .zip(self.snapshot.telemetry.audio)
            {
                let level = if value.is_finite() {
                    value.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                ui.label(label);
                ui.add(
                    egui::ProgressBar::new(level)
                        .fill(ACCENT)
                        .desired_width(ui.available_width() - 8.0),
                );
            }
        });
    }

    fn displays(&mut self, ui: &mut Ui) {
        let config = self.snapshot.config.clone();
        group(ui, "Wallpaper layout", |ui| {
            let spanning = config.scaling == Scaling::Span;
            if setting(ui, "Span across monitors", spanning) {
                self.command(Command::SetScaling(if spanning {
                    Scaling::Fill
                } else {
                    Scaling::Span
                }));
            }
        });
        if self.snapshot.displays.is_empty() {
            ui.label(RichText::new("Waiting for display information").color(MUTED));
        }
        for display in self.snapshot.displays.clone() {
            let title = if display.primary {
                format!("{} · Primary", display.label())
            } else {
                display.label().to_string()
            };
            group(ui, &title, |ui| {
                ui.label(
                    RichText::new(format!(
                        "{} × {}  ·  {} DPI",
                        display.width, display.height, display.dpi
                    ))
                    .color(MUTED),
                );
                let id = config.assigned(&display.id);
                let assigned = config
                    .wallpaper(id)
                    .map_or("No wallpaper", |item| item.title.as_str());
                ComboBox::from_id_salt(&display.id)
                    .selected_text(assigned)
                    .width(200.0)
                    .show_ui(ui, |ui| {
                        for item in &config.library {
                            if ui.selectable_label(id == item.id, &item.title).clicked() {
                                self.target = display.id.clone();
                                self.select_or_apply(item.id.clone(), true);
                            }
                        }
                    });
                if config.assignments.contains_key(&display.id)
                    && ui.button("Use all-monitor wallpaper").clicked()
                {
                    self.command(Command::ClearAssignment(display.id));
                }
            });
        }
    }

    fn cursor_effects(&mut self, ui: &mut Ui) {
        let mut cursor = self.snapshot.config.cursor.clone();
        let mut changed = false;
        let mut color_committed = false;

        group(ui, "Effect & Live Preview", |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Selected Effect:").color(TEXT).strong());
                ui.label(RichText::new(cursor.effect.label()).color(ACCENT).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Reset to Defaults").clicked() {
                        cursor.reset_defaults();
                        self.cursor_preview.clear();
                        changed = true;
                    }
                });
            });
            ui.label(
                RichText::new(cursor.effect.description())
                    .size(12.0)
                    .color(MUTED),
            );
            ui.add_space(6.0);

            // Clean selector grid for None + all 10 procedural effects
            ui.horizontal_wrapped(|ui| {
                for kind in CursorEffectKind::ALL {
                    let selected = cursor.effect == kind;
                    let fill = if selected {
                        Color32::from_rgb(103, 47, 179)
                    } else {
                        Color32::from_rgb(38, 35, 54)
                    };
                    let stroke = Stroke::new(
                        if selected { 1.4 } else { 1.0 },
                        if selected { ACCENT } else { EDGE },
                    );
                    let chip = Button::new(RichText::new(kind.label()).size(12.0).color(TEXT))
                        .fill(fill)
                        .stroke(stroke)
                        .corner_radius(6);
                    if ui.add(chip).clicked() {
                        cursor.set_effect(kind);
                        self.cursor_preview.clear();
                        changed = true;
                    }
                }
            });
            ui.add_space(8.0);

            let preview_size = vec2(
                crate::cursor_preview::CursorPreview::WIDTH as f32,
                crate::cursor_preview::CursorPreview::HEIGHT as f32,
            );
            let (rect, resp) = ui.allocate_exact_size(preview_size, Sense::click_and_drag());
            let hovered = resp.hovered();
            if let Some(pos) = resp.hover_pos() {
                self.cursor_preview.on_pointer_move(
                    pos.x - rect.left(),
                    pos.y - rect.top(),
                    &cursor,
                );
            }
            if resp.clicked()
                && let Some(pos) = resp.interact_pointer_pos()
            {
                self.cursor_preview
                    .on_click(pos.x - rect.left(), pos.y - rect.top(), &cursor);
            }
            let tex_id = self
                .cursor_preview
                .update_and_texture(ui.ctx(), &cursor, hovered);
            ui.painter().image(
                tex_id,
                rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            ui.painter()
                .rect_stroke(rect, 8, Stroke::new(1.0, EDGE), StrokeKind::Inside);
            ui.label(
                RichText::new(
                    "Move or click inside the preview box to test (works over any wallpaper).",
                )
                .size(11.5)
                .color(MUTED),
            );
        });

        group(ui, "Overlay Behavior", |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Scope:").color(TEXT).strong());
                for scope in [OverlayScope::DesktopOnly, OverlayScope::Everywhere] {
                    if ui
                        .selectable_label(cursor.scope == scope, scope.label())
                        .clicked()
                    {
                        cursor.scope = scope;
                        changed = true;
                    }
                }
            });
            if setting(
                ui,
                "Pause automatically when a fullscreen app or game is active",
                cursor.pause_on_fullscreen,
            ) {
                cursor.pause_on_fullscreen = !cursor.pause_on_fullscreen;
                changed = true;
            }
        });

        group(ui, "Appearance & Tuning", |ui| {
            let mut rgb = [
                ((cursor.accent_color >> 16) & 0xFF) as u8,
                ((cursor.accent_color >> 8) & 0xFF) as u8,
                (cursor.accent_color & 0xFF) as u8,
            ];
            let mut color_picked_commit = false;
            ui.horizontal(|ui| {
                ui.label(RichText::new("Accent Color:").color(TEXT));
                let pick = crate::color_picker::show_color_picker(
                    ui,
                    "cursor-accent-color",
                    &mut rgb,
                    &mut self.eyedropper,
                );
                if pick.changed {
                    cursor.accent_color =
                        (u32::from(rgb[0]) << 16) | (u32::from(rgb[1]) << 8) | u32::from(rgb[2]);
                    changed = true;
                }
                if pick.committed {
                    color_picked_commit = true;
                }
                ui.label(
                    RichText::new(nivox_shared::format_hex_rgb(rgb))
                        .monospace()
                        .size(12.0)
                        .color(MUTED),
                );
            });
            color_committed = color_picked_commit;
            ui.add_space(4.0);
            if ui
                .add(
                    Slider::new(&mut cursor.size, 0.5..=2.5)
                        .text("Size / Radius")
                        .fixed_decimals(2),
                )
                .changed()
            {
                changed = true;
            }
            if ui
                .add(
                    Slider::new(&mut cursor.opacity, 0.1..=1.0)
                        .text("Opacity")
                        .fixed_decimals(2),
                )
                .changed()
            {
                changed = true;
            }
            if ui
                .add(
                    Slider::new(&mut cursor.speed, 0.3..=2.5)
                        .text("Animation Speed / Intensity")
                        .fixed_decimals(2),
                )
                .changed()
            {
                changed = true;
            }
        });

        if changed {
            cursor.clamp();
            self.snapshot.config.cursor = cursor.clone();
            let send_now = color_committed
                || !ui.input(|i| i.pointer.any_down())
                || self
                    .last_cursor_send
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(33));
            if send_now {
                self.last_cursor_send = Some(Instant::now());
                self.command(Command::SetCursorSettings(cursor));
            }
        }
    }

    fn settings(&mut self, ui: &mut Ui) {
        if self.remote_flags.banner_enabled && !self.remote_flags.banner_text.is_empty() {
            group(ui, "Notice", |ui| {
                ui.label(RichText::new(&self.remote_flags.banner_text).color(TEXT));
            });
        }
        group(ui, "Windows integration", |ui| {
            let startup = self.snapshot.startup;
            if setting(ui, "Start Nivox Wallpaper with Windows", startup) {
                self.command(Command::SetStartup(!startup));
            }
            let hotkey = self.snapshot.config.hotkey;
            if setting(ui, "Next wallpaper hotkey · Ctrl+Alt+Right", hotkey) {
                self.command(Command::SetHotkey(!hotkey));
            }
            ui.horizontal(|ui| {
                if ui.button("Open configuration folder").clicked()
                    && let Err(error) = config_dir().and_then(|path| {
                        std::fs::create_dir_all(&path)?;
                        let explorer = system_executable("explorer.exe")?;
                        Process::new(explorer).arg(path).spawn()?;
                        Ok(())
                    })
                {
                    self.external_error(error.to_string());
                }
                if ui.button("Open diagnostic logs").clicked()
                    && let Err(error) = nivox_shared::logs_dir().and_then(|path| {
                        std::fs::create_dir_all(&path)?;
                        let explorer = system_executable("explorer.exe")?;
                        Process::new(explorer).arg(path).spawn()?;
                        Ok(())
                    })
                {
                    self.external_error(error.to_string());
                }
                if ui.button("Copy bug report").clicked() {
                    let snap = self.connected.then_some(&self.snapshot);
                    let report = nivox_shared::build_support_report(
                        nivox_shared::updater::CURRENT_VERSION,
                        snap,
                    );
                    ui.ctx().copy_text(report);
                    self.notice = Some((
                        "Bug report copied (paths redacted). Paste in Discord or GitHub.".into(),
                        false,
                        std::time::Instant::now(),
                    ));
                }
            });
        });
        group(ui, "Updates", |ui| {
            let auto_update = self.snapshot.config.auto_update;
            if setting(
                ui,
                "Check & install updates automatically on launch",
                auto_update,
            ) {
                self.command(Command::SetAutoUpdate(!auto_update));
            }
            ui.horizontal(|ui| {
                ui.label(format!(
                    "Installed version: v{}",
                    nivox_shared::updater::CURRENT_VERSION
                ));
                let busy = matches!(
                    self.update_state,
                    UpdateState::Checking
                        | UpdateState::Downloading { .. }
                        | UpdateState::Installing { .. }
                );
                if ui
                    .add_enabled(!busy, egui::Button::new("Check for updates"))
                    .clicked()
                {
                    self.trigger_update_check(true, self.snapshot.config.auto_update);
                }
            });
            match &self.update_state {
                UpdateState::Idle => {}
                UpdateState::Checking => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Checking GitHub releases for updates...");
                    });
                }
                UpdateState::Downloading {
                    version,
                    downloaded,
                    total,
                } => {
                    let fraction = if *total > 0 {
                        (*downloaded as f32 / *total as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    ui.label(format!(
                        "Downloading v{version} ({:.1} / {:.1} MiB)...",
                        *downloaded as f64 / (1024.0 * 1024.0),
                        (*total).max(1) as f64 / (1024.0 * 1024.0),
                    ));
                    ui.add(egui::ProgressBar::new(fraction).show_percentage());
                }
                UpdateState::Installing { version } => {
                    ui.label(format!("Installing verified update v{version}..."));
                }
                UpdateState::UpToDate => {
                    ui.label("You are running the latest Nivox Wallpaper release.");
                }
                UpdateState::PortableAvailable { version } => {
                    ui.label(format!(
                        "Update v{version} is available on GitHub (run Setup.exe to upgrade portable builds)."
                    ));
                }
                UpdateState::Failed(message) => {
                    ui.colored_label(Color32::from_rgb(245, 130, 130), message);
                }
            }
        });
        group(ui, "Auto-change wallpaper", |ui| {
            let mut rot = self.snapshot.config.rotation.clone();
            let total_count = self.snapshot.config.library.len();
            let fav_count = self
                .snapshot
                .config
                .library
                .iter()
                .filter(|w| w.favorite)
                .count();
            let eligible_count = if rot.favorites_only {
                fav_count
            } else {
                total_count
            };
            let mut send_rot = false;

            if setting(ui, "Automatically change wallpaper on a timer", rot.enabled) {
                rot.enabled = !rot.enabled;
                send_rot = true;
            }
            if total_count < 2 {
                ui.label(
                    RichText::new("Add at least 2 wallpapers to auto-change.")
                        .size(12.0)
                        .color(MUTED),
                );
            }
            ui.add_space(4.0);

            ui.add_enabled_ui(rot.enabled, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Interval:").color(TEXT));
                    for (secs, label) in [
                        (300u64, "5 min"),
                        (900, "15 min"),
                        (1800, "30 min"),
                        (3600, "1 hr"),
                    ] {
                        let selected = rot.interval_secs == secs;
                        let fill = if selected {
                            Color32::from_rgb(103, 47, 179)
                        } else {
                            Color32::from_rgb(38, 35, 54)
                        };
                        let stroke = Stroke::new(
                            if selected { 1.4 } else { 1.0 },
                            if selected { ACCENT } else { EDGE },
                        );
                        let chip = Button::new(RichText::new(label).size(12.0).color(TEXT))
                            .fill(fill)
                            .stroke(stroke)
                            .corner_radius(6);
                        if ui.add(chip).clicked() {
                            rot.interval_secs = secs;
                            self.sync_rotation_inputs(secs);
                            send_rot = true;
                        }
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Custom:").color(TEXT));
                    let field = ui.add(
                        TextEdit::singleline(&mut self.rot_custom_value)
                            .desired_width(64.0)
                            .hint_text("30"),
                    );
                    self.rot_custom_value.retain(|c| c.is_ascii_digit());
                    ComboBox::from_id_salt("rotation-unit")
                        .selected_text(self.rot_custom_unit.label())
                        .width(92.0)
                        .show_ui(ui, |ui| {
                            for unit in RotationUnit::ALL {
                                ui.selectable_value(&mut self.rot_custom_unit, unit, unit.label());
                            }
                        });
                    let enter_apply = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    let valid_num = self.rot_custom_value.parse::<u64>().ok();
                    if (ui
                        .add_enabled(valid_num.is_some(), Button::new("Apply"))
                        .clicked()
                        || (enter_apply && valid_num.is_some()))
                        && let Some(raw) = valid_num
                    {
                        let secs = raw
                            .saturating_mul(self.rot_custom_unit.multiplier())
                            .clamp(MIN_ROTATION_SECS, MAX_ROTATION_SECS);
                        rot.interval_secs = secs;
                        self.sync_rotation_inputs(secs);
                        send_rot = true;
                    }
                    ui.label(RichText::new("Min 10s · Max 7d").size(11.5).color(MUTED));
                });
                ui.add_space(4.0);
                if setting(
                    ui,
                    "Shuffle order (randomizes across multiple wallpapers)",
                    rot.shuffle,
                ) {
                    rot.shuffle = !rot.shuffle;
                    send_rot = true;
                }
                let can_toggle_fav = fav_count >= 2 || rot.favorites_only;
                ui.add_enabled_ui(can_toggle_fav, |ui| {
                    if setting(ui, "Favorites only", rot.favorites_only) {
                        rot.favorites_only = !rot.favorites_only;
                        send_rot = true;
                    }
                });
                if fav_count < 2 {
                    ui.label(
                        RichText::new("Star at least 2 wallpapers to use Favorites only.")
                            .size(11.5)
                            .color(MUTED),
                    );
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(eligible_count >= 2, Button::new("Next now"))
                        .on_hover_text("Switch to the next wallpaper using auto-change rules")
                        .clicked()
                    {
                        self.command(Command::RotateNow);
                    }
                    let summary = format!(
                        "{} · {}",
                        format_duration_brief(rot.interval_secs),
                        if rot.shuffle { "Shuffle" } else { "Sequential" }
                    );
                    ui.label(RichText::new(summary).size(12.0).color(MUTED));
                });
            });

            if send_rot {
                rot.clamp();
                self.snapshot.config.rotation = rot.clone();
                self.command(Command::SetRotation(rot));
            }
        });
        group(ui, "Automatic pausing", |ui| {
            let fullscreen = self.snapshot.config.pause_fullscreen;
            if setting(ui, "Pause for fullscreen apps", fullscreen) {
                self.command(Command::SetFullscreenPause(!fullscreen));
            }
            ui.label(
                RichText::new("Hold playback while a game or video owns the whole screen.")
                    .color(MUTED),
            );
            let battery = self.snapshot.config.pause_battery;
            if setting(ui, "Pause on battery", battery) {
                self.command(Command::SetBatteryPause(!battery));
            }
        });
        group(ui, "Shader playback", |ui| {
            ui.horizontal(|ui| {
                ui.label("Render scale");
                for scale in ShaderScale::ALL {
                    if ui
                        .selectable_label(self.snapshot.config.shader_scale == scale, scale.label())
                        .clicked()
                    {
                        self.command(Command::SetShaderScale(scale));
                    }
                }
            });
            let speed = ui.add(
                Slider::new(&mut self.speed, 0.1..=3.0)
                    .fixed_decimals(2)
                    .suffix("×")
                    .text("Speed"),
            );
            if slider_commit(ui, &speed) && self.speed != self.snapshot.config.shader_speed {
                self.command(Command::SetShaderSpeed(self.speed));
            }
            ui.horizontal(|ui| {
                ui.label("Tint");
                let pick = crate::color_picker::show_color_picker(
                    ui,
                    "shader-tint-color",
                    &mut self.color,
                    &mut self.eyedropper,
                );
                ui.label(
                    RichText::new(nivox_shared::format_hex_rgb(self.color))
                        .monospace()
                        .size(12.0)
                        .color(MUTED),
                );
                let throttled_send = pick.changed
                    && self
                        .last_tint_send
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(33));
                if (pick.committed || throttled_send)
                    && self.color != self.snapshot.config.shader_color
                {
                    self.last_tint_send = Some(Instant::now());
                    self.command(Command::SetShaderColor(self.color));
                }
                if ui.button("Reset tint").clicked() {
                    self.color = [255; 3];
                    self.command(Command::SetShaderColor(self.color));
                }
            });
        });
    }

    pub(super) fn draw_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        let heading = match dialog {
            Dialog::Rename { .. } => "Rename wallpaper",
            Dialog::Remove { .. } => "Remove wallpaper",
        };
        let mut keep = true;
        let mut confirmed = None;
        egui::Window::new(heading)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                match &mut dialog {
                    Dialog::Rename { id, title } => {
                        let field = ui.add(TextEdit::singleline(title).desired_width(275.0));
                        if ui
                            .add_enabled(!title.trim().is_empty(), Button::new("Save name"))
                            .clicked()
                            || (field.lost_focus()
                                && ui.input(|i| i.key_pressed(Key::Enter))
                                && !title.trim().is_empty())
                        {
                            confirmed = Some(Command::Rename {
                                id: id.clone(),
                                title: title.clone(),
                            });
                        }
                    }
                    Dialog::Remove { id, title } => {
                        ui.label(format!("Remove {title} from your library?"));
                        if ui.button("Remove wallpaper").clicked() {
                            confirmed = Some(Command::Remove(id.clone()));
                        }
                    }
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    keep = false;
                }
            });
        if let Some(command) = confirmed {
            self.command(command);
        } else if keep {
            self.dialog = Some(dialog);
        }
    }

    pub(super) fn notifications(&mut self, ui: &mut Ui, area: Rect) {
        let fallback = if self.connected {
            self.snapshot
                .telemetry
                .error
                .as_deref()
                .map(|error| (error, true))
        } else if let Some(error) = self.connection_error.as_deref() {
            Some((error, true))
        } else {
            Some(("Connecting to the wallpaper daemon…", false))
        };
        let dismissible = self.notice.as_ref().is_some_and(|(_, error, time)| {
            time.elapsed() < Duration::from_secs(if *error { 14 } else { 4 })
        });
        let current = self
            .notice
            .as_ref()
            .and_then(|(message, error, time)| {
                (time.elapsed() < Duration::from_secs(if *error { 14 } else { 4 }))
                    .then_some((message.as_str(), *error))
            })
            .or(fallback);
        if let Some((message, error)) = current {
            let r = rect(
                area.left() + 16.0,
                area.bottom() - 46.0,
                area.width() - 32.0,
                34.0,
            );
            let mut top = child(ui, r, "notice");
            top.set_clip_rect(r);
            top.painter().rect(
                r,
                8,
                Color32::from_rgb(33, 30, 48),
                Stroke::new(1.0, EDGE),
                StrokeKind::Inside,
            );
            let text_rect = rect(
                r.left() + 11.0,
                r.top() + 1.0,
                r.width() - if dismissible { 42.0 } else { 22.0 },
                r.height() - 2.0,
            );
            style::clipped_text(
                top.painter(),
                text_rect,
                message,
                12.0,
                if error {
                    Color32::from_rgb(247, 171, 177)
                } else {
                    TEXT
                },
            );
            let mut dismiss = false;
            if dismissible {
                let close_rect = rect(r.right() - 28.0, r.top() + 5.0, 24.0, 24.0);
                if button(&mut top, close_rect, "", Some("win_close"), Tone::Bare)
                    .on_hover_text("Dismiss")
                    .clicked()
                {
                    dismiss = true;
                }
            }
            top.interact(text_rect, top.scope_id().with("message"), Sense::hover())
                .on_hover_text(message);
            if dismiss {
                self.notice = None;
            }
        }
    }

    pub(super) fn external_error(&mut self, message: String) {
        self.notice = Some((message, true, std::time::Instant::now()));
    }
}

fn slider_commit(ui: &Ui, response: &egui::Response) -> bool {
    response.drag_stopped() || (response.changed() && !ui.input(|input| input.pointer.any_down()))
}

fn segment(ui: &mut Ui, r: Rect, index: usize, count: usize, label: &str, selected: bool) -> bool {
    let w = (r.width() - (count - 1) as f32 * 4.0) / count as f32;
    let r = rect(r.left() + index as f32 * (w + 4.0), r.top(), w, r.height());
    let response = ui.put(
        r,
        Button::new(RichText::new(label).color(Color32::TRANSPARENT))
            .min_size(r.size())
            .frame(false)
            .truncate(),
    );
    if selected {
        style::purple(ui.painter(), r, 6, false);
    } else {
        style::panel(ui.painter(), r, 6);
    }
    if response.hovered() || response.has_focus() {
        ui.painter()
            .rect_filled(r, 6, Color32::from_white_alpha(17));
    }
    text(
        ui.painter(),
        r.center(),
        Align2::CENTER_CENTER,
        label,
        11.5,
        TEXT,
    );
    response.clicked()
}

impl Studio {
    pub(super) fn draw_customise_drawer(&mut self, ctx: &egui::Context) {
        let Some(id) = self.customise_id.clone() else {
            return;
        };
        let Some(item) = self.snapshot.config.wallpaper(&id).cloned() else {
            self.customise_id = None;
            return;
        };
        let Some(entry_path) = item.path.clone() else {
            self.customise_id = None;
            return;
        };

        let cache_key = (id.clone(), entry_path.clone());
        let schema = self
            .lively_schemas
            .entry(cache_key)
            .or_insert_with(|| read_lively_property_schema(&entry_path))
            .clone();

        let screen_h = ctx.content_rect().height();
        let drawer_h = (screen_h - 68.0).clamp(240.0, 760.0);
        let mut close_drawer = false;
        let mut pending_cmds: Vec<Command> = Vec::new();
        let mut reset_all = false;

        egui::Area::new(egui::Id::from(ctx.viewport_id()).with("nivox-customise-drawer"))
            .order(egui::Order::Foreground)
            .anchor(Align2::RIGHT_TOP, vec2(-12.0, 54.0))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgb(26, 23, 40))
                    .stroke(Stroke::new(1.0, EDGE))
                    .corner_radius(12)
                    .inner_margin(14)
                    .show(ui, |ui| {
                        ui.set_width(326.0);
                        ui.set_max_height(drawer_h);

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("Customise · {}", item.title))
                                    .size(16.0)
                                    .strong()
                                    .color(TEXT),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let (close_r, close_resp) =
                                    ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
                                if close_resp.hovered() {
                                    ui.painter().rect_filled(
                                        close_r,
                                        6,
                                        Color32::from_white_alpha(20),
                                    );
                                }
                                icon(ui, close_r.shrink(4.0), "win_close");
                                if close_resp.on_hover_text("Close").clicked() {
                                    close_drawer = true;
                                }
                            });
                        });
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(6.0);

                        ScrollArea::vertical()
                            .max_height((drawer_h - 104.0).max(120.0))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if schema.is_empty() {
                                    ui.add_space(16.0);
                                    ui.label(
                                        RichText::new(
                                            "This Web wallpaper has no LivelyProperties.json settings.",
                                        )
                                        .color(MUTED),
                                    );
                                    return;
                                }

                                let props_map =
                                    self.snapshot.config.web_properties.entry(id.clone()).or_default();

                                for (idx, ctrl) in schema.iter().enumerate() {
                                    let cur_val = props_map
                                        .get(&ctrl.key)
                                        .cloned()
                                        .unwrap_or_else(|| ctrl.default_value.clone());

                                    match &ctrl.kind {
                                        LivelyControlKind::Label => {
                                            if idx != 0 {
                                                ui.add_space(8.0);
                                            }
                                            ui.label(
                                                RichText::new(&ctrl.label)
                                                    .size(14.5)
                                                    .strong()
                                                    .color(ACCENT),
                                            );
                                            ui.add_space(2.0);
                                        }
                                        LivelyControlKind::Slider { min, max, step } => {
                                            ui.horizontal(|ui| {
                                                ui.label(RichText::new(&ctrl.label).size(13.0).color(TEXT));
                                                if let Some(help) = &ctrl.help {
                                                    ui.label(RichText::new("?").size(11.5).color(MUTED))
                                                        .on_hover_text(help);
                                                }
                                            });
                                            let mut val = cur_val
                                                .as_f64()
                                                .unwrap_or_else(|| ctrl.default_value.as_f64().unwrap_or(*min))
                                                .clamp(*min, *max);
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().slider_width = 214.0;
                                                let resp = ui.add(
                                                    Slider::new(&mut val, *min..=*max)
                                                        .step_by(*step)
                                                        .show_value(false),
                                                );
                                                let readout = if *step >= 1.0 {
                                                    format!("{val:.0}")
                                                } else {
                                                    format!("{val:.2}")
                                                };
                                                ui.label(
                                                    RichText::new(readout).size(12.0).color(MUTED),
                                                );
                                                if resp.changed() || resp.drag_stopped() {
                                                    let next_val = if *step >= 1.0 {
                                                        serde_json::json!(val.round() as i64)
                                                    } else {
                                                        serde_json::json!(val)
                                                    };
                                                    props_map.insert(ctrl.key.clone(), next_val.clone());
                                                    let send_now = resp.drag_stopped()
                                                        || !ui.input(|i| i.pointer.any_down())
                                                        || self
                                                            .last_web_prop_send
                                                            .get(&(id.clone(), ctrl.key.clone()))
                                                            .is_none_or(|t| {
                                                                t.elapsed()
                                                                    >= Duration::from_millis(33)
                                                            });
                                                    if send_now {
                                                        self.last_web_prop_send.insert(
                                                            (id.clone(), ctrl.key.clone()),
                                                            Instant::now(),
                                                        );
                                                        pending_cmds.push(Command::SetWebProperty {
                                                            id: id.clone(),
                                                            name: ctrl.key.clone(),
                                                            value: next_val,
                                                        });
                                                    }
                                                }
                                            });
                                        }
                                        LivelyControlKind::Checkbox => {
                                            let mut checked = cur_val.as_bool().unwrap_or(false);
                                            ui.horizontal(|ui| {
                                                let mut resp = ui.checkbox(
                                                    &mut checked,
                                                    RichText::new(&ctrl.label)
                                                        .size(13.0)
                                                        .color(TEXT),
                                                );
                                                if let Some(help) = &ctrl.help {
                                                    resp = resp.on_hover_text(help);
                                                }
                                                if resp.changed() {
                                                    let next_val = serde_json::json!(checked);
                                                    props_map.insert(ctrl.key.clone(), next_val.clone());
                                                    pending_cmds.push(Command::SetWebProperty {
                                                        id: id.clone(),
                                                        name: ctrl.key.clone(),
                                                        value: next_val,
                                                    });
                                                }
                                            });
                                        }
                                        LivelyControlKind::Dropdown { items } => {
                                            ui.horizontal(|ui| {
                                                ui.label(RichText::new(&ctrl.label).size(13.0).color(TEXT));
                                                if let Some(help) = &ctrl.help {
                                                    ui.label(RichText::new("?").size(11.5).color(MUTED))
                                                        .on_hover_text(help);
                                                }
                                            });
                                            let mut selected = cur_val
                                                .as_u64()
                                                .unwrap_or(0)
                                                .min(items.len().saturating_sub(1) as u64)
                                                as usize;
                                            let before = selected;
                                            let selected_text = items
                                                .get(selected)
                                                .map_or("", String::as_str);
                                            ComboBox::from_id_salt(("customise-dd", &id, &ctrl.key))
                                                .selected_text(selected_text)
                                                .width(292.0)
                                                .show_ui(ui, |ui| {
                                                    for (opt_i, opt_label) in items.iter().enumerate() {
                                                        ui.selectable_value(
                                                            &mut selected,
                                                            opt_i,
                                                            opt_label,
                                                        );
                                                    }
                                                });
                                            if selected != before {
                                                let next_val = serde_json::json!(selected);
                                                props_map.insert(ctrl.key.clone(), next_val.clone());
                                                pending_cmds.push(Command::SetWebProperty {
                                                    id: id.clone(),
                                                    name: ctrl.key.clone(),
                                                    value: next_val,
                                                });
                                            }
                                        }
                                        LivelyControlKind::Color => {
                                            let mut rgb = cur_val
                                                .as_str()
                                                .and_then(parse_hex_rgb)
                                                .or_else(|| {
                                                    ctrl.default_value
                                                        .as_str()
                                                        .and_then(parse_hex_rgb)
                                                })
                                                .unwrap_or([255, 255, 255]);
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new(&ctrl.label)
                                                        .size(13.0)
                                                        .color(TEXT),
                                                );
                                                if let Some(help) = &ctrl.help {
                                                    ui.label(
                                                        RichText::new("?")
                                                            .size(11.5)
                                                            .color(MUTED),
                                                    )
                                                    .on_hover_text(help);
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        let pick =
                                                            crate::color_picker::show_color_picker(
                                                                ui,
                                                                ("web-prop-color", &id, &ctrl.key),
                                                                &mut rgb,
                                                                &mut self.eyedropper,
                                                            );
                                                        if pick.changed || pick.committed {
                                                            let hex = format_hex_rgb(rgb);
                                                            let next_val = serde_json::json!(hex);
                                                            props_map.insert(
                                                                ctrl.key.clone(),
                                                                next_val.clone(),
                                                            );
                                                            let send_now = pick.committed
                                                                || self
                                                                    .last_web_prop_send
                                                                    .get(&(
                                                                        id.clone(),
                                                                        ctrl.key.clone(),
                                                                    ))
                                                                    .is_none_or(|t| {
                                                                        t.elapsed()
                                                                            >= Duration::from_millis(
                                                                                33,
                                                                            )
                                                                    });
                                                            if send_now {
                                                                self.last_web_prop_send.insert(
                                                                    (id.clone(), ctrl.key.clone()),
                                                                    Instant::now(),
                                                                );
                                                                pending_cmds.push(
                                                                    Command::SetWebProperty {
                                                                        id: id.clone(),
                                                                        name: ctrl.key.clone(),
                                                                        value: next_val,
                                                                    },
                                                                );
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                        }
                                        LivelyControlKind::Textbox => {
                                            ui.label(RichText::new(&ctrl.label).size(13.0).color(TEXT));
                                            let mut buf = cur_val
                                                .as_str()
                                                .unwrap_or("")
                                                .to_owned();
                                            let edit = ui.add(
                                                TextEdit::singleline(&mut buf).desired_width(292.0),
                                            );
                                            if edit.changed() {
                                                let next_val = serde_json::json!(buf);
                                                props_map.insert(ctrl.key.clone(), next_val.clone());
                                                pending_cmds.push(Command::SetWebProperty {
                                                    id: id.clone(),
                                                    name: ctrl.key.clone(),
                                                    value: next_val,
                                                });
                                            }
                                        }
                                        LivelyControlKind::Button => {
                                            if ui.button(&ctrl.label).clicked() {
                                                pending_cmds.push(Command::SetWebProperty {
                                                    id: id.clone(),
                                                    name: ctrl.key.clone(),
                                                    value: ctrl.default_value.clone(),
                                                });
                                            }
                                        }
                                    }
                                    ui.add_space(4.0);
                                }
                            });

                        if !schema.is_empty() {
                            ui.add_space(6.0);
                            ui.separator();
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    let (reset_r, reset_resp) = ui.allocate_exact_size(
                                        vec2(142.0, 28.0),
                                        Sense::click(),
                                    );
                                    let bg = if reset_resp.hovered() {
                                        Color32::from_rgb(56, 51, 82)
                                    } else {
                                        Color32::from_rgb(40, 36, 60)
                                    };
                                    ui.painter().rect(
                                        reset_r,
                                        6,
                                        bg,
                                        Stroke::new(1.0, EDGE),
                                        StrokeKind::Inside,
                                    );
                                    draw_reset_icon(
                                        ui.painter(),
                                        pos2(reset_r.left() + 14.0, reset_r.center().y),
                                        TEXT,
                                    );
                                    text(
                                        ui.painter(),
                                        pos2(reset_r.left() + 26.0, reset_r.center().y),
                                        Align2::LEFT_CENTER,
                                        "Reset to defaults",
                                        12.2,
                                        TEXT,
                                    );
                                    if reset_resp.clicked() {
                                        reset_all = true;
                                    }
                                });
                            });
                        }
                    });
            });

        if close_drawer {
            self.customise_id = None;
        }
        if reset_all {
            self.snapshot.config.web_properties.remove(&id);
            self.command(Command::ResetWebProperties { id });
        } else {
            for cmd in pending_cmds {
                self.command(cmd);
            }
        }
    }
}

fn format_duration_brief(secs: u64) -> String {
    if secs >= 3600 && secs.is_multiple_of(3600) {
        format!("Every {} hr", secs / 3600)
    } else if secs >= 60 && secs.is_multiple_of(60) {
        format!("Every {} min", secs / 60)
    } else {
        format!("Every {secs} sec")
    }
}

fn draw_sliders_icon(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    let stroke = Stroke::new(1.3, color);
    for (dy, knob_dx) in [(-4.0, 2.0), (0.0, -2.5), (4.0, 1.5)] {
        let y = center.y + dy;
        painter.line_segment([pos2(center.x - 5.5, y), pos2(center.x + 5.5, y)], stroke);
        painter.circle_filled(pos2(center.x + knob_dx, y), 1.8, color);
    }
}

fn draw_reset_icon(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    let r = 4.8;
    let pts: Vec<_> = (0..=10)
        .map(|i| {
            let a = -0.35 + (i as f32 / 10.0) * 4.6;
            pos2(center.x + r * a.cos(), center.y + r * a.sin())
        })
        .collect();
    painter.add(egui::Shape::line(pts, Stroke::new(1.35, color)));
    painter.add(egui::Shape::closed_line(
        vec![
            pos2(center.x + 3.0, center.y - 4.8),
            pos2(center.x + 6.0, center.y - 1.8),
            pos2(center.x + 2.0, center.y - 1.5),
        ],
        Stroke::new(1.2, color),
    ));
}

fn section_heading(ui: &Ui, r: Rect, symbol: &str, title: &str) {
    icon(
        ui,
        rect(r.left() + 10.0, r.top() + 12.0, 17.0, 17.0),
        symbol,
    );
    text(
        ui.painter(),
        pos2(r.left() + 36.0, r.top() + 20.0),
        Align2::LEFT_CENTER,
        title,
        14.5,
        TEXT,
    );
}

fn group(ui: &mut Ui, title: &str, content: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(Color32::from_rgb(31, 29, 44))
        .stroke(Stroke::new(1.0, EDGE))
        .corner_radius(10)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 10.0).max(200.0));
            ui.heading(title);
            ui.add_space(5.0);
            content(ui);
        });
    ui.add_space(4.0);
}

fn setting(ui: &mut Ui, label: &str, enabled: bool) -> bool {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
    let bg = ui.painter().add(egui::Shape::Noop);
    let switch = rect(r.right() - 40.0, r.center().y - 10.0, 34.0, 20.0);
    let row_area = Rect::from_min_max(r.min, pos2(switch.left() - 6.0, r.bottom()));
    let row_response = ui.interact(
        row_area,
        ui.scope_id().with(("setting-row", label)),
        Sense::click(),
    );
    text(
        ui.painter(),
        pos2(r.left() + 6.0, r.center().y),
        Align2::LEFT_CENTER,
        label,
        14.0,
        TEXT,
    );
    let switch_response = toggle(ui, switch, label, enabled);
    if row_response.hovered() || row_response.has_focus() || switch_response.hovered() {
        ui.painter().set(
            bg,
            egui::Shape::rect_filled(r, CornerRadius::same(6), Color32::from_white_alpha(10)),
        );
    }
    switch_response.clicked() || row_response.clicked()
}
