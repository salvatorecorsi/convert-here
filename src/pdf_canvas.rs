//! Interactive PDF overlays. Store points in the source page's top-left coordinate
//! system. Only the view transform knows about zoom and the extra page rotation.
use crate::theme;
use eframe::egui::{
    self, Color32, Painter, Pos2, Rect, Sense, Shape, Stroke, TextureId, Ui, Vec2, pos2, vec2,
};
use image::{ImageDecoder, RgbaImage};
use std::sync::{Arc, Weak};
use the_converter::{
    i18n::tr,
    pdf_edit::{EditPage, Mark, MarkKind, text_width},
};

type Strokes = Vec<Vec<[f32; 2]>>;

#[derive(Clone, Copy)]
pub(crate) struct View {
    rect: Rect,
    turn: u8,
    scale: f32,
}

impl View {
    fn screen(self, point: Pos2) -> Pos2 {
        let d = point.to_vec2() * self.scale;
        match self.turn {
            1 => self.rect.right_top() + vec2(-d.y, d.x),
            2 => self.rect.right_bottom() - d,
            3 => self.rect.left_bottom() + vec2(d.y, -d.x),
            _ => self.rect.min + d,
        }
    }

    fn page(self, point: Pos2) -> Pos2 {
        let p = self.rect.clamp(point);
        let a = p - self.rect.min;
        let b = self.rect.max - p;
        (match self.turn {
            1 => vec2(a.y, b.x),
            2 => b,
            3 => vec2(b.y, a.x),
            _ => a,
        } / self.scale)
            .to_pos2()
    }

    pub(crate) fn bounds(self, [x, y, w, h]: [f32; 4]) -> Rect {
        Rect::from_two_pos(self.screen(pos2(x, y)), self.screen(pos2(x + w, y + h)))
    }

    fn image(self, painter: &Painter, id: TextureId, rect: Rect) {
        let mut mesh = egui::Mesh::with_texture(id);
        mesh.add_rect_with_uv(
            rect,
            Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
            Color32::WHITE,
        );
        for v in &mut mesh.vertices {
            for _ in 0..self.turn {
                v.uv = pos2(v.uv.y, 1. - v.uv.x);
            }
        }
        painter.add(mesh);
    }
}

#[derive(Default, Copy, Clone, Eq, PartialEq)]
enum Tool {
    #[default]
    Select,
    Text,
    Ink,
    Highlight,
    Rectangle,
    Ellipse,
    Line,
    Arrow,
    Crop,
    Stamp,
}

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Self::Select => tr("Seleziona", "Select"),
            Self::Text => tr("Testo", "Text"),
            Self::Ink => tr("Penna", "Pen"),
            Self::Highlight => tr("Evidenzia", "Highlight"),
            Self::Rectangle => tr("Rettangolo", "Rectangle"),
            Self::Ellipse => tr("Ellisse", "Ellipse"),
            Self::Line => tr("Linea", "Line"),
            Self::Arrow => tr("Freccia", "Arrow"),
            Self::Crop => tr("Ritaglia", "Crop"),
            Self::Stamp => tr("Posiziona", "Place"),
        }
    }
}

// Preserve the original geometry while dragging. Never accumulate rounded
// deltas from successive frames, particularly at reduced zoom.
enum Drag {
    Draw {
        start: Pos2,
        path: Vec<[f32; 2]>,
    },
    Edit {
        start: Pos2,
        original: Mark,
        resize: bool,
    },
}

struct TextDraft {
    origin: Pos2,
    index: Option<usize>,
    text: String,
    size: f32,
    color: [u8; 3],
    focus: bool,
}

#[derive(Default)]
struct Signature {
    strokes: Strokes,
    drawing: bool,
}

pub(crate) struct Canvas {
    tool: Tool,
    selected: Option<usize>,
    drag: Option<Drag>,
    stamp: Option<Mark>,
    text: Option<TextDraft>,
    signature: Option<Signature>,
    saved_signature: Strokes,
    images: Vec<(Weak<RgbaImage>, egui::TextureHandle)>,
    color: [u8; 3],
    highlight: [u8; 3],
    width: f32,
    font_size: f32,
    error: Option<String>,
}

impl Default for Canvas {
    fn default() -> Self {
        Self {
            tool: Tool::Select,
            selected: None,
            drag: None,
            stamp: None,
            text: None,
            signature: None,
            saved_signature: Vec::new(),
            images: Vec::new(),
            color: [23, 55, 106],
            highlight: [255, 216, 0],
            width: 2.,
            font_size: 16.,
            error: None,
        }
    }
}

impl Canvas {
    pub fn deselect(&mut self) {
        self.choose(Tool::Select);
        self.text = None;
        self.signature = None;
        self.images.clear();
    }

    pub fn modal_open(&self) -> bool {
        self.text.is_some() || self.signature.is_some()
    }

    fn choose(&mut self, tool: Tool) {
        self.tool = tool;
        self.selected = None;
        self.drag = None;
        self.stamp = None;
        self.error = None;
    }

    fn place(&mut self, mark: Mark) {
        self.choose(Tool::Stamp);
        self.stamp = Some(mark);
    }

    pub fn toolbar(&mut self, ui: &mut Ui, page: &mut EditPage) -> bool {
        let mut changed = false;
        if self.selected.is_some_and(|i| i >= page.marks.len()) {
            self.deselect();
        }
        theme::menu_button(ui, tr("Aggiungi elemento", "Add element"), |ui| {
            for tool in [Tool::Text, Tool::Ink, Tool::Highlight] {
                if ui
                    .selectable_label(self.tool == tool, tool.name())
                    .clicked()
                {
                    self.choose(tool);
                    ui.close();
                }
            }
            if ui.button(tr("Immagine…", "Image…")).clicked() {
                ui.close();
                self.import_image();
            }
            if ui.button(tr("Firma…", "Signature…")).clicked() {
                ui.close();
                self.signature = Some(Signature {
                    strokes: self.saved_signature.clone(),
                    drawing: false,
                });
            }
            ui.separator();
            for tool in [Tool::Rectangle, Tool::Ellipse, Tool::Line, Tool::Arrow] {
                if ui
                    .selectable_label(self.tool == tool, tool.name())
                    .clicked()
                {
                    self.choose(tool);
                    ui.close();
                }
            }
        });
        if self.tool != Tool::Select && self.tool != Tool::Crop {
            theme::section_title(ui, self.tool.name(), |ui| {
                if ui.button(tr("Fine", "Done")).clicked() {
                    self.choose(Tool::Select);
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 7.;
            ui.spacing_mut().interact_size.y = 25.;
            if let Some(index) = self.selected {
                changed |= self.properties(ui, page, index);
            } else {
                match self.tool {
                    Tool::Select => { ui.weak(tr("Seleziona un elemento aggiunto per spostarlo, ridimensionarlo o modificarlo.", "Select an added item to move, resize or edit it.")); }
                    Tool::Stamp => { ui.strong(tr("Fai clic sulla pagina per posizionare.", "Click the page to place.")); }
                    Tool::Text => { ui.weak(tr("Fai clic sulla pagina per scrivere.", "Click the page to add text.")); }
                    Tool::Crop => {}
                    Tool::Highlight => {
                        ui.color_edit_button_srgb(&mut self.highlight);
                        ui.weak(tr("Trascina sull’area da evidenziare.", "Drag across the area to highlight."));
                    }
                    _ => {
                        ui.color_edit_button_srgb(&mut self.color);
                        thickness(ui, &mut self.width);
                        ui.weak(tr("Trascina sulla pagina per disegnare.", "Drag on the page to draw."));
                    }
                }
            }
        });
        if let Some(msg) = &self.error {
            ui.colored_label(theme::palette(ui.ctx()).error, msg);
        }
        if self.signature.is_some() {
            self.signature_dialog(ui.ctx());
        }
        if self.text.is_some() {
            changed |= self.text_dialog(ui.ctx(), page);
        }
        changed
    }

    pub fn crop_controls(&mut self, ui: &mut Ui, page: &mut EditPage) -> bool {
        let crop = self.tool == Tool::Crop;
        let size = [ui.available_width(), 32.];
        if ui
            .add_sized(
                size,
                egui::Button::new(if crop {
                    tr("Annulla ritaglio", "Cancel crop")
                } else {
                    tr("Ritaglia pagina", "Crop page")
                })
                .selected(crop),
            )
            .clicked()
        {
            self.choose(if crop { Tool::Select } else { Tool::Crop });
        }
        if self.tool == Tool::Crop {
            ui.weak(tr(
                "Trascina sull’area da mantenere. Il resto rimarrà nascosto nel PDF.",
                "Drag over the area to keep. The rest stays hidden in the PDF.",
            ));
        }
        if page.crop.is_some()
            && ui
                .add_sized(
                    size,
                    egui::Button::new(tr("Ripristina pagina", "Reset crop")),
                )
                .clicked()
        {
            self.choose(Tool::Select);
            page.crop = None;
            return true;
        }
        false
    }

    fn properties(&mut self, ui: &mut Ui, page: &mut EditPage, index: usize) -> bool {
        let mut changed = false;
        let mark = &mut page.marks[index];
        if !matches!(mark.kind, MarkKind::Image(_)) {
            changed |= ui.color_edit_button_srgb(&mut mark.color).changed();
        }
        match &mark.kind {
            MarkKind::Text { .. } => {
                if ui.button(tr("Modifica elemento", "Edit element")).clicked() {
                    self.edit_text(mark, index);
                }
            }
            MarkKind::Image(_) | MarkKind::Highlight => {}
            _ => changed |= thickness(ui, &mut mark.width),
        }
        if ui.button(tr("Duplica", "Duplicate")).clicked() {
            let mut copy = mark.clone();
            translate(&mut copy, vec2(12., 12.), page.size);
            self.selected = Some(page.marks.len());
            page.marks.push(copy);
            return true;
        }
        if ui.button(tr("Elimina", "Delete")).clicked()
            || (!self.modal_open()
                && !ui.ctx().wants_keyboard_input()
                && ui.is_enabled()
                && ui.input(|i| i.key_pressed(egui::Key::Delete)))
        {
            page.marks.remove(index);
            self.choose(Tool::Select);
            return true;
        }
        ui.weak(tr(
            "Trascina il punto blu per ridimensionare.",
            "Drag the blue handle to resize.",
        ));
        changed
    }

    fn edit_text(&mut self, mark: &Mark, index: usize) {
        if let MarkKind::Text { text, size } = &mark.kind {
            self.text = Some(TextDraft {
                origin: pos2(mark.rect[0], mark.rect[1]),
                index: Some(index),
                text: text.clone(),
                size: *size,
                color: mark.color,
                focus: true,
            });
        }
    }

    fn text_dialog(&mut self, ctx: &egui::Context, page: &mut EditPage) -> bool {
        let draft = self.text.as_mut().unwrap();
        let mut accepted = false;
        let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        egui::Modal::new(egui::Id::new("pdf-text")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 72.).clamp(200., 480.));
            ui.label(theme::heading(tr("Testo", "Text"), theme::SUBTITLE));
            let input = egui::ScrollArea::vertical()
                .max_height(145.)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut draft.text)
                            .desired_width(f32::INFINITY)
                            .desired_rows(4)
                            .char_limit(10_000),
                    )
                })
                .inner;
            if draft.focus {
                input.request_focus();
                draft.focus = false;
            }
            ui.horizontal_wrapped(|ui| {
                ui.color_edit_button_srgb(&mut draft.color);
                ui.label(tr("Dimensione", "Size"));
                ui.add(
                    egui::DragValue::new(&mut draft.size)
                        .range(4.0..=240.)
                        .suffix(" pt"),
                );
            });
            let size = text_size(&draft.text, draft.size);
            let fits = size.x <= page.size[0] && size.y <= page.size[1];
            if !fits {
                ui.colored_label(
                    theme::palette(ctx).error,
                    tr(
                        "Riduci il carattere o vai a capo per restare nella pagina.",
                        "Reduce the size or insert line breaks to fit the page.",
                    ),
                );
            }
            ui.horizontal(|ui| {
                accepted = ui
                    .add_enabled(
                        fits && !draft.text.trim().is_empty(),
                        theme::primary_button(
                            ctx,
                            theme::FluentIcon::Check,
                            tr("Applica", "Apply"),
                        ),
                    )
                    .clicked();
                cancel |= ui.button(tr("Annulla", "Cancel")).clicked();
            });
        });
        if accepted {
            let draft = self.text.take().unwrap();
            let size = text_size(&draft.text, draft.size);
            self.font_size = draft.size;
            self.color = draft.color;
            let mut mark = Mark {
                rect: [draft.origin.x, draft.origin.y, size.x, size.y],
                kind: MarkKind::Text {
                    text: draft.text,
                    size: draft.size,
                },
                color: draft.color,
                width: 1.,
            };
            translate(&mut mark, Vec2::ZERO, page.size);
            self.choose(Tool::Select);
            if let Some(index) = draft.index {
                page.marks[index] = mark;
                self.selected = Some(index);
            } else {
                self.push(page, mark);
            }
        } else if cancel {
            self.text = None;
        }
        accepted
    }

    fn signature_dialog(&mut self, ctx: &egui::Context) {
        let signature = self.signature.as_mut().unwrap();
        let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let mut import = false;
        let mut place = false;
        egui::Modal::new(egui::Id::new("pdf-signature")).show(ctx, |ui| {
            let width = (ctx.content_rect().width() - 80.).clamp(240., 500.);
            ui.set_width(width);
            ui.label(theme::heading(tr("Firma grafica", "Drawn signature"), theme::SUBTITLE));
            ui.label(tr(
                "Disegna qui o importa un’immagine. Puoi riusare il disegno in questa sessione. La firma è solo grafica, senza certificato digitale.",
                "Draw here or import an image. You can reuse the drawing in this session. This is a visual signature without a digital certificate.",
            ));
            let (pad, response) = ui.allocate_exact_size(vec2(width, width * 0.36), Sense::drag());
            let painter = ui.painter_at(pad);
            painter.rect_filled(pad, 4., Color32::WHITE);
            let view = View { rect: pad, turn: 0, scale: width / 500. };
            // Store pad coordinates independently of the window dimensions.
            if let Some(start) = press(ui, &response) {
                signature.strokes.push(vec![view.page(start).into()]);
                signature.drawing = true;
            }
            if signature.drawing {
                if let Some(path) = signature.strokes.last_mut() {
                    collect_points(ui, view, path);
                }
                signature.drawing = ui.input(|i| i.pointer.primary_down());
            }
            for path in &signature.strokes {
                paint_path(&painter, path.iter().map(|p| view.screen((*p).into())).collect(),
                    Stroke::new(3. * view.scale, Color32::from_rgb(22, 44, 89)));
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button(tr("Annulla tratto", "Undo stroke")).clicked() {
                    signature.strokes.pop();
                }
                if ui.button(tr("Pulisci", "Clear")).clicked() {
                    signature.strokes.clear();
                }
                import = ui.button(tr("Importa immagine", "Import image")).clicked();
            });
            ui.horizontal_wrapped(|ui| {
                place = ui.add_enabled(!signature.strokes.is_empty(), theme::primary_button(ctx,theme::FluentIcon::Check,tr("Posiziona firma", "Place signature"))).clicked();
                cancel |= ui.button(tr("Annulla", "Cancel")).clicked();
            });
        });
        if place {
            self.saved_signature = self.signature.take().unwrap().strokes;
            let mut mark = ink(self.saved_signature.clone(), [22, 44, 89], 3.);
            let scale = (170. / mark.rect[2]).min(60. / mark.rect[3]).min(1.);
            mark.rect[2] *= scale;
            mark.rect[3] *= scale;
            mark.width = (mark.width * scale).max(0.8);
            self.place(mark);
        } else if cancel || import {
            self.signature = None;
            if import {
                self.import_image();
            }
        }
    }

    fn import_image(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter(
                tr("Immagine", "Image"),
                &["png", "jpg", "jpeg", "webp", "bmp"],
            )
            .pick_file()
        else {
            return;
        };
        match read_image(&path) {
            Ok(image) => {
                let (w, h) = (image.width() as f32, image.height() as f32);
                let scale = (180. / w.max(h)).min(1.);
                self.place(Mark {
                    rect: [0., 0., w * scale, h * scale],
                    kind: MarkKind::Image(Arc::new(image)),
                    color: self.color,
                    width: 1.,
                });
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }

    fn push(&mut self, page: &mut EditPage, mark: Mark) {
        if self.tool != Tool::Ink && self.tool != Tool::Highlight {
            self.choose(Tool::Select);
            self.selected = Some(page.marks.len());
        }
        page.marks.push(mark);
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        page: &mut EditPage,
        texture: Option<TextureId>,
        scale: f32,
    ) -> bool {
        let [w, h] = page.size;
        let size = if page.rotation % 2 == 1 {
            vec2(h, w)
        } else {
            vec2(w, h)
        } * scale;
        let width = ui.available_width().max(size.x);
        let (id, outer) = ui.allocate_space(vec2(width, size.y));
        let rect = Rect::from_center_size(outer.center(), size);
        let response = ui.interact(rect, id, Sense::click_and_drag());
        let view = View {
            rect,
            turn: page.rotation,
            scale,
        };
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0., Color32::WHITE);
        if let Some(id) = texture {
            view.image(&painter, id, rect);
        }
        let mut changed = false;
        let mut pending = None;
        let mut crop = page.crop;
        if !self.modal_open() && ui.is_enabled() {
            if response.hovered() {
                ui.ctx().set_cursor_icon(match self.tool {
                    Tool::Select => egui::CursorIcon::Default,
                    Tool::Text => egui::CursorIcon::Text,
                    _ => egui::CursorIcon::Crosshair,
                });
            }
            if let Some(point) = press(ui, &response) {
                changed |= self.start(page, view, point);
            }
            if response.double_clicked()
                && let Some(i) = self.selected
            {
                self.drag = None;
                self.edit_text(&page.marks[i], i);
            }
            if let Some(drag) = self.drag.take() {
                let down = ui.input(|i| i.pointer.primary_down());
                if let Some(point) = ui.input(|i| i.pointer.latest_pos()) {
                    let end = view.page(point);
                    match drag {
                        Drag::Edit {
                            start,
                            original,
                            resize,
                        } => {
                            if let Some(i) = self.selected
                                && start != end
                            {
                                let mut mark = original.clone();
                                if resize {
                                    resize_mark(&mut mark, end - start, page.size);
                                } else {
                                    translate(&mut mark, end - start, page.size);
                                }
                                if !down {
                                    page.marks[i] = mark;
                                    changed = true;
                                } else {
                                    pending = Some(mark);
                                }
                            }
                            if down {
                                self.drag = Some(Drag::Edit {
                                    start,
                                    original,
                                    resize,
                                });
                            }
                        }
                        Drag::Draw { start, mut path } => {
                            if self.tool == Tool::Ink {
                                collect_points(ui, view, &mut path);
                                if down {
                                    paint_path(
                                        &painter,
                                        path.iter().map(|p| view.screen((*p).into())).collect(),
                                        Stroke::new(
                                            self.width * scale,
                                            Color32::from_rgb(
                                                self.color[0],
                                                self.color[1],
                                                self.color[2],
                                            ),
                                        ),
                                    );
                                } else {
                                    self.push(
                                        page,
                                        ink(
                                            vec![std::mem::take(&mut path)],
                                            self.color,
                                            self.width,
                                        ),
                                    );
                                    changed = true;
                                }
                            } else if self.tool == Tool::Crop {
                                let bounds = Rect::from_two_pos(start, end);
                                if bounds.width().min(bounds.height()) >= 2. {
                                    crop = Some(as_rect(bounds));
                                    if !down {
                                        page.crop = crop;
                                        self.choose(Tool::Select);
                                        changed = true;
                                    }
                                }
                            } else if let Some(mark) = self.shape(start, end) {
                                if down {
                                    pending = Some(mark);
                                } else {
                                    self.push(page, mark);
                                    changed = true;
                                }
                            }
                            if down {
                                self.drag = Some(Drag::Draw { start, path });
                            }
                        }
                    }
                }
            }
        }
        self.images.retain(|(image, _)| image.strong_count() > 0);
        for (i, mark) in page.marks.iter().enumerate() {
            let mark = if self.selected == Some(i) {
                pending.as_ref().unwrap_or(mark)
            } else {
                mark
            };
            self.paint_mark(&painter, view, mark);
        }
        if let Some(i) = self.selected {
            let mark = pending.as_ref().unwrap_or(&page.marks[i]);
            let blue = Color32::from_rgb(0, 100, 205);
            painter.rect_stroke(
                view.bounds(mark.rect).expand(3.),
                2.,
                Stroke::new(1.5_f32, blue),
                egui::StrokeKind::Middle,
            );
            let at = view.screen(handle(mark));
            painter.circle_filled(at, 6., Color32::WHITE);
            painter.circle_filled(at, 4.5, blue);
        } else if let Some(mark) = pending {
            self.paint_mark(&painter, view, &mark);
        }
        if let Some(crop) = crop {
            shade_crop(&painter, view, crop);
        }
        changed
    }

    fn start(&mut self, page: &mut EditPage, view: View, point: Pos2) -> bool {
        let start = view.page(point);
        match self.tool {
            Tool::Select => {
                let resize = self
                    .selected
                    .is_some_and(|i| view.screen(handle(&page.marks[i])).distance(point) <= 9.);
                if !resize {
                    self.selected = page
                        .marks
                        .iter()
                        .rposition(|mark| hit(mark, start, 4. / view.scale));
                }
                self.drag = self.selected.map(|i| Drag::Edit {
                    start,
                    original: page.marks[i].clone(),
                    resize,
                });
            }
            Tool::Text => {
                self.text = Some(TextDraft {
                    origin: start,
                    index: None,
                    text: String::new(),
                    size: self.font_size,
                    color: self.color,
                    focus: true,
                });
            }
            Tool::Stamp => {
                if let Some(mut mark) = self.stamp.take() {
                    let scale = (page.size[0] / mark.rect[2])
                        .min(page.size[1] / mark.rect[3])
                        .min(1.);
                    let w = mark.rect[2] * scale;
                    let h = mark.rect[3] * scale;
                    mark.rect = [start.x - w * 0.5, start.y - h * 0.5, w, h];
                    translate(&mut mark, Vec2::ZERO, page.size);
                    self.push(page, mark);
                    return true;
                }
            }
            _ => {
                self.drag = Some(Drag::Draw {
                    start,
                    path: vec![start.into()],
                })
            }
        }
        false
    }

    fn shape(&self, start: Pos2, end: Pos2) -> Option<Mark> {
        let (rect, kind) = match self.tool {
            Tool::Arrow | Tool::Line if start.distance(end) > 0.5 => (
                [start.x, start.y, end.x - start.x, end.y - start.y],
                if self.tool == Tool::Arrow {
                    MarkKind::Arrow
                } else {
                    MarkKind::Line
                },
            ),
            Tool::Highlight | Tool::Ellipse | Tool::Rectangle => {
                let rect = Rect::from_two_pos(start, end);
                if rect.width().min(rect.height()) < 0.5 {
                    return None;
                }
                (
                    as_rect(rect),
                    match self.tool {
                        Tool::Highlight => MarkKind::Highlight,
                        Tool::Ellipse => MarkKind::Ellipse,
                        _ => MarkKind::Rectangle,
                    },
                )
            }
            _ => return None,
        };
        Some(Mark {
            rect,
            width: self.width,
            color: if self.tool == Tool::Highlight {
                self.highlight
            } else {
                self.color
            },
            kind,
        })
    }

    /// Thumbnails share the same coordinate transform and textures as the canvas.
    pub fn thumbnail(
        &mut self,
        painter: &Painter,
        page: &EditPage,
        texture: Option<TextureId>,
        center: Pos2,
    ) {
        self.preview(
            painter,
            page,
            texture,
            center,
            82. / page.size[0].max(page.size[1]),
        );
    }

    pub(crate) fn preview(
        &mut self,
        painter: &Painter,
        page: &EditPage,
        texture: Option<TextureId>,
        center: Pos2,
        scale: f32,
    ) -> View {
        let [w, h] = page.size;
        let size = if page.rotation % 2 == 1 {
            vec2(h, w)
        } else {
            vec2(w, h)
        };
        let rect = Rect::from_center_size(center, size * scale);
        let view = View {
            rect,
            turn: page.rotation,
            scale,
        };
        let painter = painter.with_clip_rect(rect);
        painter.rect_filled(rect, 0., Color32::WHITE);
        if let Some(id) = texture {
            view.image(&painter, id, rect);
        }
        for mark in &page.marks {
            self.paint_mark(&painter, view, mark);
        }
        if let Some(crop) = page.crop {
            shade_crop(&painter, view, crop);
        }
        view
    }

    fn paint_mark(&mut self, painter: &Painter, view: View, mark: &Mark) {
        let [x, y, w, h] = mark.rect;
        let rect = view.bounds(mark.rect);
        let [r, g, b] = mark.color;
        let color = Color32::from_rgb(r, g, b);
        let stroke = Stroke::new(mark.width * view.scale, color);
        match &mark.kind {
            MarkKind::Highlight => {
                painter.rect_filled(rect, 0., Color32::from_rgba_unmultiplied(r, g, b, 89));
            }
            MarkKind::Rectangle => {
                painter.rect_stroke(rect, 0., stroke, egui::StrokeKind::Middle);
            }
            MarkKind::Ellipse => {
                painter.add(Shape::ellipse_stroke(
                    rect.center(),
                    rect.size() / 2.,
                    stroke,
                ));
            }
            MarkKind::Line | MarkKind::Arrow => {
                let start = view.screen(pos2(x, y));
                let end = view.screen(pos2(x + w, y + h));
                painter.line_segment([start, end], stroke);
                if matches!(mark.kind, MarkKind::Arrow) && start != end {
                    let d = end - start;
                    let head = d.normalized()
                        * (d.length() * 0.4).min((mark.width * 4.).max(8.) * view.scale);
                    let side = head.rot90() * 0.45;
                    painter.add(Shape::line(
                        vec![end - head + side, end, end - head - side],
                        stroke,
                    ));
                }
            }
            MarkKind::Ink(strokes) => {
                for path in strokes {
                    paint_path(
                        painter,
                        path.iter()
                            .map(|[u, v]| view.screen(pos2(x + w * u, y + h * v)))
                            .collect(),
                        stroke,
                    );
                }
            }
            MarkKind::Image(image) => {
                let key = Arc::downgrade(image);
                let id = if let Some((_, texture)) =
                    self.images.iter().find(|(weak, _)| weak.ptr_eq(&key))
                {
                    texture.id()
                } else {
                    let max = painter.ctx().input(|i| i.max_texture_side).min(2048) as u32;
                    let thumb;
                    let image = if image.width().max(image.height()) > max {
                        thumb = image::imageops::resize(
                            &**image,
                            (image.width() * max / image.width().max(image.height())).max(1),
                            (image.height() * max / image.width().max(image.height())).max(1),
                            image::imageops::FilterType::Triangle,
                        );
                        &thumb
                    } else {
                        image.as_ref()
                    };
                    let pixels = egui::ColorImage::from_rgba_unmultiplied(
                        [image.width() as usize, image.height() as usize],
                        image.as_raw(),
                    );
                    let texture = painter.ctx().load_texture(
                        "pdf-image",
                        pixels,
                        egui::TextureOptions::LINEAR,
                    );
                    let id = texture.id();
                    self.images.push((key, texture));
                    id
                };
                view.image(painter, id, rect);
            }
            MarkKind::Text { text, size } => {
                let font = egui::FontId::new(
                    (size * view.scale).clamp(1., 320.),
                    egui::FontFamily::Name("PDF Ubuntu".into()),
                );
                for (i, line) in text.lines().enumerate() {
                    let galley = painter.layout_no_wrap(line.to_owned(), font.clone(), color);
                    let baseline = galley
                        .rows
                        .first()
                        .and_then(|r| r.glyphs.first())
                        .map_or(0., |g| g.pos.y);
                    let top = y + (i as f32 * 1.2 + 0.9) * size - baseline / view.scale;
                    painter.add(
                        egui::epaint::TextShape::new(view.screen(pos2(x, top)), galley, color)
                            .with_angle(std::f32::consts::FRAC_PI_2 * view.turn as f32),
                    );
                }
            }
        }
    }
}

fn read_image(path: &std::path::Path) -> anyhow::Result<RgbaImage> {
    let mut decoder = image::ImageReader::open(path)?
        .with_guessed_format()?
        .into_decoder()?;
    let (w, h) = decoder.dimensions();
    anyhow::ensure!(
        w > 0 && h > 0 && w <= 32768 && h <= 32768 && u64::from(w) * u64::from(h) <= 24_000_000,
        tr(
            "Scegli un’immagine fino a 24 megapixel.",
            "Choose an image up to 24 megapixels."
        )
    );
    let orientation = decoder.orientation()?;
    let mut image = image::DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image.into_rgba8())
}

fn press(ui: &Ui, response: &egui::Response) -> Option<Pos2> {
    // press_origin() is already cleared when press and release arrive in
    // the same frame. Read the press event so short clicks still place marks.
    let start = ui.input(|i| {
        i.events.iter().find_map(|event| match event {
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                ..
            } => Some(*pos),
            _ => None,
        })
    })?;
    (response.rect.contains(start)
        && ui.clip_rect().contains(start)
        && ui.ctx().layer_id_at(start) == Some(ui.layer_id())
        && (response.contains_pointer()
            || response.is_pointer_button_down_on()
            || response.drag_started()))
    .then_some(start)
}

fn collect_points(ui: &Ui, view: View, path: &mut Vec<[f32; 2]>) {
    ui.input(|i| {
        // Keep intermediate pen samples even when the display refresh is slow.
        let mut active = !i.pointer.primary_pressed();
        for event in &i.events {
            match event {
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    pressed,
                    ..
                } => active = *pressed,
                egui::Event::PointerMoved(p) if active => {
                    let point = view.page(*p);
                    if path
                        .last()
                        .is_none_or(|x| Pos2::from(*x).distance(point) * view.scale > 0.45)
                    {
                        path.push(point.into());
                    }
                }
                _ => {}
            }
        }
    });
}

fn paint_path(painter: &Painter, path: Vec<Pos2>, stroke: Stroke) {
    if let [p] = path.as_slice() {
        painter.circle_filled(*p, stroke.width / 2., stroke.color);
    } else if !path.is_empty() {
        painter.add(Shape::line(path, stroke));
    }
}

fn thickness(ui: &mut Ui, value: &mut f32) -> bool {
    ui.label(tr("Spessore", "Thickness"));
    ui.add(
        egui::DragValue::new(value)
            .range(0.25..=30.)
            .speed(0.1)
            .suffix(" pt"),
    )
    .changed()
}

fn text_size(text: &str, size: f32) -> Vec2 {
    vec2(
        text_width(text, size).max(1.),
        size * 1.2 * text.lines().count().max(1) as f32,
    )
}

fn as_rect(rect: Rect) -> [f32; 4] {
    [rect.left(), rect.top(), rect.width(), rect.height()]
}

fn ink(mut strokes: Strokes, color: [u8; 3], width: f32) -> Mark {
    let mut rect = Rect::NOTHING;
    for p in strokes.iter().flatten() {
        rect.extend_with((*p).into());
    }
    let size = rect.size().max(Vec2::splat(0.5));
    for p in strokes.iter_mut().flatten() {
        let normalized = (Pos2::from(*p) - rect.min) / size;
        *p = normalized.clamp(Vec2::ZERO, Vec2::splat(1.)).into();
    }
    Mark {
        rect: [rect.min.x, rect.min.y, size.x, size.y],
        color,
        width,
        kind: MarkKind::Ink(strokes),
    }
}

fn shade_crop(painter: &Painter, view: View, crop: [f32; 4]) {
    let r = view.rect;
    let c = view.bounds(crop);
    for rect in [
        Rect::from_min_max(r.min, pos2(r.max.x, c.min.y)),
        Rect::from_min_max(pos2(r.min.x, c.max.y), r.max),
        Rect::from_min_max(pos2(r.min.x, c.min.y), c.left_bottom()),
        Rect::from_min_max(c.right_top(), pos2(r.max.x, c.max.y)),
    ] {
        painter.rect_filled(rect, 0., Color32::from_black_alpha(140));
    }
    painter.rect_stroke(
        c,
        0.,
        Stroke::new(1.5_f32, Color32::from_rgb(0, 100, 205)),
        egui::StrokeKind::Inside,
    );
}

fn handle(mark: &Mark) -> Pos2 {
    let [x, y, w, h] = mark.rect;
    pos2(x + w, y + h)
}

fn hit(mark: &Mark, point: Pos2, tolerance: f32) -> bool {
    let [x, y, w, h] = mark.rect;
    let origin = pos2(x, y);
    let radius = tolerance + mark.width * 0.5;
    if matches!(mark.kind, MarkKind::Line | MarkKind::Arrow) {
        let d = vec2(w, h);
        let t = ((point - origin).dot(d) / d.length_sq().max(f32::EPSILON)).clamp(0., 1.);
        point.distance(origin + t * d) <= radius
    } else {
        Rect::from_two_pos(origin, handle(mark))
            .expand(radius)
            .contains(point)
    }
}

fn translate(mark: &mut Mark, delta: Vec2, page: [f32; 2]) {
    let [x, y, w, h] = mark.rect;
    // Endpoint-based bounds also cover lines drawn right-to-left or upwards.
    let shift = |p: f32, d: f32, length: f32, limit: f32| {
        let lo = (-length).max(0.);
        (p + d).clamp(lo, (limit - length.max(0.)).max(lo))
    };
    mark.rect[0] = shift(x, delta.x, w, page[0]);
    mark.rect[1] = shift(y, delta.y, h, page[1]);
}

fn resize_mark(mark: &mut Mark, delta: Vec2, page: [f32; 2]) {
    let [x, y, w, h] = mark.rect;
    let room = vec2(page[0] - x, page[1] - y).max(Vec2::ZERO);
    let size = vec2(w, h);
    let next = size + delta;
    let new_size = match &mut mark.kind {
        MarkKind::Line | MarkKind::Arrow => {
            let end = next.clamp(vec2(-x, -y), room);
            if end.length() < 0.5 {
                return;
            }
            end
        }
        MarkKind::Image(_) | MarkKind::Ink(_) | MarkKind::Text { .. } => {
            let max = (room.x / w).min(room.y / h);
            if max <= 0. {
                return;
            }
            let factor = (next.dot(size) / size.length_sq()).clamp((2. / w.max(h)).min(max), max);
            if let MarkKind::Text { size: font, .. } = &mut mark.kind {
                let new_font = (*font * factor).clamp(4., 240.);
                let target = size * (new_font / *font);
                if target.x > room.x || target.y > room.y {
                    return;
                }
                *font = new_font;
                target
            } else {
                size * factor
            }
        }
        _ => next.clamp(Vec2::splat(1.).min(room), room),
    };
    mark.rect[2] = new_size.x;
    mark.rect[3] = new_size.y;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoomed_view_roundtrips_all_four_rotations() {
        for turn in 0..4 {
            let size = if turn % 2 == 1 {
                vec2(300., 200.)
            } else {
                vec2(200., 300.)
            };
            let view = View {
                rect: Rect::from_min_size(pos2(-72., 51.), size * 2.5),
                scale: 2.5,
                turn,
            };
            for point in [pos2(0., 0.), pos2(200., 300.), pos2(78., 123.)] {
                assert_eq!(view.page(view.screen(point)), point);
            }
            assert_eq!(view.bounds([0., 0., 200., 300.]), view.rect);
        }
    }

    #[test]
    fn signature_preserves_separate_strokes_and_dots_at_any_size() {
        let mut signature = ink(
            vec![vec![[110., 80.], [200., 35.]], vec![[180., 50.]]],
            [0, 0, 128],
            1.5,
        );
        assert_eq!(signature.rect, [110., 35., 90., 45.]);
        resize_mark(&mut signature, vec2(90., 45.), [400., 400.]);
        assert_eq!(signature.rect, [110., 35., 180., 90.]);
        let MarkKind::Ink(strokes) = signature.kind else {
            panic!("expected ink")
        };
        assert_eq!(strokes[0], [[0., 1.], [1., 0.]]);
        assert_eq!(strokes[1], [[70. / 90., 15. / 45.]]);
    }

    #[test]
    fn backward_arrow_keeps_both_endpoints_inside_page() {
        let canvas = Canvas {
            tool: Tool::Arrow,
            ..Default::default()
        };
        let mut arrow = canvas.shape(pos2(90., 80.), pos2(50., 30.)).unwrap();
        translate(&mut arrow, vec2(-120., -100.), [100., 100.]);
        assert_eq!(arrow.rect, [40., 50., -40., -50.]);
        assert!(hit(&arrow, pos2(20., 25.), 2.));
        assert!(!hit(&arrow, pos2(0., 50.), 2.));
        resize_mark(&mut arrow, vec2(130., -120.), [100., 100.]);
        assert_eq!(handle(&arrow), pos2(100., 0.));
    }

    #[test]
    fn rotated_page_drag_commits_only_on_release() {
        let ctx = egui::Context::default();
        let mut canvas = Canvas {
            tool: Tool::Rectangle,
            ..Default::default()
        };
        let mut page = EditPage {
            source: None,
            size: [200., 300.],
            rotation: 1,
            crop: None,
            marks: vec![],
        };
        let mut frame = |events| {
            let mut changed = false;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400., 300.))),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        changed |= canvas.show(ui, &mut page, None, 1.);
                    });
            });
            changed
        };
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };
        let a = pos2(310., 20.);
        let b = pos2(240., 80.);
        assert!(!frame(vec![]));
        assert!(!frame(vec![egui::Event::PointerMoved(a), button(a, true)]));
        assert!(!frame(vec![egui::Event::PointerMoved(b)]));
        assert!(frame(vec![button(b, false)]));
        assert_eq!(page.marks.len(), 1);
        assert_eq!(page.marks[0].rect, [20., 40., 60., 70.]);
    }

    #[test]
    fn quick_click_places_signature_once_and_selects_it() {
        let ctx = egui::Context::default();
        let mut canvas = Canvas::default();
        canvas.place(ink(vec![vec![[0., 0.], [60., 20.]]], [10, 20, 30], 1.));
        let mut page = EditPage {
            source: None,
            size: [300., 200.],
            rotation: 0,
            crop: None,
            marks: vec![],
        };
        let point = pos2(150., 100.);
        let button = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };
        for events in [
            vec![],
            vec![
                egui::Event::PointerMoved(point),
                button(true),
                button(false),
            ],
            vec![],
        ] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(300., 200.))),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        canvas.show(ui, &mut page, None, 1.);
                    });
            });
        }
        assert_eq!(canvas.selected, Some(0));
        assert_eq!(page.marks.len(), 1);
        assert_eq!(page.marks[0].rect, [120., 90., 60., 20.]);
    }
}
