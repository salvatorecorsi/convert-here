//! Single-track trim/gain editor. Source overviews and conversions run on workers.
#[path = "wave_detail.rs"]
mod wave_detail;
use crate::theme::{self, FluentIcon};
use eframe::egui::{self, Color32, RichText};
use std::ops::Range;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use the_converter::{
    conversion_tray::{Action as TrayAction, Tray, View as TrayView},
    engine::Progress,
    i18n::tr,
    media_preview::{self, MediaPreview},
    model::{ConversionSettings, MediaKind, OutputFormat, supported_formats},
    platform::{self, display_path},
    tools::ToolPaths,
    trf,
};

pub(crate) enum MediaEditorAction {
    Back,
    SetDefaults(ConversionSettings),
    SaveProfile {
        id: Option<String>,
        name: String,
        show_in_menu: bool,
        settings: ConversionSettings,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handle {
    Start,
    End,
}
#[derive(Clone, Copy, Debug, PartialEq)]
struct Selection {
    start: f64,
    end: f64,
    duration: f64,
}
impl Selection {
    fn from_settings(duration: f64, settings: &ConversionSettings) -> Self {
        let gap = duration.min(0.01);
        let start = settings
            .video
            .trim_start
            .unwrap_or(0.0)
            .clamp(0.0, (duration - gap).max(0.0));
        let end = settings
            .video
            .trim_end
            .unwrap_or(duration)
            .clamp(start + gap, duration);
        Self {
            start,
            end,
            duration,
        }
    }
    fn set(&mut self, handle: Handle, time: f64) {
        let gap = self.duration.min(0.01);
        match handle {
            Handle::Start => self.start = time.clamp(0.0, (self.end - gap).max(0.0)),
            Handle::End => {
                self.end = time.clamp((self.start + gap).min(self.duration), self.duration)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TrackView {
    start: f64,
    zoom: f64,
}

impl Default for TrackView {
    fn default() -> Self {
        Self {
            start: 0.,
            zoom: 1.,
        }
    }
}

impl TrackView {
    fn window(self, duration: f64) -> Range<f64> {
        self.start..(self.start + duration / self.zoom).min(duration)
    }

    fn pan_to(&mut self, start: f64, duration: f64) {
        self.start = start.clamp(0., (duration - duration / self.zoom).max(0.));
    }

    fn zoom_by(&mut self, factor: f64, anchor: f64, duration: f64) {
        let at = self.start + anchor * duration / self.zoom;
        // Never magnify a window shorter than 50 ms.
        self.zoom = (self.zoom * factor).clamp(1., (duration / 0.05).clamp(1., 65536.));
        if self.zoom < 1.00001 {
            *self = Self::default();
        } else {
            self.pan_to(at - anchor * duration / self.zoom, duration);
        }
    }

    fn controls(&mut self, ui: &mut egui::Ui, duration: f64) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 5.;
            ui.spacing_mut().button_padding.x = 8.;
            if ui
                .button("−")
                .on_hover_text(tr("Riduci", "Zoom out"))
                .clicked()
            {
                self.zoom_by(0.5, 0.5, duration);
            }
            let label = if self.zoom < 10. {
                format!("{:.1}×", self.zoom)
            } else {
                format!("{:.0}×", self.zoom)
            };
            if ui
                .button(label)
                .on_hover_text(tr("Mostra tutta la traccia", "Fit entire track"))
                .clicked()
            {
                *self = Self::default();
            }
            if ui
                .button("+")
                .on_hover_text(tr("Ingrandisci", "Zoom in"))
                .clicked()
            {
                self.zoom_by(2., 0.5, duration);
            }
            ui.separator();
            let view = self.window(duration);
            ui.monospace(format!(
                "{} – {}",
                time_label(view.start),
                time_label(view.end)
            ));
        });
        if self.zoom > 1. {
            let (bar, response) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), 14.),
                egui::Sense::click_and_drag(),
            );
            let colors = theme::palette(ui.ctx());
            let span = (bar.width() / self.zoom as f32).max(20.);
            let travel = bar.width() - span;
            let max = duration - duration / self.zoom;
            let thumb = |start: f64| {
                egui::Rect::from_min_size(
                    bar.min + egui::vec2(travel * (start / max) as f32, 2.),
                    egui::vec2(span, 10.),
                )
            };
            if travel > 0. && response.dragged_by(egui::PointerButton::Primary) {
                self.pan_to(
                    self.start + f64::from(response.drag_delta().x / travel) * max,
                    duration,
                );
            } else if response.clicked()
                && let Some(pos) = response.interact_pointer_pos()
            {
                self.pan_to(
                    f64::from((pos.x - bar.left() - span / 2.) / travel.max(1.)) * max,
                    duration,
                );
            }
            ui.painter()
                .rect_filled(bar.shrink2(egui::vec2(0., 4.)), 4., colors.stroke);
            ui.painter().rect_filled(
                thumb(self.start),
                5.,
                if response.hovered() || response.dragged() {
                    colors.accent
                } else {
                    colors.secondary
                },
            );
            response
                .on_hover_cursor(egui::CursorIcon::Grab)
                .on_hover_text(tr("Scorri lungo la traccia", "Pan along the track"));
        }
    }
}

#[derive(Clone, Copy)]
enum TrackDrag {
    Seek,
    Edge {
        handle: Handle,
        pressed_x: f32,
        original: f64,
        moved: bool,
    },
}

#[derive(Default)]
struct TrackChange {
    trim: bool,
    seek: Option<f64>,
}

#[derive(Default)]
struct Timeline {
    #[cfg(windows)]
    focus_id: Option<egui::Id>,
    active: Option<TrackDrag>,
    view: TrackView,
    pan_x: Option<f32>,
    detail: wave_detail::WaveDetail,
    selected_end: bool,
    playhead: Option<f64>,
}
impl Timeline {
    fn pointer(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        content: egui::Rect,
        selection: &mut Selection,
    ) -> Option<f64> {
        use egui::{CursorIcon, PointerButton};
        if !ui.is_enabled()
            || egui::Popup::is_any_open(ui.ctx())
            || !ui.memory(|m| m.allows_interaction(ui.layer_id()))
        {
            self.active = None;
            self.pan_x = None;
            return None;
        }
        let fraction = |x: f32| f64::from(((x - content.left()) / content.width()).clamp(0., 1.));
        let duration = selection.duration;
        let (pointer, press, down, middle, grab, zoom) = ui.input(|i| {
            // Press and release can be delivered together. Preserve the actual
            // press point to distinguish a handle drag from a waveform click.
            let press = i.events.iter().find_map(|e| match e {
                egui::Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    ..
                } => Some(*pos),
                _ => None,
            });
            (
                i.pointer.interact_pos(),
                press,
                i.pointer.primary_down(),
                i.pointer.middle_down(),
                i.pointer.button_pressed(PointerButton::Middle),
                i.zoom_delta(),
            )
        });
        let within = |p: egui::Pos2| {
            response.rect.contains(p)
                && ui.clip_rect().contains(p)
                && ui.ctx().layer_id_at(p) == Some(ui.layer_id())
        };
        if let Some(pos) = pointer.filter(|p| within(*p))
            && self.active.is_none()
        {
            if zoom != 1. {
                self.view
                    .zoom_by(f64::from(zoom), fraction(pos.x), duration);
            }
            if grab && self.view.zoom > 1. {
                self.pan_x = Some(pos.x);
            }
        }
        if !middle {
            self.pan_x = None;
        }
        if let (Some(x), Some(pos)) = (self.pan_x, pointer) {
            self.view.pan_to(
                self.view.start
                    + f64::from((x - pos.x) / content.width()) * duration / self.view.zoom,
                duration,
            );
            self.pan_x = Some(pos.x);
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
            return None;
        }
        let view = self.view;
        let window = view.window(duration);
        let span = window.end - window.start;
        let at = |x| (view.start + fraction(x) * span).min(duration);
        let selected_end = self.selected_end;
        let hit = |pos: egui::Pos2| {
            let on_grip = (pos.y - content.top()).abs() <= 14.;
            if !on_grip && !(content.top()..=content.bottom()).contains(&pos.y) {
                return None;
            }
            let tolerance = if on_grip { 10. } else { 5. };
            let distance = |time: f64| {
                let offset = (time - view.start) / span;
                if !(window.start..=window.end).contains(&time) {
                    return f32::INFINITY;
                }
                (content.left() + offset as f32 * content.width() - pos.x).abs()
            };
            let (a, b) = (distance(selection.start), distance(selection.end));
            if a.min(b) > tolerance {
                None
            } else if a < b || a == b && !selected_end {
                Some((Handle::Start, selection.start))
            } else {
                Some((Handle::End, selection.end))
            }
        };
        if let Some(origin) = press.filter(|p| within(*p)) {
            response.request_focus();
            if let Some((handle, original)) = hit(origin) {
                self.selected_end = handle == Handle::End;
                self.active = Some(TrackDrag::Edge {
                    handle,
                    pressed_x: origin.x,
                    original,
                    moved: false,
                });
            } else if content.contains(origin) && self.playhead.is_some() {
                self.active = Some(TrackDrag::Seek);
            }
        }
        if let Some(pos) = pointer.filter(|p| within(*p)) {
            if matches!(self.active, Some(TrackDrag::Edge { .. }))
                || (self.active.is_none() && hit(pos).is_some())
            {
                ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
            } else if content.contains(pos) && self.playhead.is_some() {
                ui.ctx().set_cursor_icon(CursorIcon::Crosshair);
            }
        }
        let mut seek = None;
        if let (Some(drag), Some(pos)) = (self.active.as_mut(), pointer.or(press)) {
            match drag {
                TrackDrag::Seek => seek = Some(at(pos.x)),
                TrackDrag::Edge {
                    handle,
                    pressed_x,
                    original,
                    moved,
                } => {
                    let dx = pos.x - *pressed_x;
                    *moved |= dx.abs() >= 2.;
                    if *moved {
                        let time = *original + f64::from(dx / content.width()) * span;
                        selection.set(*handle, time.clamp(window.start, window.end));
                    } else if !down && self.playhead.is_some() {
                        seek = Some(at(*pressed_x));
                    }
                }
            }
        }
        if !down {
            self.active = None;
        }
        seek
    }

    fn show(
        &mut self,
        ui: &mut egui::Ui,
        selection: &mut Selection,
        wave: Option<&egui::TextureHandle>,
        frames: &[(f64, egui::TextureHandle)],
    ) -> TrackChange {
        let compact = theme::compact_options(ui.ctx()) && !frames.is_empty();
        let wave_height = if compact { 78.0 } else { 118.0 };
        let frame_height = if compact { 52.0 } else { 72.0 };
        let height = 48.0
            + wave_height
            + if frames.is_empty() {
                0.0
            } else {
                frame_height + 32.0
            };
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width().max(180.0), height),
            egui::Sense::click_and_drag(),
        );
        #[cfg(windows)]
        {
            self.focus_id = Some(response.id);
        }
        let content = rect.shrink2(egui::vec2(12.0, 18.0));
        let colors = theme::palette(ui.ctx());
        let before = *selection;
        let seek = self.pointer(ui, &response, content, selection);
        if let Some(time) = seek {
            self.playhead = Some(time);
        }
        let window = self.view.window(selection.duration);
        let span = window.end - window.start;
        let x =
            |time: f64| content.left() + ((time - window.start) / span) as f32 * content.width();
        let left = x(selection.start);
        let right = x(selection.end);
        ui.painter().rect_filled(rect, 8.0, colors.card_hover);
        let wave_rect =
            egui::Rect::from_min_size(content.min, egui::vec2(content.width(), wave_height));
        let detail = self.detail.get(&window);
        if let Some(wave) = detail.or(wave) {
            let (u, v) = if detail.is_some() {
                (0., 1.)
            } else {
                (
                    (window.start / selection.duration) as f32,
                    (window.end / selection.duration) as f32,
                )
            };
            ui.painter().image(
                wave.id(),
                wave_rect,
                egui::Rect::from_min_max(egui::pos2(u, 0.0), egui::pos2(v, 1.0)),
                Color32::WHITE,
            );
        } else {
            ui.painter().line_segment(
                [
                    egui::pos2(content.left(), wave_rect.center().y),
                    egui::pos2(content.right(), wave_rect.center().y),
                ],
                egui::Stroke::new(1.0_f32, colors.stroke),
            );
            ui.painter().text(
                wave_rect.center(),
                egui::Align2::CENTER_CENTER,
                tr("Intervallo della sorgente", "Source interval"),
                theme::semibold_font(theme::CAPTION),
                colors.secondary,
            );
        }
        if !frames.is_empty() {
            let visible = |t: f64| t >= window.start && t <= window.end;
            let count = frames.iter().filter(|(t, _)| visible(*t)).count();
            let width = (content.width() / count.max(1) as f32)
                .min(content.width() / frames.len() as f32 * 1.5);
            let mut next_left = content.left();
            for (index, (time, texture)) in frames.iter().filter(|(t, _)| visible(*t)).enumerate() {
                let frame = egui::Rect::from_min_size(
                    egui::pos2(
                        (x(*time) - width * 0.5)
                            .max(next_left)
                            .min(content.right() - width * (count - index) as f32),
                        wave_rect.bottom() + 6.0,
                    ),
                    egui::vec2((width - 4.0).max(1.0), frame_height),
                );
                next_left = frame.right() + 4.;
                let source = texture.size_vec2();
                let source_aspect = source.x / source.y;
                let frame_aspect = frame.width() / frame.height();
                let (u, v) = if frame_aspect > source_aspect {
                    (0.0, (1.0 - source_aspect / frame_aspect) * 0.5)
                } else {
                    ((1.0 - frame_aspect / source_aspect) * 0.5, 0.0)
                };
                ui.painter().image(
                    texture.id(),
                    frame,
                    egui::Rect::from_min_max(egui::pos2(u, v), egui::pos2(1.0 - u, 1.0 - v)),
                    Color32::WHITE,
                );
                // Keep adjacent timestamps from overlapping in narrow previews.
                let label = time_label(*time);
                let text_width = label.len() as f32 * 7. + 8.;
                let step = (text_width / width).ceil().max(1.) as usize;
                if index % step != step / 2 || step > frames.len() {
                    continue;
                }
                let center = frame.center().x.clamp(
                    content.left() + text_width / 2.,
                    content.right() - text_width / 2.,
                );
                ui.painter().text(
                    egui::pos2(center, frame.bottom() + 3.0),
                    egui::Align2::CENTER_TOP,
                    label,
                    theme::semibold_font(theme::CAPTION),
                    colors.secondary,
                );
            }
        }
        let a = left.clamp(content.left(), content.right());
        let b = right.clamp(content.left(), content.right());
        for outside in [
            egui::Rect::from_min_max(content.min, egui::pos2(a, content.bottom())),
            egui::Rect::from_min_max(egui::pos2(b, content.top()), content.max),
        ] {
            ui.painter()
                .rect_filled(outside, 0.0, Color32::from_black_alpha(110));
        }
        // Do not invent a handle where a selection crosses the viewport.
        if a < b {
            for y in [content.top(), content.bottom()] {
                ui.painter().line_segment(
                    [egui::pos2(a, y), egui::pos2(b, y)],
                    egui::Stroke::new(2.0_f32, colors.accent),
                );
            }
        }
        for (handle, position, label) in [
            (Handle::Start, left, tr("Inizio", "Start")),
            (Handle::End, right, tr("Fine", "End")),
        ] {
            if !(content.left()..=content.right()).contains(&position) {
                continue;
            }
            let focus = response.has_focus() && self.selected_end == (handle == Handle::End);
            let color = if focus { colors.text } else { colors.accent };
            ui.painter().line_segment(
                [
                    egui::pos2(position, content.top()),
                    egui::pos2(position, content.bottom()),
                ],
                egui::Stroke::new(3.0_f32, color),
            );
            ui.painter().rect_filled(
                egui::Rect::from_center_size(
                    egui::pos2(position, content.top()),
                    egui::vec2(18.0, 28.0),
                ),
                4.0,
                color,
            );
            let middle = ((left + right) / 2.).clamp(rect.left() + 50., rect.right() - 50.);
            let label_x = match handle {
                Handle::Start => position.clamp(rect.left() + 22., middle - 23.),
                Handle::End => position.clamp(middle + 23., rect.right() - 22.),
            };
            ui.painter().text(
                egui::pos2(label_x, rect.bottom() - 2.0),
                egui::Align2::CENTER_BOTTOM,
                label,
                theme::semibold_font(theme::CAPTION),
                colors.text,
            );
        }
        if let Some(time) = self
            .playhead
            .filter(|t| (window.start..=window.end).contains(t))
        {
            let px = x(time);
            let top = egui::pos2(px, content.top());
            let line = [top, egui::pos2(px, content.bottom())];
            ui.painter()
                .line_segment(line, egui::Stroke::new(3.0_f32, Color32::BLACK));
            ui.painter()
                .line_segment(line, egui::Stroke::new(1.5_f32, Color32::WHITE));
            ui.painter().circle_filled(top, 4.5, colors.text);
        }
        if ui.is_enabled() && response.has_focus() {
            let selected = if self.selected_end {
                Handle::End
            } else {
                Handle::Start
            };
            ui.input(|input| {
                let step = if input.modifiers.shift {
                    1.0
                } else if input.modifiers.alt {
                    0.01
                } else {
                    0.1
                };
                let value = if self.selected_end {
                    selection.end
                } else {
                    selection.start
                };
                if input.key_pressed(egui::Key::ArrowLeft) {
                    selection.set(selected, value - step);
                }
                if input.key_pressed(egui::Key::ArrowRight) {
                    selection.set(selected, value + step);
                }
                if input.key_pressed(egui::Key::Home) {
                    selection.set(selected, 0.0);
                }
                if input.key_pressed(egui::Key::End) {
                    selection.set(selected, selection.duration);
                }
                if input.events.iter().any(|event| matches!(event,
                    egui::Event::Key { key: egui::Key::Enter, pressed: true, repeat: false, modifiers, .. }
                        if modifiers.is_none()
                )) {
                    self.selected_end = !self.selected_end;
                }
            });
        }
        response.on_hover_text(tr("Trascina i bordi o spostali con le frecce di 0,1 s. Con Maiusc sposti di 1 s, con Alt di 0,01 s. Invio cambia bordo.", "Drag the edges or move them with the arrows by 0.1 s. Shift moves by 1 s, Alt by 0.01 s. Enter switches edges."));
        TrackChange {
            trim: *selection != before,
            seek,
        }
    }
}

#[cfg(windows)]
#[derive(Default)]
struct Transport {
    play_id: Option<egui::Id>,
    player: Option<media_preview::Playback>,
    position: f64,
    playing: bool,
    looping: bool,
    restart_at: Option<std::time::Instant>,
    error: Option<String>,
}

#[cfg(windows)]
impl Transport {
    fn seek(&mut self, position: f64) {
        // Retire the old worker immediately. While dragging, only decode again
        // after a short idle period, so a gesture doesn't flood the process list.
        self.player = None;
        self.position = position;
        self.restart_at = self
            .playing
            .then(|| std::time::Instant::now() + Duration::from_millis(120));
        self.error = None;
    }

    fn stop(&mut self, start: f64) {
        self.playing = false;
        self.seek(start);
    }

    fn poll(&mut self, start: f64) {
        if let Some(player) = &mut self.player {
            self.position = player.position();
            if let Some(result) = player.finished() {
                self.stop(start);
                self.error = result.err().map(|e| format!("{e:#}"));
            }
        }
    }

    // A click outside the cut is a one-off preview, never an edit.
    fn first_pass(&self, range: &Range<f64>, duration: f64) -> Range<f64> {
        if self.position >= duration {
            range.clone()
        } else if self.position >= range.end {
            self.position..duration
        } else {
            self.position..range.end
        }
    }

    fn space_shortcut(&self, ui: &egui::Ui, timeline_id: Option<egui::Id>) -> bool {
        if !ui.is_enabled() || egui::Popup::is_any_open(ui.ctx()) {
            return false;
        }
        let allowed = ui.memory(|memory| {
            let focus = memory.focused();
            memory.top_modal_layer().is_none()
                && (focus.is_none() || focus == timeline_id || focus == self.play_id)
        });
        if !allowed {
            return false;
        }
        // egui also treats Space as a click on the focused button. Consume the
        // key before drawing Play, including repeats, but toggle only once.
        ui.input_mut(|input| {
            let mut toggle = false;
            input.events.retain(|event| {
                if let egui::Event::Key {
                    key: egui::Key::Space,
                    pressed: true,
                    repeat,
                    modifiers,
                    ..
                } = event
                    && modifiers.is_none()
                {
                    toggle |= !repeat;
                    return false;
                }
                true
            });
            toggle
        })
    }

    fn controls(
        &mut self,
        ui: &mut egui::Ui,
        range: Range<f64>,
        duration: f64,
        timeline_id: Option<egui::Id>,
    ) {
        let shortcut = self.space_shortcut(ui, timeline_id);
        // Keep slider and counter on the same source clock as the zoomed waveform.
        theme::section_title(ui, tr("Ascolto", "Playback"), |ui| {
            ui.monospace(format!(
                "{} / {}",
                time_label(self.position),
                time_label(duration)
            ));
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.;
            ui.spacing_mut().button_padding.x = 9.;
            let (icon, label) = if self.playing {
                (FluentIcon::Pause, tr("Pausa", "Pause"))
            } else {
                (FluentIcon::Play, tr("Riproduci", "Play"))
            };
            let play = ui
                .add_sized([114., 32.], theme::primary_button(ui.ctx(), icon, label))
                .on_hover_text(tr(
                    "Riproduci o metti in pausa (Spazio)",
                    "Play or pause (Space)",
                ));
            self.play_id = Some(play.id);
            if play.clicked() || shortcut {
                if !self.playing && self.position >= duration {
                    self.seek(range.start);
                }
                self.playing = !self.playing;
                self.restart_at = None;
                self.error = None;
                if let Some(player) = &self.player {
                    player.pause(!self.playing);
                }
            }
            if ui.button(tr("Torna all’inizio", "Back to start")).clicked() {
                self.seek(range.start);
            }
            if ui
                .checkbox(&mut self.looping, tr("Loop selezione", "Loop selection"))
                .changed()
                && let Some(player) = &self.player
            {
                player.set_loop(self.looping);
            }
        });
        ui.scope(|ui| {
            let mut cursor = self.position;
            if theme::editor_slider(
                ui,
                ui.available_width(),
                true,
                egui::Slider::new(&mut cursor, 0.0..=duration)
                    .show_value(false)
                    .smart_aim(false)
                    .clamping(egui::SliderClamping::Edits)
                    .fixed_decimals(3),
            )
            .on_hover_text(tr(
                "Sposta l’ascolto senza cambiare il taglio.",
                "Seek without changing the trim.",
            ))
            .changed()
            {
                self.seek(cursor);
            }
        });
        if let Some(error) = &self.error {
            ui.colored_label(theme::palette(ui.ctx()).error, error);
        }
    }
}

enum Event {
    Progress(Progress),
    Prepared(Result<MediaPreview, String>),
    Saved {
        result: Result<PathBuf, String>,
        cancelled: bool,
        history_warning: Option<String>,
    },
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Work {
    Prepare,
    Save,
}
struct Task {
    kind: Work,
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Event>,
}

pub(crate) struct MediaEditor {
    input: PathBuf,
    settings: ConversionSettings,
    tools: ToolPaths,
    formats: Vec<OutputFormat>,
    preview: Option<MediaPreview>,
    waveform: Option<egui::TextureHandle>,
    frames: Vec<(f64, egui::TextureHandle)>,
    selection: Option<Selection>,
    timeline: Timeline,
    #[cfg(windows)]
    transport: Transport,
    range_dirty: bool,
    gain_db: f64,
    muted: bool,
    gain_dirty: bool,
    task: Option<Task>,
    pending_prepare: bool,
    progress: Progress,
    notice: Option<(String, bool)>,
    output: Option<PathBuf>,
    profile_id: Option<String>,
    profile_name: String,
    profile_menu: bool,
    closing: bool,
    back_when_idle: bool,
}

impl MediaEditor {
    pub(crate) fn new(
        input: PathBuf,
        mut settings: ConversionSettings,
        tools: ToolPaths,
        formats: Vec<OutputFormat>,
    ) -> Self {
        let supported = supported_formats(MediaKind::from_path(&input));
        let formats: Vec<_> = formats
            .into_iter()
            .filter(|format| {
                supported.contains(format)
                    && (matches!(format.kind(), MediaKind::Audio | MediaKind::Video)
                        || matches!(format, OutputFormat::Gif | OutputFormat::Txt))
            })
            .collect();
        let preferred = if MediaKind::from_path(&input) == MediaKind::Video {
            OutputFormat::Mp4
        } else {
            OutputFormat::Mp3
        };
        if !formats.contains(&settings.format)
            && let Some(format) = formats
                .iter()
                .find(|format| **format == preferred)
                .or_else(|| formats.first())
        {
            settings.select_output_format(*format);
            settings.media_options.clear();
        }
        let volume = settings
            .media_options
            .get("audio_volume")
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(1.0);
        let muted = volume == 0.0;
        let gain_db = if volume > 0.0 {
            (20.0 * volume.log10()).clamp(-60.0, 20.0)
        } else {
            0.0
        };
        Self {
            input,
            settings,
            tools,
            formats,
            preview: None,
            waveform: None,
            frames: vec![],
            selection: None,
            timeline: Timeline::default(),
            #[cfg(windows)]
            transport: Transport::default(),
            range_dirty: false,
            gain_db,
            muted,
            gain_dirty: false,
            task: None,
            pending_prepare: true,
            progress: Progress {
                fraction: 0.0,
                message: tr("Preparazione…", "Preparing…").into(),
            },
            notice: None,
            output: None,
            profile_id: None,
            profile_name: String::new(),
            profile_menu: true,
            closing: false,
            back_when_idle: false,
        }
    }
    pub(crate) fn is_busy(&self) -> bool {
        self.task.is_some()
    }
    pub(crate) fn notify(&mut self, message: String, error: bool) {
        self.notice = Some((message, error));
    }
    pub(crate) fn editing_profile(&mut self, id: String, name: String, show: bool) {
        self.profile_id = Some(id);
        self.profile_name = name;
        self.profile_menu = show;
    }

    fn begin(
        &mut self,
        kind: Work,
        task: impl FnOnce(mpsc::SyncSender<Event>, Arc<AtomicBool>) + Send + 'static,
    ) {
        let (sender, receiver) = mpsc::sync_channel(32);
        let cancel = Arc::new(AtomicBool::new(false));
        self.task = Some(Task {
            kind,
            cancel: cancel.clone(),
            receiver,
        });
        if let Err(error) = std::thread::Builder::new()
            .name("media-editor".into())
            .spawn(move || task(sender, cancel))
        {
            self.task = None;
            self.notify(
                format!(
                    "{}: {error}",
                    tr(
                        "Impossibile avviare l’operazione",
                        "Could not start the operation"
                    )
                ),
                true,
            );
        }
    }
    fn prepare(&mut self, ctx: &egui::Context) {
        self.pending_prepare = false;
        self.notice = None;
        let input = self.input.clone();
        let tools = self.tools.clone();
        let ctx = ctx.clone();
        self.begin(Work::Prepare, move |sender, cancel| {
            let result = media_preview::prepare(&input, &tools, &cancel, |progress| {
                let _ = sender.try_send(Event::Progress(progress));
                ctx.request_repaint();
            })
            .map_err(|error| format!("{error:#}"));
            let _ = sender.send(Event::Prepared(result));
            ctx.request_repaint();
        });
    }
    fn receive(&mut self, ctx: &egui::Context) {
        while let Some(task) = &self.task {
            let event = match task.receiver.try_recv() {
                Ok(event) => event,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.task = None;
                    self.notify(
                        tr(
                            "Elaborazione interrotta. Puoi riprovare.",
                            "Processing interrupted. You can try again.",
                        )
                        .into(),
                        true,
                    );
                    break;
                }
            };
            match event {
                Event::Progress(progress) => self.progress = progress,
                Event::Prepared(result) => {
                    self.task = None;
                    match result {
                        Ok(preview) => {
                            self.selection =
                                Some(Selection::from_settings(preview.duration, &self.settings));
                            #[cfg(windows)]
                            if let Some(selection) = self.selection {
                                self.transport.stop(selection.start);
                            }
                            if let Some(wave) = &preview.waveform {
                                self.waveform = Some(texture(ctx, "media-waveform", wave));
                            }
                            self.frames = preview
                                .frames
                                .iter()
                                .enumerate()
                                .map(|(index, frame)| {
                                    (
                                        frame.time,
                                        texture(
                                            ctx,
                                            &format!("media-frame-{index}"),
                                            &frame.pixels,
                                        ),
                                    )
                                })
                                .collect();
                            self.preview = Some(preview);
                        }
                        Err(error) => {
                            if !self.closing && !self.back_when_idle {
                                self.notify(error, true);
                            }
                        }
                    }
                }
                Event::Saved {
                    result,
                    cancelled,
                    history_warning,
                } => {
                    self.task = None;
                    match result {
                        Ok(path) => {
                            self.output = Some(path.clone());
                            self.notify(
                                trf!("Salvato: {}", "Saved: {}", display_path(&path)),
                                false,
                            );
                        }
                        Err(error) => {
                            self.notify(
                                if cancelled {
                                    tr("Operazione annullata", "Operation cancelled").into()
                                } else {
                                    error
                                },
                                !cancelled,
                            );
                        }
                    }
                    if let Some(warning) = history_warning {
                        self.notify(
                            trf!(
                                "Cronologia non salvata: {warning}",
                                "History was not saved: {warning}"
                            ),
                            true,
                        );
                    }
                }
            }
        }
    }
    fn reset_range(&mut self) {
        if let Some(selection) = &mut self.selection {
            selection.start = 0.;
            selection.end = selection.duration;
            // A reusable whole-file recipe must also work on a longer input.
            self.settings.video.trim_start = None;
            self.settings.video.trim_end = None;
            self.range_dirty = false;
        }
    }

    fn current_settings(&self) -> anyhow::Result<ConversionSettings> {
        let selection = self.selection.context(tr(
            "Attendi la lettura della durata",
            "Wait for the duration to load",
        ))?;
        if !self.range_dirty {
            anyhow::ensure!(
                self.settings.video.trim_start.unwrap_or(0.0) < selection.duration,
                tr(
                    "L’inizio del profilo supera la durata del file: modifica l’intervallo.",
                    "The profile start is beyond this file’s duration: adjust the interval."
                )
            );
        }
        let text = self.settings.format == OutputFormat::Txt;
        let silent = self.settings.format == OutputFormat::Gif
            || self
                .preview
                .as_ref()
                .is_some_and(|preview| !preview.has_audio);
        let mut settings = media_preview::settings_for_interval(
            &self.settings,
            selection.start,
            selection.end,
            if text || silent { 0.0 } else { self.gain_db },
            !text && !silent && self.muted,
        )?;
        if !self.range_dirty {
            settings.video.trim_start = self.settings.video.trim_start;
            settings.video.trim_end = self.settings.video.trim_end;
        }
        if text {
            settings.media_options.clear();
        } else if !silent && !self.gain_dirty {
            match self.settings.media_options.get("audio_volume") {
                Some(value) => {
                    settings
                        .media_options
                        .insert("audio_volume".into(), value.clone());
                }
                None => {
                    settings.media_options.remove("audio_volume");
                }
            }
        }
        Ok(settings)
    }
    fn save_dialog(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let settings = match self.current_settings() {
            Ok(settings) => settings,
            Err(error) => {
                self.notify(format!("{error:#}"), true);
                return;
            }
        };
        let name = format!(
            "{}-edited.{}",
            self.input.file_stem().unwrap_or_default().to_string_lossy(),
            settings.format.extension()
        );
        let mut dialog = rfd::FileDialog::new()
            .set_title(tr("Salva il file modificato", "Save the edited file"))
            .set_file_name(name)
            .add_filter(settings.format.label(), &[settings.format.extension()]);
        if let Some(folder) = settings
            .output_dir
            .as_deref()
            .or_else(|| self.input.parent())
        {
            dialog = dialog.set_directory(folder);
        }
        let Some(mut destination) = dialog.save_file() else {
            return;
        };
        if destination.extension().is_none() {
            destination.set_extension(settings.format.extension());
        }
        let Some(stamp) = self.preview.as_ref().map(|preview| preview.stamp.clone()) else {
            return;
        };
        let input = self.input.clone();
        let tools = self.tools.clone();
        let history = crate::gui_history::path();
        let ctx = ctx.clone();
        self.output = None;
        self.progress = Progress {
            fraction: 0.0,
            message: tr("Salvataggio del file…", "Saving the file…").into(),
        };
        let open_window = crate::app::conversion_window(&ctx, frame);
        let initial_progress = self.progress.clone();
        let name = destination
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.begin(Work::Save, move |sender, cancel| {
            let tray_cancel = cancel.clone();
            let mut tray = Tray::with_actions(move |action| match action {
                TrayAction::Open => open_window(),
                TrayAction::Cancel => tray_cancel.store(true, Ordering::Relaxed),
            });
            let mut update_tray = |progress: &Progress| {
                tray.set(Some(TrayView::conversion(
                    &name,
                    &progress.message,
                    Some(progress.fraction),
                    cancel.load(Ordering::Relaxed),
                )));
            };
            update_tray(&initial_progress);
            let result = media_preview::save(
                &input,
                &destination,
                &settings,
                &tools,
                &stamp,
                &cancel,
                |progress| {
                    update_tray(&progress);
                    let _ = sender.try_send(Event::Progress(progress));
                    ctx.request_repaint();
                },
            )
            .map_err(|error| format!("{error:#}"));
            drop(tray);
            let cancelled = cancel.load(Ordering::Relaxed);
            let history_warning =
                record_history(history, input, settings.format, &result, cancelled)
                    .err()
                    .map(|error| format!("{error:#}"));
            let _ = sender.send(Event::Saved {
                result,
                cancelled,
                history_warning,
            });
            ctx.request_repaint();
        });
    }

    #[cfg(windows)]
    fn tick_playback(&mut self, ctx: &egui::Context) {
        let (Some(range), Some(preview)) = (self.play_range(), &self.preview) else {
            return;
        };
        if !self.transport.playing || !preview.has_audio {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(20));
        if self.transport.player.is_some()
            || self
                .transport
                .restart_at
                .is_some_and(|time| time > std::time::Instant::now())
        {
            return;
        }
        let first = self.transport.first_pass(&range, preview.duration);
        let result = self.current_settings().and_then(|settings| {
            media_preview::Playback::start_with_pass(
                self.input.clone(),
                self.tools.clone(),
                preview.stamp.clone(),
                settings,
                range.clone(),
                first,
                self.transport.looping,
            )
        });
        match result {
            Ok(player) => self.transport.player = Some(player),
            Err(error) => {
                self.transport.stop(range.start);
                self.transport.error = Some(format!("{error:#}"));
            }
        }
    }

    #[cfg(windows)]
    fn play_range(&self) -> Option<std::ops::Range<f64>> {
        let selection = self.selection?;
        let end = self
            .settings
            .limits
            .max_duration
            .filter(|v| v.is_finite() && *v > 0.0)
            .map_or(selection.end, |limit| {
                (selection.start + limit).min(selection.end)
            });
        Some(selection.start..end)
    }

    fn output_controls(&mut self, ui: &mut egui::Ui) {
        let before = self.settings.format;
        let format_label = |format: OutputFormat| {
            if format == OutputFormat::Txt {
                tr("TXT · Trascrizione", "TXT · Transcription")
            } else {
                format.label()
            }
        };
        theme::setting_card(ui, tr("Formato", "Format"), |ui| {
            ui.add_enabled_ui(!self.formats.is_empty(), |ui| {
                egui::ComboBox::from_id_salt("media_output")
                    .width(ui.available_width())
                    .height(240.)
                    .truncate()
                    .selected_text(if self.formats.is_empty() {
                        tr("Nessuna uscita disponibile", "No available output")
                    } else {
                        format_label(before)
                    })
                    .show_ui(ui, |ui| {
                        for &format in &self.formats {
                            ui.selectable_value(
                                &mut self.settings.format,
                                format,
                                format_label(format),
                            );
                        }
                    });
            });
            if before != self.settings.format {
                self.settings
                    .media_options
                    .retain(|key, _| key == "audio_volume");
                self.settings.select_output_format(self.settings.format);
                self.settings.audio.sample_rate = 0;
                // Retain the position of the gain control when switching through TXT.
                if self.settings.format == OutputFormat::Txt {
                    self.gain_dirty = true;
                }
            }
            if !self.formats.contains(&self.settings.format) {
                ui.colored_label(
                    theme::palette(ui.ctx()).error,
                    tr(
                        "Abilita un formato compatibile nelle Impostazioni.",
                        "Enable a compatible format in Settings.",
                    ),
                );
            }
            if let Some(limit) = self.settings.limits.max_duration {
                ui.weak(trf!(
                    "Durata massima · {}",
                    "Maximum duration · {}",
                    time_label(limit)
                ));
            }
            if let Some(limit) = self.settings.limits.max_bytes {
                ui.weak(trf!(
                    "Peso massimo · {:.0} kB",
                    "Maximum size · {:.0} kB",
                    limit as f64 / 1000.
                ));
            }
        });
        if self.settings.format == OutputFormat::Txt {
            theme::options_frame(ui, |ui| {
                ui.spacing_mut().combo_width = ui.available_width();
                crate::settings_ui::speech_controls(ui, &mut self.settings.speech);
                ui.weak(tr(
                    "La trascrizione usa l’intervallo selezionato e il volume originale.",
                    "Transcription uses the selected range at the original volume.",
                ));
            });
        } else if self.settings.format == OutputFormat::Gif {
            theme::setting_card(ui, tr("Audio", "Audio"), |ui| {
                ui.weak(tr(
                    "Il GIF viene salvato senza audio.",
                    "GIF files are saved without audio.",
                ));
            });
        } else if self.preview.as_ref().is_some_and(|p| !p.has_audio) {
            theme::setting_card(ui, tr("Audio", "Audio"), |ui| {
                ui.weak(tr(
                    "Il file non contiene una traccia audio.",
                    "This file has no audio stream.",
                ));
            });
        } else {
            theme::options_frame(ui, |ui| {
                ui.add_enabled_ui(self.preview.is_some(), |ui| {
                    theme::section_title(ui, tr("Volume", "Volume"), |ui| {
                        if ui.link(tr("Ripristina 0 dB", "Reset to 0 dB")).clicked() {
                            self.gain_db = 0.;
                            self.muted = false;
                            self.gain_dirty = true;
                        }
                    });
                    self.gain_dirty |= theme::editor_slider(
                        ui,
                        (ui.available_width() - 98.).max(90.),
                        !self.muted,
                        egui::Slider::new(&mut self.gain_db, -60.0..=20.0)
                            .suffix(" dB")
                            .max_decimals(2)
                            .clamping(egui::SliderClamping::Edits),
                    )
                    .changed();
                    self.gain_dirty |= ui.checkbox(&mut self.muted, tr("Muto", "Mute")).changed();
                    if self.settings.audio.normalize {
                        ui.weak(tr(
                            "Il volume viene regolato dopo la normalizzazione.",
                            "Volume is adjusted after normalization.",
                        ));
                    }
                });
            });
        }
    }

    fn profile_controls(&mut self, ui: &mut egui::Ui, ready: bool) -> (bool, bool) {
        let mut save = false;
        let mut defaults = false;
        theme::setting_card(ui, tr("Profilo", "Profile"), |ui| {
            let name = theme::editor_profile_name(ui, &mut self.profile_name);
            ui.checkbox(
                &mut self.profile_menu,
                tr("Mostra in Converti in", "Show in Convert to"),
            );
            let valid = ready && !self.profile_name.trim().is_empty();
            let label = if self.profile_id.is_some() {
                tr("Aggiorna profilo", "Update profile")
            } else {
                tr("Salva profilo", "Save profile")
            };
            let size = egui::vec2(ui.available_width(), 32.);
            save = ui
                .add_enabled(valid, theme::primary_save(ui.ctx(), label).min_size(size))
                .clicked()
                || (valid && name.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
            defaults = ui
                .add_enabled(
                    ready,
                    egui::Button::new(tr("Usa queste impostazioni", "Use these settings"))
                        .min_size(size),
                )
                .on_hover_text(tr(
                    "Usa le opzioni correnti per le conversioni successive.",
                    "Use the current options for subsequent conversions.",
                ))
                .clicked();
        });
        (save, defaults)
    }

    fn range_controls(&mut self, ui: &mut egui::Ui) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let mut reset = false;
        theme::options_frame(ui, |ui| {
            theme::section_title(ui, tr("Ritaglio", "Trim"), |ui| {
                reset = ui.link(tr("Intero file", "Entire file")).clicked();
            });
            let change = self
                .timeline
                .show(ui, selection, self.waveform.as_ref(), &self.frames);
            self.range_dirty |= change.trim;
            #[cfg(windows)]
            if let Some(time) = change.seek {
                self.transport.seek(time);
                ui.ctx().request_repaint();
            }
            self.timeline.view.controls(ui, selection.duration);
            if let Some(preview) = self.preview.as_ref().filter(|preview| preview.has_audio) {
                let view = self.timeline.view;
                self.timeline.detail.update(
                    ui.ctx(),
                    &self.input,
                    &self.tools,
                    &preview.stamp,
                    (view.zoom > 1.).then(|| view.window(selection.duration)),
                );
            }
            ui.add_space(4.);
            ui.columns(3, |columns| {
                for (index, handle, label, mut value) in [
                    (0, Handle::Start, tr("Inizio", "Start"), selection.start),
                    (1, Handle::End, tr("Fine", "End"), selection.end),
                ] {
                    let col = &mut columns[index];
                    col.label(theme::heading(label, theme::BODY));
                    if col
                        .add_sized(
                            [col.available_width(), 32.],
                            egui::DragValue::new(&mut value)
                                .range(0.0..=selection.duration)
                                .speed(0.01)
                                .fixed_decimals(3)
                                .suffix(" s"),
                        )
                        .changed()
                    {
                        selection.set(handle, value);
                        self.range_dirty = true;
                    }
                }
                let duration = &mut columns[2];
                duration.label(theme::heading(tr("Durata", "Duration"), theme::BODY));
                duration.add_sized(
                    [duration.available_width(), 32.],
                    egui::Label::new(
                        RichText::new(time_label(selection.end - selection.start)).monospace(),
                    ),
                );
            });
            ui.weak(if self.timeline.playhead.is_some() {
                tr("Clic per spostare il cursore · Trascina i bordi per ritagliare · Ctrl + rotella per lo zoom",
                    "Click to seek · Drag edges to trim · Ctrl + wheel to zoom")
            } else {
                tr("Trascina i bordi per ritagliare · Ctrl + rotella per lo zoom",
                    "Drag edges to trim · Ctrl + wheel to zoom")
            });
        });
        if reset {
            self.timeline.view = TrackView::default();
            self.reset_range();
        }
    }

    fn preview_controls(&mut self, ui: &mut egui::Ui) {
        let colors = theme::palette(ui.ctx());
        ui.horizontal(|ui| {
            ui.label(theme::heading(tr("Anteprima", "Preview"), theme::SUBTITLE));
            if let Some(preview) = &self.preview {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.weak(trf!(
                        "Originale · {}",
                        "Original · {}",
                        time_label(preview.duration)
                    ));
                });
            }
        });
        if let Some((message, error)) = &self.notice {
            ui.colored_label(if *error { colors.error } else { colors.success }, message);
        }
        if let Some(task) = &self.task {
            theme::options_frame(ui, |ui| {
                ui.label(&self.progress.message);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::ProgressBar::new(self.progress.fraction.clamp(0.0, 1.0))
                            .desired_width((ui.available_width() - 120.0).max(80.0))
                            .show_percentage(),
                    );
                    if ui.button(tr("Annulla", "Cancel")).clicked() {
                        task.cancel.store(true, Ordering::Relaxed);
                    }
                });
            });
        } else if self.preview.is_none()
            && ui
                .button(tr("Riprova anteprima", "Retry preview"))
                .clicked()
        {
            self.pending_prepare = true;
        }
        if let Some(output) = &self.output
            && ui
                .button(theme::button_text(
                    FluentIcon::Folder,
                    tr("Apri cartella risultato", "Open output folder"),
                    colors.text,
                ))
                .clicked()
            && let Some(parent) = output.parent()
            && let Err(error) = platform::open_folder(parent)
        {
            self.notify(format!("{error:#}"), true);
        }
        if let Some(preview) = &self.preview {
            for warning in &preview.warnings {
                ui.colored_label(colors.secondary, warning);
            }
        }
        ui.add_enabled_ui(!self.is_busy(), |ui| {
            #[cfg(windows)]
            if let Some(preview) = self.preview.as_ref().filter(|p| p.has_audio)
                && let Some(range) = self.play_range()
            {
                theme::options_frame(ui, |ui| {
                    self.transport
                        .controls(ui, range, preview.duration, self.timeline.focus_id)
                });
                self.timeline.playhead = Some(self.transport.position);
            }
            self.range_controls(ui);
        });
        if self.timeline.playhead.is_some() {
            ui.weak(tr(
                "Spazio per riprodurre o mettere in pausa. Invio cambia bordo sulla traccia.",
                "Space plays or pauses. Enter switches handles on the timeline.",
            ));
        } else if self.selection.is_some() {
            ui.weak(tr(
                "La timeline mostra il file originale.",
                "The timeline shows the original file.",
            ));
        }
    }

    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        frame: &eframe::Frame,
    ) -> Option<MediaEditorAction> {
        self.receive(ctx);
        if self.pending_prepare && !self.is_busy() && !self.closing && !self.back_when_idle {
            self.prepare(ctx);
        }
        if ctx.input(|input| input.viewport().close_requested())
            && let Some(task) = &self.task
        {
            task.cancel.store(true, Ordering::Relaxed);
            self.closing = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if self.closing && !self.is_busy() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.back_when_idle && !self.is_busy() {
            return Some(MediaEditorAction::Back);
        }
        #[cfg(windows)]
        let before = (
            self.selection,
            self.gain_db,
            self.muted,
            self.settings.format,
        );
        #[cfg(windows)]
        if let Some(selection) = self.selection {
            self.transport.poll(selection.start);
        }
        theme::sync_window_theme(ctx);
        let colors = theme::palette(ctx);
        let compact = theme::compact_options(ctx);
        let margin = if compact { 10 } else { 20 };
        let mut back = false;
        let mut save = false;
        let mut defaults = false;
        let mut profile = false;
        let saving = self
            .task
            .as_ref()
            .is_some_and(|task| task.kind == Work::Save);
        let ready = !self.is_busy()
            && self.preview.is_some()
            && self.formats.contains(&self.settings.format);
        egui::TopBottomPanel::top("media_editor_header")
            .frame(theme::editor_header(ctx))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let title = if MediaKind::from_path(&self.input) == MediaKind::Video {
                        tr("Editor video", "Video editor")
                    } else {
                        tr("Editor audio", "Audio editor")
                    };
                    back = theme::editor_back(ui, !saving, title);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if saving {
                            tr("Salvataggio…", "Saving…")
                        } else {
                            tr("Salva con nome…", "Save as…")
                        };
                        save = ui
                            .add_enabled(ready, theme::primary_save(ctx, label))
                            .on_hover_text("Ctrl+S")
                            .clicked()
                            || (ready
                                && ui.input_mut(|i| {
                                    i.consume_key(egui::Modifiers::COMMAND, egui::Key::S)
                                }));
                        theme::editor_filename(ui, &self.input);
                    });
                });
            });
        egui::SidePanel::right("media_editor_options")
            .exact_width(370.)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(colors.canvas)
                    .inner_margin(egui::Margin::symmetric(16, margin)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("media_options_scroll")
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = if compact { 7. } else { 10. };
                        ui.label(theme::heading(tr("Opzioni", "Options"), theme::SUBTITLE));
                        ui.add_enabled_ui(!self.is_busy(), |ui| {
                            self.output_controls(ui);
                            (profile, defaults) = self.profile_controls(ui, ready);
                        });
                    });
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(colors.canvas)
                    .inner_margin(egui::Margin::symmetric(20, margin)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("media_preview_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = if compact { 7. } else { 10. };
                        self.preview_controls(ui);
                        if self.preview.is_some()
                            && let Err(error) = self.current_settings()
                        {
                            ui.colored_label(colors.error, format!("{error:#}"));
                            save = false;
                            defaults = false;
                            profile = false;
                        }
                    });
            });
        #[cfg(windows)]
        if let Some(selection) = self.selection {
            if back
                || save
                || defaults
                || profile
                || self.is_busy()
                || ctx.input(|input| input.viewport().close_requested())
            {
                self.transport.stop(selection.start);
            } else {
                if before.0 != self.selection {
                    self.transport.seek(selection.start);
                } else if (before.1, before.2, before.3)
                    != (self.gain_db, self.muted, self.settings.format)
                {
                    self.transport.seek(self.transport.position);
                }
                self.tick_playback(ctx);
            }
        }
        if back {
            if let Some(task) = &self.task {
                task.cancel.store(true, Ordering::Relaxed);
                self.back_when_idle = true;
            } else {
                return Some(MediaEditorAction::Back);
            }
        }
        if save && !self.is_busy() {
            self.save_dialog(ctx, frame);
        }
        let action = if (defaults || profile) && !self.is_busy() {
            self.current_settings().ok().map(|settings| {
                if defaults {
                    MediaEditorAction::SetDefaults(settings)
                } else {
                    MediaEditorAction::SaveProfile {
                        id: self.profile_id.clone(),
                        name: self.profile_name.trim().into(),
                        show_in_menu: self.profile_menu,
                        settings,
                    }
                }
            })
        } else {
            None
        };
        if self.is_busy() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        if let Some((message, error)) =
            crate::gui_history::guard_close(ctx, self.is_busy(), self.closing)
        {
            self.notify(message, error);
        }
        action
    }
}
impl Drop for MediaEditor {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }
}

fn texture(ctx: &egui::Context, name: &str, pixels: &image::RgbaImage) -> egui::TextureHandle {
    ctx.load_texture(
        name,
        egui::ColorImage::from_rgba_unmultiplied(
            [pixels.width() as usize, pixels.height() as usize],
            pixels.as_raw(),
        ),
        egui::TextureOptions::LINEAR,
    )
}
fn time_label(value: f64) -> String {
    let millis = (value.max(0.0) * 1000.0).round() as u64;
    let seconds = millis / 1000;
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}.{:03}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60,
            millis % 1000
        )
    } else {
        format!("{}:{:02}.{:03}", seconds / 60, seconds % 60, millis % 1000)
    }
}
fn record_history(
    path: Option<PathBuf>,
    input: PathBuf,
    format: OutputFormat,
    result: &Result<PathBuf, String>,
    cancelled: bool,
) -> anyhow::Result<()> {
    use the_converter::queue::{JobState, QueueJob};
    let Some(path) = path else { return Ok(()) };
    let (state, outputs, error) = match result {
        Ok(output) => (JobState::Completed, vec![output.clone()], None),
        Err(_) if cancelled => (JobState::Cancelled, vec![], None),
        Err(error) => (JobState::Failed, vec![], Some(error.clone())),
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    crate::gui_history::record_async(
        path,
        QueueJob {
            id: format!("media-editor-{}-{stamp}", std::process::id()),
            input,
            format: format.label().into(),
            outputs,
            state,
            progress: if state == JobState::Completed {
                1.0
            } else {
                0.0
            },
            message: String::new(),
            error,
        },
    )
}

use anyhow::Context;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(windows)]
    fn seek_slider_does_not_round_playback_into_repeated_restarts() {
        let ctx = egui::Context::default();
        theme::configure(&ctx);
        let position = 1.0 / 3.0;
        let mut transport = Transport {
            playing: true,
            position,
            looping: true,
            ..Transport::default()
        };
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                transport.controls(ui, 0.03..1.5, 2., None);
            });
        });
        assert_eq!(transport.position, position);
        assert!(transport.restart_at.is_none());
        transport.seek(0.2);
        assert!(transport.restart_at.is_some());
        transport.stop(0.03);
        assert!(!transport.playing);
        assert!(transport.looping);
        assert_eq!(transport.position, 0.03);
        assert!(transport.restart_at.is_none());
    }

    #[test]
    #[cfg(windows)]
    fn space_controls_playback_once_per_press_and_keeps_spaces_in_names() {
        let ctx = egui::Context::default();
        theme::configure(&ctx);
        let mut transport = Transport {
            position: 0.5,
            looping: true,
            ..Default::default()
        };
        let timeline = egui::Id::new("test-timeline");
        let mut name = String::new();
        let mut name_id = None;
        let mut frame = |transport: &mut Transport, events, focus: Option<egui::Id>| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                if let Some(id) = focus {
                    ctx.memory_mut(|m| m.request_focus(id));
                }
                egui::CentralPanel::default().show(ctx, |ui| {
                    name_id = Some(theme::editor_profile_name(ui, &mut name).id);
                    transport.controls(ui, 0.1..1.5, 2., Some(timeline));
                    ui.interact(
                        ui.available_rect_before_wrap(),
                        timeline,
                        egui::Sense::click_and_drag(),
                    );
                });
            });
            name_id
        };
        let space = |pressed| egui::Event::Key {
            key: egui::Key::Space,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let name_id = frame(&mut transport, vec![], None);
        frame(&mut transport, vec![space(true)], None);
        assert!(transport.playing);
        let play_id = transport.play_id;
        frame(&mut transport, vec![space(true), space(false)], play_id);
        assert!(transport.playing, "holding Space must not pause the player");
        frame(
            &mut transport,
            vec![space(true), space(false)],
            Some(timeline),
        );
        assert!(!transport.playing);
        assert_eq!(transport.position, 0.5);
        assert!(transport.looping);
        frame(&mut transport, vec![space(true), space(false)], play_id);
        assert!(transport.playing);
        frame(
            &mut transport,
            vec![space(true), egui::Event::Text(" ".into()), space(false)],
            name_id,
        );
        assert!(transport.playing);
        assert_eq!(name, " ");
    }

    fn timeline_frame(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        timeline: &mut Timeline,
        selection: &mut Selection,
    ) -> egui::Rect {
        let mut rect = egui::Rect::NOTHING;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 500.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    rect = egui::Rect::from_min_size(
                        ui.available_rect_before_wrap().min,
                        egui::vec2(ui.available_width(), 166.0),
                    );
                    timeline.show(ui, selection, None, &[]);
                });
            },
        );
        rect
    }
    #[test]
    fn zoom_and_seek_share_the_pointer_time_without_moving_the_trim() {
        let ctx = egui::Context::default();
        theme::configure(&ctx);
        let mut timeline = Timeline {
            playhead: Some(0.),
            ..Default::default()
        };
        let original = Selection {
            start: 2.,
            end: 8.,
            duration: 10.,
        };
        let mut selection = original;
        let area = timeline_frame(&ctx, vec![], &mut timeline, &mut selection)
            .shrink2(egui::vec2(12., 18.));
        let point = |fraction| egui::pos2(area.left() + area.width() * fraction, area.center().y);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut frame = |timeline: &mut Timeline, events| {
            timeline_frame(&ctx, events, timeline, &mut selection);
            assert_eq!(selection, original);
        };
        // A same-frame click on or near a trim line must not nudge it.
        for f in [0.1, 0.202, 0.76, 0.95] {
            let pos = point(f);
            frame(&mut timeline, vec![button(pos, true), button(pos, false)]);
            assert!((timeline.playhead.unwrap() - f64::from(f) * 10.).abs() < 0.0001);
        }
        let wheel = |modifiers| egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0., 6.),
            modifiers,
        };
        frame(
            &mut timeline,
            vec![
                egui::Event::PointerMoved(point(0.7)),
                wheel(egui::Modifiers::NONE),
            ],
        );
        assert_eq!(timeline.view, TrackView::default());
        let ctrl = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
        frame(&mut timeline, vec![wheel(ctrl)]);
        let view = timeline.view;
        assert!(view.zoom > 1.);
        assert!((view.start + 7. / view.zoom - 7.).abs() < 0.0001);
        frame(
            &mut timeline,
            vec![
                button(point(0.4), true),
                egui::Event::PointerMoved(point(0.6)),
                button(point(0.6), false),
            ],
        );
        assert!((timeline.playhead.unwrap() - (view.start + 6. / view.zoom)).abs() < 0.0001);
        frame(
            &mut timeline,
            vec![
                egui::Event::PointerMoved(egui::pos2(10., 400.)),
                wheel(ctrl),
            ],
        );
        assert_eq!(timeline.view, view);
        timeline.view.zoom_by(0.001, 0.6, 10.);
        assert_eq!(timeline.view, TrackView::default());
    }

    #[test]
    fn zoomed_drag_stays_on_the_handle_grabbed_at_press() {
        let ctx = egui::Context::default();
        theme::configure(&ctx);
        let mut timeline = Timeline {
            view: TrackView {
                start: 4.,
                zoom: 5.,
            },
            playhead: Some(5.),
            ..Default::default()
        };
        let mut selection = Selection {
            start: 1.,
            end: 5.5,
            duration: 10.,
        };
        let area = timeline_frame(&ctx, vec![], &mut timeline, &mut selection)
            .shrink2(egui::vec2(12., 18.));
        let press = egui::pos2(area.left() + 0.75 * area.width() + 4., area.top());
        let end = press - egui::vec2(area.width() * 0.25, 0.);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        timeline_frame(
            &ctx,
            vec![
                button(press, true),
                egui::Event::PointerMoved(end),
                button(end, false),
            ],
            &mut timeline,
            &mut selection,
        );
        assert!((selection.end - 5.).abs() < 0.0001);
        assert_eq!(selection.start, 1.);
        assert_eq!(timeline.playhead, Some(5.));
    }

    #[test]
    #[cfg(windows)]
    fn preview_from_outside_the_selection_preserves_loop_bounds() {
        let range = 2.0..4.0;
        let mut player = Transport {
            looping: true,
            ..Default::default()
        };
        for (at, pass) in [
            (1., 1.0..4.0),
            (3., 3.0..4.0),
            (5., 5.0..8.0),
            (8., 2.0..4.0),
        ] {
            player.seek(at);
            assert_eq!(player.first_pass(&range, 8.), pass);
            assert!(player.looping);
        }
    }

    #[test]
    fn timeline_handles_coalesced_native_drag_and_keyboard_without_crossing_edges() {
        let ctx = egui::Context::default();
        theme::configure(&ctx);
        let mut timeline = Timeline::default();
        let mut selection = Selection {
            start: 1.0,
            end: 3.0,
            duration: 5.0,
        };
        let rect = timeline_frame(&ctx, vec![], &mut timeline, &mut selection)
            .shrink2(egui::vec2(12.0, 18.0));
        let start = egui::pos2(rect.left() + rect.width() / 5.0, rect.top() + 24.0);
        let target = egui::pos2(rect.left() + rect.width() / 2.0, start.y);
        timeline_frame(
            &ctx,
            vec![egui::Event::PointerMoved(start)],
            &mut timeline,
            &mut selection,
        );
        timeline_frame(
            &ctx,
            vec![
                egui::Event::PointerButton {
                    pos: start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
                egui::Event::PointerMoved(target),
            ],
            &mut timeline,
            &mut selection,
        );
        assert!((selection.start - 2.5).abs() < 0.001, "{}", selection.start);
        timeline_frame(
            &ctx,
            vec![egui::Event::PointerButton {
                pos: target,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            &mut timeline,
            &mut selection,
        );
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        };
        timeline_frame(
            &ctx,
            vec![key(egui::Key::ArrowLeft)],
            &mut timeline,
            &mut selection,
        );
        assert!((selection.start - 2.4).abs() < 0.001);
        timeline_frame(
            &ctx,
            vec![key(egui::Key::Space)],
            &mut timeline,
            &mut selection,
        );
        assert!(!timeline.selected_end);
        timeline_frame(
            &ctx,
            vec![key(egui::Key::Enter)],
            &mut timeline,
            &mut selection,
        );
        timeline_frame(
            &ctx,
            vec![key(egui::Key::ArrowRight)],
            &mut timeline,
            &mut selection,
        );
        assert!((selection.end - 3.1).abs() < 0.001);
        assert!(
            selection.start >= 0.0
                && selection.end <= selection.duration
                && selection.start < selection.end
        );
    }
    #[test]
    fn timeline_bounds_keep_positive_interval_and_support_subsecond_precision() {
        let mut selection = Selection {
            start: 1.0,
            end: 3.0,
            duration: 5.0,
        };
        selection.set(Handle::Start, 20.0);
        assert!((selection.start - 2.99).abs() < 1e-9);
        selection.set(Handle::End, -1.0);
        assert!(selection.end > selection.start);
        selection.set(Handle::Start, 0.25);
        selection.set(Handle::End, 0.75);
        assert_eq!((selection.start, selection.end), (0.25, 0.75));
    }
    #[test]
    fn profile_format_gain_and_other_options_survive_opening_editor() {
        let mut settings = ConversionSettings::default();
        settings.select_output_format(OutputFormat::Flac);
        settings
            .media_options
            .insert("audio_volume".into(), "0.123456789".into());
        settings
            .media_options
            .insert("title".into(), "Original".into());
        let mut editor = MediaEditor::new(
            PathBuf::from("input.wav"),
            settings.clone(),
            ToolPaths::default(),
            vec![OutputFormat::Mp3, OutputFormat::Flac],
        );
        editor.selection = Some(Selection::from_settings(20.0, &settings));
        let snapshot = editor.current_settings().unwrap();
        assert_eq!(snapshot.format, OutputFormat::Flac);
        assert_eq!(snapshot.media_options, settings.media_options);
        assert_eq!(snapshot.video.trim_end, settings.video.trim_end);
    }
    #[test]
    fn entire_file_clears_profile_trim_instead_of_capping_future_sources() {
        let mut settings = ConversionSettings::default();
        settings.video.trim_start = Some(3.);
        settings.video.trim_end = Some(8.);
        let mut editor = MediaEditor::new(
            PathBuf::from("input.wav"),
            settings.clone(),
            ToolPaths::default(),
            vec![OutputFormat::Mp3],
        );
        editor.selection = Some(Selection::from_settings(10., &settings));
        editor.reset_range();
        let after = editor.current_settings().unwrap();
        assert_eq!(after.video.trim_start, None);
        assert_eq!(after.video.trim_end, None);
        assert_eq!(editor.selection.unwrap().end, 10.);
    }

    #[test]
    fn transcription_target_falls_back_to_an_enabled_media_encoder() {
        for (input, expected) in [
            ("audio.wav", OutputFormat::Mp3),
            ("video.mp4", OutputFormat::Mp4),
        ] {
            let mut settings = ConversionSettings::default();
            settings.select_output_format(OutputFormat::Txt);
            let editor = MediaEditor::new(
                PathBuf::from(input),
                settings,
                ToolPaths::default(),
                vec![OutputFormat::Mp3, OutputFormat::Mp4],
            );
            assert_eq!(editor.settings.format, expected);
            assert!(!editor.formats.contains(&OutputFormat::Txt));
        }
    }
    #[test]
    fn transcription_profile_keeps_text_output_and_trim_without_encoder_or_gain_options() {
        let mut settings = ConversionSettings::default();
        settings.select_output_format(OutputFormat::Txt);
        settings.video.trim_start = Some(1.0);
        settings.video.trim_end = Some(3.0);
        settings.speech.language = "it".into();
        settings
            .media_options
            .insert("audio_volume".into(), "2".into());
        settings
            .media_options
            .insert("audio_encoder".into(), "aac".into());
        let mut editor = MediaEditor::new(
            PathBuf::from("input.wav"),
            settings.clone(),
            ToolPaths::default(),
            vec![OutputFormat::Txt, OutputFormat::Mp3],
        );
        editor.selection = Some(Selection::from_settings(10.0, &settings));
        editor.gain_db = 10.0;
        editor.muted = true;
        editor.gain_dirty = true;
        let snapshot = editor.current_settings().unwrap();
        assert_eq!(snapshot.format, OutputFormat::Txt);
        assert_eq!(snapshot.video.trim_start, Some(1.0));
        assert_eq!(snapshot.video.trim_end, Some(3.0));
        assert_eq!(snapshot.speech.language, "it");
        assert!(snapshot.media_options.is_empty());
        assert_eq!(editor.settings.media_options["audio_volume"], "2");
    }
}
