//! Interactive editor. A preview owns the exact bytes later saved by the worker.
use crate::theme::{self, FluentIcon};
use eframe::egui;
use image::RgbaImage;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use the_converter::{i18n::tr, trf};
use the_converter::{
    image_edit::{
        self, CanvasAnchor, CanvasFit, CanvasSettings, EncodedImage, ImageEditSettings,
        NormalizedCrop, ResizeSettings,
    },
    model::{ConversionLimits, ConversionSettings, MediaKind, OutputFormat, PdfAction},
    page_layout::{
        self, ImageFit, PageInput, PageLayoutSettings, PageOrientation, PaperSize,
        PreparedPageDocument, TextAlign,
    },
    platform::display_path,
    tools::ToolPaths,
};

const PREVIEW_DELAY: Duration = Duration::from_millis(250);
const PREVIEW_SIDE: u32 = 1600;
const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;

pub(crate) enum EditorAction {
    Back,
    SaveProfile {
        id: Option<String>,
        name: String,
        show_in_menu: bool,
        settings: ConversionSettings,
    },
    SetDefaults(ConversionSettings),
}

enum Content {
    Image(Option<Arc<RgbaImage>>),
    Text(String),
}
enum PreviewData {
    Image(EncodedImage),
    Pdf(PreparedPageDocument, Option<u64>),
}
impl PreviewData {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Image(image) => &image.bytes,
            Self::Pdf(pdf, _) => pdf.bytes(),
        }
    }
    fn target_met(&self) -> bool {
        match self {
            Self::Image(image) => image.target_met,
            Self::Pdf(pdf, limit) => limit.is_none_or(|limit| pdf.exact_bytes() <= limit),
        }
    }
    fn pages(&self) -> usize {
        match self {
            Self::Image(_) => 1,
            Self::Pdf(pdf, _) => pdf.page_count(),
        }
    }
}
enum WorkOutput {
    LoadedImage(Arc<RgbaImage>, RgbaImage),
    LoadedText(String),
    Preview(PreviewData, RgbaImage),
    Page(usize, RgbaImage),
    SaveFinished {
        result: Result<PathBuf, String>,
        cancelled: bool,
        history_warning: Option<String>,
    },
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkKind {
    Load,
    Preview,
    Page,
    Save,
}
struct Task {
    kind: WorkKind,
    source_epoch: u64,
    revision: u64,
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Result<WorkOutput, String>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DetailKey {
    source_epoch: u64,
    revision: u64,
    crop: bool,
    bounds: [u32; 4],
    tile_side: u32,
}
struct DetailTile {
    rect: [u32; 4],
    texture: egui::TextureHandle,
}
struct DetailCache {
    key: DetailKey,
    tiles: Vec<DetailTile>,
}

pub(crate) struct ImageEditor {
    content: Content,
    input: Option<PathBuf>,
    settings: ConversionSettings,
    tools: ToolPaths,
    formats: Vec<OutputFormat>,
    source_epoch: u64,
    revision: u64,
    preview_revision: u64,
    changed_at: Instant,
    pending_load: bool,
    dirty: bool,
    task: Option<Task>,
    preview: Option<Arc<PreviewData>>,
    preview_texture: Option<egui::TextureHandle>,
    source_texture: Option<egui::TextureHandle>,
    page: usize,
    shown_page: usize,
    crop_mode: bool,
    crop_start: Option<egui::Pos2>,
    crop_drag: Option<NormalizedCrop>,
    profile_id: Option<String>,
    profile_name: String,
    profile_menu: bool,
    notice: Option<(String, bool)>,
    zoom: f32,
    detail: bool,
    detail_cache: Option<DetailCache>,
    closing: bool,
}

pub(crate) fn editable(path: &Path) -> bool {
    MediaKind::from_path(path) == MediaKind::Image
        || path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
}

impl ImageEditor {
    pub(crate) fn new(
        input: Option<PathBuf>,
        text: bool,
        mut settings: ConversionSettings,
        tools: ToolPaths,
        formats: Vec<OutputFormat>,
    ) -> Self {
        let formats: Vec<_> = formats
            .into_iter()
            .filter(|format| {
                matches!(
                    format,
                    OutputFormat::Png | OutputFormat::Jpg | OutputFormat::Webp | OutputFormat::Pdf
                )
            })
            .collect();
        if text {
            settings.format = OutputFormat::Pdf;
            settings.image.edit = None;
            settings
                .image
                .page
                .get_or_insert_with(PageLayoutSettings::default);
        } else {
            if !formats.contains(&settings.format) {
                settings.format = formats.first().copied().unwrap_or(OutputFormat::Png);
            }
            if settings.image.edit.is_none() {
                let mut edit = ImageEditSettings::default();
                if let Some(width) = settings.image.width {
                    edit.resize = Some(ResizeSettings {
                        width: Some(width),
                        ..Default::default()
                    });
                }
                settings.image.edit = Some(edit);
            }
            if settings.format == OutputFormat::Pdf {
                settings
                    .image
                    .page
                    .get_or_insert_with(PageLayoutSettings::default);
            }
        }
        settings.pdf.action = PdfAction::Compress;
        let pending_load = input.is_some();
        Self {
            content: if text {
                Content::Text(String::new())
            } else {
                Content::Image(None)
            },
            input,
            settings,
            tools,
            formats,
            source_epoch: 1,
            revision: 1,
            preview_revision: 0,
            changed_at: Instant::now() - PREVIEW_DELAY,
            pending_load,
            dirty: pending_load || text,
            task: None,
            preview: None,
            preview_texture: None,
            source_texture: None,
            page: 0,
            shown_page: 0,
            crop_mode: false,
            crop_start: None,
            crop_drag: None,
            profile_id: None,
            profile_name: String::new(),
            profile_menu: true,
            notice: None,
            zoom: 1.0,
            detail: false,
            detail_cache: None,
            closing: false,
        }
    }

    pub(crate) fn editing_profile(&mut self, id: String, name: String, show_in_menu: bool) {
        self.profile_id = Some(id);
        self.profile_name = name;
        self.profile_menu = show_in_menu;
    }
    pub(crate) fn notify(&mut self, message: String, error: bool) {
        self.notice = Some((message, error));
    }
    fn is_text(&self) -> bool {
        matches!(self.content, Content::Text(_))
    }
    fn saving(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|task| task.kind == WorkKind::Save)
    }
    fn can_save(&self) -> bool {
        self.task.is_none()
            && self.preview_revision == self.revision
            && !self.dirty
            && self.formats.contains(&self.settings.format)
            && self.preview.as_ref().is_some_and(|preview| {
                preview.target_met()
                    && self
                        .settings
                        .limits
                        .check_bytes(preview.bytes().len() as u64)
                        .is_ok()
            })
    }
    fn source_dimensions(&self) -> Option<(u32, u32)> {
        match &self.content {
            Content::Image(Some(image)) => Some(image.dimensions()),
            _ => None,
        }
    }
    fn changed(&mut self) {
        self.closing = false;
        self.revision = self.revision.wrapping_add(1);
        self.changed_at = Instant::now();
        self.dirty = self.is_text() || self.source_dimensions().is_some() || self.pending_load;
        self.page = 0;
        if let Some(task) = &self.task
            && task.kind != WorkKind::Load
            && task.kind != WorkKind::Save
        {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }
    fn set_input(&mut self, input: PathBuf) {
        if let Some(task) = &self.task {
            task.cancel.store(true, Ordering::Relaxed);
        }
        self.source_epoch = self.source_epoch.wrapping_add(1);
        self.input = Some(input);
        self.pending_load = true;
        match &mut self.content {
            Content::Image(pixels) => *pixels = None,
            Content::Text(text) => text.clear(),
        }
        self.preview = None;
        self.source_texture = None;
        self.preview_texture = None;
        self.detail_cache = None;
        self.detail = false;
        self.zoom = 1.;
        self.crop_start = None;
        self.crop_drag = None;
        self.notice = None;
        self.changed();
    }

    fn spawn(
        &mut self,
        kind: WorkKind,
        ctx: &egui::Context,
        work: impl FnOnce(Arc<AtomicBool>) -> anyhow::Result<WorkOutput> + Send + 'static,
    ) {
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.task = Some(Task {
            kind,
            source_epoch: self.source_epoch,
            revision: self.revision,
            cancel: cancel.clone(),
            receiver,
        });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = work(cancel).map_err(|error| format!("{error:#}"));
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }
    fn texture(ctx: &egui::Context, name: &str, image: &RgbaImage) -> egui::TextureHandle {
        ctx.load_texture(
            name,
            egui::ColorImage::from_rgba_unmultiplied(
                [image.width() as usize, image.height() as usize],
                image.as_raw(),
            ),
            egui::TextureOptions::LINEAR,
        )
    }
    fn receive(&mut self, ctx: &egui::Context) {
        let Some(task) = &self.task else {
            return;
        };
        let result = match task.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(tr(
                "Elaborazione interrotta. Puoi riprovare.",
                "Processing interrupted. You can try again.",
            )
            .into()),
        };
        let task = self.task.take().expect("task present");
        if task.source_epoch != self.source_epoch {
            return;
        }
        let current = task.revision == self.revision;
        match result {
            Ok(WorkOutput::LoadedImage(pixels, thumb)) => {
                self.content = Content::Image(Some(pixels));
                self.source_texture = Some(Self::texture(ctx, "editor_source", &thumb));
                self.dirty = true;
            }
            Ok(WorkOutput::LoadedText(text)) => {
                self.content = Content::Text(text);
                self.dirty = true;
            }
            Ok(WorkOutput::Preview(preview, thumb)) if current => {
                self.preview = Some(Arc::new(preview));
                self.preview_texture = Some(Self::texture(ctx, "editor_preview", &thumb));
                self.preview_revision = task.revision;
                self.shown_page = 0;
                self.notice = None;
            }
            Ok(WorkOutput::Page(page, thumb)) if current && page == self.page => {
                self.preview_texture = Some(Self::texture(ctx, "editor_preview_page", &thumb));
                self.shown_page = page;
            }
            Ok(WorkOutput::SaveFinished {
                result,
                cancelled,
                history_warning,
            }) => {
                let (mut message, mut error) = match result {
                    Ok(path) => (trf!("Salvato: {}", "Saved: {}", display_path(&path)), false),
                    Err(_) if cancelled => {
                        (tr("Salvataggio annullato", "Save cancelled").into(), false)
                    }
                    Err(error) => (error, true),
                };
                if let Some(warning) = history_warning {
                    message.push('\n');
                    message.push_str(&warning);
                    error = true;
                }
                self.notice = Some((message, error));
            }
            Err(error)
                if !task.cancel.load(Ordering::Relaxed)
                    && (current || task.kind == WorkKind::Load) =>
            {
                if task.kind == WorkKind::Load {
                    self.dirty = false;
                }
                self.notice = Some((error, true));
            }
            _ => {}
        }
    }
    fn start_pending(&mut self, ctx: &egui::Context) {
        if self.task.is_some() || self.closing {
            return;
        }
        if self.pending_load {
            self.pending_load = false;
            let Some(path) = self.input.clone() else {
                return;
            };
            let text = self.is_text();
            let tools = self.tools.clone();
            self.spawn(WorkKind::Load, ctx, move |cancel| {
                if text {
                    use std::io::Read;
                    let mut bytes = Vec::new();
                    std::fs::File::open(path)?
                        .take(MAX_TEXT_BYTES + 1)
                        .read_to_end(&mut bytes)?;
                    anyhow::ensure!(
                        bytes.len() as u64 <= MAX_TEXT_BYTES,
                        tr("Il file TXT supera 8 MiB", "The TXT file exceeds 8 MiB")
                    );
                    let text = String::from_utf8(bytes).map_err(|_| {
                        anyhow::anyhow!(tr(
                            "Apri un file TXT con codifica UTF-8.",
                            "Open a UTF-8 TXT file."
                        ))
                    })?;
                    anyhow::ensure!(
                        !cancel.load(Ordering::Relaxed),
                        tr("Lettura annullata", "Reading cancelled")
                    );
                    Ok(WorkOutput::LoadedText(
                        text.trim_start_matches('\u{feff}').to_owned(),
                    ))
                } else {
                    let loaded = image_edit::load_image(&path, &tools, &cancel, |_| {})?;
                    let thumb = thumbnail(&loaded.pixels);
                    Ok(WorkOutput::LoadedImage(loaded.pixels, thumb))
                }
            });
            return;
        }
        if self.dirty && self.changed_at.elapsed() >= PREVIEW_DELAY {
            let pixels = match &self.content {
                Content::Image(Some(pixels)) => Some(pixels.clone()),
                Content::Image(None) => return,
                Content::Text(_) => None,
            };
            let text = match &self.content {
                Content::Text(text) => Some(Arc::<str>::from(text.as_str())),
                _ => None,
            };
            let settings = self.settings.clone();
            self.dirty = false;
            self.spawn(WorkKind::Preview, ctx, move |cancel| {
                let (preview, thumb) = prepare_preview(pixels, text, &settings, &cancel)?;
                Ok(WorkOutput::Preview(preview, thumb))
            });
            return;
        }
        if !self.dirty
            && self.preview_revision == self.revision
            && self.page != self.shown_page
            && let Some(preview) = self.preview.clone()
        {
            let page = self.page;
            self.spawn(WorkKind::Page, ctx, move |cancel| {
                let PreviewData::Pdf(pdf, _) = preview.as_ref() else {
                    anyhow::bail!(tr(
                        "Anteprima non paginata",
                        "The preview does not contain multiple pages"
                    ));
                };
                Ok(WorkOutput::Page(
                    page,
                    pdf.preview(page, PREVIEW_SIDE, &cancel)?,
                ))
            });
        }
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context) -> Option<EditorAction> {
        self.receive(ctx);
        self.start_pending(ctx);
        theme::sync_window_theme(ctx);
        let mut action = None;
        let mut save_requested =
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S));
        let saving = self.saving();
        let colors = theme::palette(ctx);
        let compact = theme::compact_options(ctx);
        egui::TopBottomPanel::top("image_editor_navigation")
            .frame(theme::editor_header(ctx))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let title = if self.is_text() {
                        tr("Impagina testo", "Lay out text")
                    } else {
                        tr("Editor immagini", "Image editor")
                    };
                    if theme::editor_back(ui, !saving, title) {
                        action = Some(EditorAction::Back);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        save_requested |= ui
                            .add_enabled(
                                self.can_save(),
                                theme::primary_save(
                                    ctx,
                                    if saving {
                                        tr("Salvataggio…", "Saving…")
                                    } else {
                                        tr("Salva con nome…", "Save as…")
                                    },
                                ),
                            )
                            .on_hover_text(tr("Ctrl+S · Salva una copia", "Ctrl+S · Save a copy"))
                            .clicked();
                        if let Some(input) = &self.input {
                            theme::editor_filename(ui, input);
                        }
                    });
                });
            });
        egui::SidePanel::right("image_editor_options").exact_width(370.0).resizable(false)
            .frame(egui::Frame::new().fill(colors.canvas).inner_margin(egui::Margin::symmetric(16, if compact {10} else {20})))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().id_salt("image_editor_options_scroll").show(ui, |ui| {
                    ui.add_enabled_ui(!saving, |ui| {
                        ui.spacing_mut().item_spacing.y = if compact {7.} else {10.};
                        self.source_controls(ui);
                        let mut changed = self.output_controls(ui);
                        if !self.is_text() {
                            let dimensions = self.source_dimensions();
                            let edit = self.settings.image.edit.get_or_insert_with(ImageEditSettings::default);
                            changed |= edit_controls(ui,edit,dimensions,&mut self.crop_mode);
                        }
                        if self.settings.format == OutputFormat::Pdf {
                            let text = self.is_text();
                            let page = self.settings.image.page.get_or_insert_with(PageLayoutSettings::default);
                            changed |= page_controls(ui,page,text);
                        }
                        if changed { self.changed(); }
                        theme::setting_card(ui,tr("Profilo","Profile"), |ui| {
                            let name = ui.add(egui::TextEdit::singleline(&mut self.profile_name).hint_text(tr("Nome del profilo","Profile name")).char_limit(40).desired_width(f32::INFINITY));
                            ui.checkbox(&mut self.profile_menu,tr("Mostra in Converti in","Show in Convert to"));
                            let ready = !self.profile_name.trim().is_empty();
                            let save = theme::primary_save(ui.ctx(), if self.profile_id.is_some() {tr("Aggiorna profilo","Update profile")} else {tr("Salva profilo","Save profile")}).min_size(egui::vec2(ui.available_width(),32.));
                            if ui.add_enabled(ready, save).clicked() || (ready && name.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                                action = Some(EditorAction::SaveProfile{id:self.profile_id.clone(),name:self.profile_name.clone(), show_in_menu:self.profile_menu, settings:self.settings.clone()});
                            }
                            if ui.add_sized([ui.available_width(),32.],egui::Button::new(tr("Usa queste impostazioni","Use these settings")).wrap())
                                .on_hover_text(tr("Imposta queste opzioni come predefinite per le conversioni.","Set these as default conversion settings.")).clicked() {
                                action = Some(EditorAction::SetDefaults(self.settings.clone()));
                            }
                        });
                    });
                });
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::palette(ctx).canvas)
                    .inner_margin(20),
            )
            .show(ctx, |ui| {
                if let Some((message, error)) = &self.notice {
                    ui.colored_label(
                        if *error {
                            theme::palette(ctx).error
                        } else {
                            theme::palette(ctx).success
                        },
                        message,
                    );
                }
                self.preview_header(ui);
                ui.add_space(10.0);
                ui.add_enabled_ui(!saving, |ui| self.preview_canvas(ui));
            });
        // Controls later in this frame can invalidate the preview after the
        // navigation button was clicked. Only save after processing all edits.
        if save_requested
            && action.is_none()
            && !ctx.input(|input| input.viewport().close_requested())
            && self.can_save()
        {
            self.save_dialog(ctx);
        }
        if self.task.is_some() || self.dirty {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if ctx.input(|input| input.viewport().close_requested())
            && let Some(task) = &self.task
        {
            self.closing = true;
            task.cancel.store(true, Ordering::Relaxed);
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.notice = Some((
                tr(
                    "Annullamento in corso. Chiudi la finestra al termine.",
                    "Cancelling. Close the window when finished.",
                )
                .into(),
                false,
            ));
        }
        if let Some(notice) =
            crate::gui_history::guard_close(ctx, self.task.is_some(), self.closing)
        {
            self.notice = Some(notice);
        }
        action
    }

    fn output_controls(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        let text = self.is_text();
        theme::setting_card(ui, tr("Formato", "Format"), |ui| {
            if text {
                ui.label(tr("PDF · testo impaginato", "PDF · laid-out text"));
            } else {
                let old = self.settings.format;
                egui::ComboBox::from_id_salt("editor_output_format")
                    .width(ui.available_width())
                    .selected_text(self.settings.format.label())
                    .show_ui(ui, |ui| {
                        for format in &self.formats {
                            ui.selectable_value(&mut self.settings.format, *format, format.label());
                        }
                    });
                if old != self.settings.format {
                    changed = true;
                    if self.settings.format == OutputFormat::Pdf {
                        self.settings
                            .image
                            .page
                            .get_or_insert_with(PageLayoutSettings::default);
                    }
                }
            }
            if !self.formats.contains(&self.settings.format) {
                ui.colored_label(
                    theme::palette(ui.ctx()).error,
                    tr(
                        "Abilita questo formato nelle Impostazioni del programma per salvare.",
                        "Enable this format in the app Settings to save.",
                    ),
                );
            }
        });
        let mut limit = effective_byte_limit(&self.settings);
        let mut limited = limit.is_some();
        let quality = !text && self.settings.format != OutputFormat::Png;
        let title = if !quality {
            tr("Dimensione file", "File size")
        } else if limited && self.settings.format != OutputFormat::Pdf {
            tr("Qualità massima", "Maximum quality")
        } else {
            tr("Qualità", "Quality")
        };
        theme::setting_card(ui, title, |ui| {
            if quality {
                changed |= theme::editor_slider(
                    ui,
                    (ui.available_width() - 82.).max(100.),
                    true,
                    egui::Slider::new(&mut self.settings.image.quality, 1..=100).suffix("%"),
                )
                .changed();
            } else if !text {
                ui.weak(tr(
                    "PNG conserva i pixel senza perdita.",
                    "PNG preserves pixels losslessly.",
                ));
            }
            if ui
                .checkbox(&mut limited, tr("Peso massimo", "Maximum file size"))
                .changed()
            {
                limit = limited.then_some(300_000);
                set_byte_limit(&mut self.settings, limit);
                changed = true;
            }
            if let Some(bytes) = limit {
                let mut kb = bytes as f64 / 1000.;
                if ui
                    .add(
                        egui::DragValue::new(&mut kb)
                            .range(0.1..=1_000_000.)
                            .speed(1.)
                            .suffix(" kB"),
                    )
                    .changed()
                {
                    set_byte_limit(&mut self.settings, Some((kb * 1000.).round() as u64));
                    changed = true;
                }
                if self.settings.format == OutputFormat::Pdf {
                    ui.weak(if text {
                        tr(
                            "Se il PDF è troppo grande, modifica il testo o le opzioni del foglio.",
                            "If the PDF is too large, adjust the text or page settings.",
                        )
                    } else {
                        tr(
                            "Regola qualità, dimensioni o DPI per rispettare il limite.",
                            "Adjust quality, dimensions or DPI to meet the limit.",
                        )
                    });
                } else {
                    if let Some(edit) = &mut self.settings.image.edit {
                        changed |= ui
                            .checkbox(
                                &mut edit.allow_downsize,
                                tr(
                                    "Riduci anche le dimensioni se necessario",
                                    "Also reduce dimensions if necessary",
                                ),
                            )
                            .changed();
                    }
                    if quality {
                        ui.weak(tr(
                            "La qualità si adatta al limite di peso.",
                            "Quality is adjusted to meet the size limit.",
                        ));
                    }
                }
            }
        });
        changed
    }

    fn source_controls(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(theme::heading(tr("Opzioni","Options"),theme::SUBTITLE));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(egui::Button::new(theme::button_text(FluentIcon::Folder,
                    if self.is_text() { tr("Apri TXT…", "Open TXT…") } else { tr("Apri immagine…", "Open image…") },
                    theme::palette(ui.ctx()).text)))
                .on_hover_text(if self.is_text() {
                    tr("I file TXT devono essere UTF-8.", "TXT files must use UTF-8.")
                } else {
                    tr("Per immagini animate o multipagina viene usata solo la prima immagine o il primo fotogramma.", "For animated or multipage images, only the first image or frame is used.")
                })
                .clicked()
            {
                let dialog = rfd::FileDialog::new();
                let dialog = if self.is_text() {
                    dialog.add_filter(tr("Testo UTF-8", "UTF-8 text"), &["txt"])
                } else {
                    dialog.add_filter(
                        tr("Immagini", "Images"),
                        &[
                            "png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff", "heic",
                            "heif", "avif", "ico", "qoi", "tga", "ff", "hdr", "exr", "pnm", "pam",
                            "pbm", "pgm", "ppm", "svg",
                        ],
                    )
                };
                if let Some(path) = dialog.pick_file() {
                    self.set_input(path);
                }
            }
            });
        });
        if !self.is_text() {
            return;
        }
        theme::setting_card(ui, tr("Testo", "Text"), |ui| {
            let loading = self.pending_load
                || self
                    .task
                    .as_ref()
                    .is_some_and(|task| task.kind == WorkKind::Load);
            if let Content::Text(text) = &mut self.content {
                let edited = egui::ScrollArea::vertical()
                    .id_salt("editor_source_text_scroll")
                    .max_height(220.0)
                    .show(ui, |ui| {
                        ui.add_enabled(
                            !loading,
                            egui::TextEdit::multiline(text)
                                .desired_rows(if theme::compact_options(ui.ctx()) {
                                    5
                                } else {
                                    8
                                })
                                .desired_width(f32::INFINITY)
                                .char_limit(2_000_000)
                                .hint_text(tr(
                                    "Scrivi o incolla il testo da impaginare…",
                                    "Type or paste the text to lay out…",
                                )),
                        )
                        .changed()
                    })
                    .inner;
                if edited {
                    self.changed();
                }
            }
        });
    }
    fn preview_header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.label(theme::heading(
                if self.crop_mode && !self.is_text() {
                    tr("Ritaglio sull’originale", "Crop the original")
                } else {
                    tr("Anteprima", "Preview")
                },
                theme::SUBTITLE,
            ));
            if let Some((width, height)) = self.source_dimensions() {
                ui.weak(trf!(
                    "Originale · {width} × {height} px",
                    "Original · {width} × {height} px"
                ));
            }
            if self.task.is_some() || self.dirty {
                ui.spinner();
                ui.label(tr("Aggiornamento…", "Updating…"));
            }
        });
        if let Some(preview) = &self.preview {
            let fresh = self.preview_revision == self.revision && !self.dirty;
            let bytes = preview.bytes().len();
            ui.horizontal_wrapped(|ui| {
                let color = if fresh && preview.target_met() {
                    theme::palette(ui.ctx()).success
                } else {
                    theme::palette(ui.ctx()).secondary
                };
                ui.colored_label(
                    color,
                    trf!(
                        "{:.1} kB · {bytes} byte{}",
                        "{:.1} kB · {bytes} bytes{}",
                        bytes as f64 / 1000.0,
                        if fresh {
                            ""
                        } else {
                            tr(" · anteprima precedente", " · previous preview")
                        }
                    ),
                );
                match preview.as_ref() {
                    PreviewData::Image(encoded) => {
                        ui.label(format!("{} × {} px", encoded.width, encoded.height));
                        if let Some(quality) = encoded.effective_quality {
                            ui.label(trf!(
                                "Qualità effettiva {quality}%",
                                "Effective quality {quality}%"
                            ));
                        }
                    }
                    PreviewData::Pdf(pdf, _) => {
                        ui.label(trf!("{} pagine", "{} pages", pdf.page_count()));
                    }
                }
            });
            if !preview.target_met() && fresh {
                let message = if self.is_text() {
                    tr(
                        "Il PDF supera il limite. Riduci il contenuto o modifica le opzioni pagina; Salva resta disattivato.",
                        "The PDF exceeds the limit. Reduce the content or adjust page settings; Save remains disabled.",
                    )
                } else if self.settings.format == OutputFormat::Pdf {
                    tr(
                        "Il PDF supera il limite. Regola qualità, dimensioni o DPI; Salva resta disattivato.",
                        "The PDF exceeds the limit. Adjust quality, dimensions or DPI; Save remains disabled.",
                    )
                } else {
                    tr(
                        "Il risultato supera il limite. Riduci dimensioni o abilita la riduzione automatica; Salva resta disattivato.",
                        "The result exceeds the limit. Reduce dimensions or allow automatic downsizing; Save remains disabled.",
                    )
                };
                ui.colored_label(theme::palette(ui.ctx()).error, message);
            }
            if preview.pages() > 1 {
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(self.page > 0, egui::Button::new("←"))
                        .clicked()
                    {
                        self.page -= 1;
                    }
                    ui.label(trf!(
                        "Pagina {} di {}",
                        "Page {} of {}",
                        self.page + 1,
                        preview.pages()
                    ));
                    if ui
                        .add_enabled(self.page + 1 < preview.pages(), egui::Button::new("→"))
                        .clicked()
                    {
                        self.page += 1;
                    }
                });
            }
        }
        let can_detail = self.crop_mode && matches!(self.content, Content::Image(Some(_)))
            || self
                .preview
                .as_ref()
                .is_some_and(|preview| matches!(preview.as_ref(), PreviewData::Image(_)));
        if !can_detail {
            self.detail = false;
            self.detail_cache = None;
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.;
            if ui
                .selectable_label(!self.detail && self.zoom == 1., tr("Adatta", "Fit"))
                .clicked()
            {
                self.detail = false;
                self.detail_cache = None;
                self.zoom = 1.;
            }
            if can_detail
                && ui
                    .add(egui::Button::selectable(self.detail, "1:1"))
                    .on_hover_text(tr(
                        "Un pixel dell’immagine per ogni pixel dello schermo.",
                        "One image pixel per screen pixel.",
                    ))
                    .clicked()
            {
                self.detail = true;
            }
            ui.separator();
            if self.detail {
                ui.weak(tr(
                    "Usa le barre per scorrere.",
                    "Use the scroll bars to pan.",
                ));
            } else {
                ui.label("Zoom");
                theme::editor_slider(
                    ui,
                    (ui.available_width() - 65.).clamp(75., 150.),
                    true,
                    egui::Slider::new(&mut self.zoom, 0.25..=3.).show_value(false),
                );
                if ui
                    .button(format!("{:.0}%", self.zoom * 100.))
                    .on_hover_text(tr("Reimposta lo zoom", "Reset zoom"))
                    .clicked()
                {
                    self.zoom = 1.;
                }
            }
        });
    }
    fn preview_canvas(&mut self, ui: &mut egui::Ui) {
        let crop = self.crop_mode && !self.is_text();
        let texture = if crop {
            self.source_texture.clone()
        } else {
            self.preview_texture.clone()
        };
        let Some(texture) = texture else {
            ui.vertical_centered(|ui| {
                ui.add_space(65.0);
                ui.label(if self.task.is_some() {
                    tr("Preparazione dell’anteprima…", "Preparing the preview…")
                } else if self.is_text() {
                    tr(
                        "Scrivi del testo per creare il foglio.",
                        "Type some text to create the page.",
                    )
                } else {
                    tr(
                        "Apri un’immagine per vedere l’anteprima.",
                        "Open an image to see the preview.",
                    )
                });
            });
            return;
        };
        if crop {
            ui.weak(tr(
                "Trascina per selezionare l’area. Disattiva il ritaglio per vedere il risultato.",
                "Drag to select an area. Exit crop mode to see the result.",
            ));
        }
        // Keep the existing source/encoded snapshot alive without cloning its raster.
        let source = match &self.content {
            Content::Image(Some(source)) => Some(source.clone()),
            _ => None,
        };
        let preview = self.preview.clone();
        let detail_pixels = if crop {
            source.as_deref()
        } else {
            preview.as_deref().and_then(|preview| match preview {
                PreviewData::Image(image) => Some(&image.decoded_preview),
                PreviewData::Pdf(_, _) => None,
            })
        };
        let detail = self.detail && detail_pixels.is_some();
        let available = ui.available_size().max(egui::vec2(120.0, 120.0));
        let palette = theme::palette(ui.ctx());
        ui.painter().rect(
            ui.available_rect_before_wrap(),
            theme::CARD_RADIUS,
            palette.card,
            egui::Stroke::new(1.0_f32, palette.stroke),
            egui::StrokeKind::Inside,
        );
        egui::ScrollArea::both()
            .id_salt(("editor_preview_pan", detail, crop))
            .auto_shrink([false, false])
            .show_viewport(ui, |ui, _viewport| {
                let native = detail_pixels.filter(|_| detail).map_or_else(
                    || texture.size_vec2(),
                    |pixels| egui::vec2(pixels.width() as f32, pixels.height() as f32),
                );
                let fit = ((available.x - 24.0) / native.x)
                    .min((available.y - 32.0) / native.y)
                    .clamp(0.05, 1.0);
                let size = if detail {
                    native / ui.ctx().pixels_per_point()
                } else {
                    native * fit * self.zoom
                };
                let inset = ((available.x - size.x) * 0.5).max(0.0);
                ui.add_space(((available.y - size.y) * 0.5).max(0.));
                ui.horizontal_top(|ui| {
                    ui.add_space(inset);
                    let (id, allocated) = ui.allocate_space(size);
                    let ppp = ui.ctx().pixels_per_point();
                    let origin = egui::pos2(
                        (allocated.min.x * ppp).round() / ppp,
                        (allocated.min.y * ppp).round() / ppp,
                    );
                    let rect = egui::Rect::from_min_size(origin, size);
                    let response = ui.interact(
                        rect,
                        id,
                        if crop {
                            egui::Sense::click_and_drag()
                        } else {
                            egui::Sense::hover()
                        },
                    );
                    if detail {
                        self.paint_detail(ui, detail_pixels.expect("detail source"), rect, crop);
                    } else {
                        ui.painter().image(
                            texture.id(),
                            rect,
                            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                            egui::Color32::WHITE,
                        );
                    }
                    if crop {
                        let normalize = |point: egui::Pos2| {
                            egui::pos2(
                                ((point.x - response.rect.left()) / response.rect.width())
                                    .clamp(0.0, 1.0),
                                ((point.y - response.rect.top()) / response.rect.height())
                                    .clamp(0.0, 1.0),
                            )
                        };
                        let origin = ui.input(|input| input.pointer.press_origin());
                        let coalesced_press = ui.is_enabled()
                            && ui.input(|input| input.pointer.primary_pressed())
                            && origin.is_some_and(|point| {
                                response.rect.contains(point)
                                    && ui.clip_rect().contains(point)
                                    && ui.ctx().layer_id_at(point) == Some(ui.layer_id())
                            });
                        if (response.drag_started() || coalesced_press)
                            && let Some(point) = origin.or_else(|| response.interact_pointer_pos())
                        {
                            self.crop_start = Some(normalize(point));
                        }
                        if (response.dragged() || ui.input(|input| input.pointer.primary_down()))
                            && let (Some(start), Some(point)) = (
                                self.crop_start,
                                ui.input(|input| input.pointer.latest_pos()),
                            )
                        {
                            let end = normalize(point);
                            self.crop_drag = Some(NormalizedCrop {
                                left: f64::from(start.x.min(end.x)),
                                top: f64::from(start.y.min(end.y)),
                                right: f64::from(start.x.max(end.x)),
                                bottom: f64::from(start.y.max(end.y)),
                            });
                        }
                        if response.drag_stopped()
                            || self.crop_start.is_some()
                                && ui.input(|input| input.pointer.primary_released())
                        {
                            if let (Some(start), Some(point)) = (
                                self.crop_start,
                                ui.input(|input| input.pointer.latest_pos()),
                            ) {
                                let end = normalize(point);
                                self.crop_drag = Some(NormalizedCrop {
                                    left: f64::from(start.x.min(end.x)),
                                    top: f64::from(start.y.min(end.y)),
                                    right: f64::from(start.x.max(end.x)),
                                    bottom: f64::from(start.y.max(end.y)),
                                });
                            }
                            if let Some(selection) = self.crop_drag.take()
                                && let Some((width, height)) = self.source_dimensions()
                                && (selection.right * f64::from(width)).round()
                                    > (selection.left * f64::from(width)).round()
                                && (selection.bottom * f64::from(height)).round()
                                    > (selection.top * f64::from(height)).round()
                            {
                                self.settings.image.edit.as_mut().expect("image edit").crop =
                                    Some(selection);
                                self.changed();
                            }
                            self.crop_start = None;
                        }
                        if let Some(selection) = self.crop_drag.or_else(|| {
                            self.settings.image.edit.as_ref().and_then(|edit| edit.crop)
                        }) {
                            let rectangle = egui::Rect::from_min_max(
                                response.rect.min
                                    + egui::vec2(
                                        selection.left as f32 * size.x,
                                        selection.top as f32 * size.y,
                                    ),
                                response.rect.min
                                    + egui::vec2(
                                        selection.right as f32 * size.x,
                                        selection.bottom as f32 * size.y,
                                    ),
                            );
                            for (min, max) in [
                                (rect.min, egui::pos2(rect.right(), rectangle.top())),
                                (egui::pos2(rect.left(), rectangle.bottom()), rect.max),
                                (
                                    egui::pos2(rect.left(), rectangle.top()),
                                    rectangle.left_bottom(),
                                ),
                                (
                                    rectangle.right_top(),
                                    egui::pos2(rect.right(), rectangle.bottom()),
                                ),
                            ] {
                                ui.painter().rect_filled(
                                    egui::Rect::from_min_max(min, max),
                                    0.,
                                    egui::Color32::from_black_alpha(105),
                                );
                            }
                            ui.painter().rect_stroke(
                                rectangle,
                                0.0,
                                egui::Stroke::new(2.0_f32, theme::palette(ui.ctx()).accent),
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                });
            });
    }

    fn paint_detail(
        &mut self,
        ui: &egui::Ui,
        pixels: &RgbaImage,
        full_rect: egui::Rect,
        crop: bool,
    ) {
        let visible = full_rect.intersect(ui.clip_rect());
        if !visible.is_positive() {
            return;
        }
        let ppp = ui.ctx().pixels_per_point();
        let side = (ui.ctx().input(|input| input.max_texture_side) as u32).clamp(1, 1024);
        let left =
            (((visible.left() - full_rect.left()) * ppp).floor().max(0.0) as u32 / side) * side;
        let top = (((visible.top() - full_rect.top()) * ppp).floor().max(0.0) as u32 / side) * side;
        let right = ((((visible.right() - full_rect.left()) * ppp).ceil().max(0.0) as u32)
            .div_ceil(side)
            * side)
            .min(pixels.width());
        let bottom = ((((visible.bottom() - full_rect.top()) * ppp).ceil().max(0.0) as u32)
            .div_ceil(side)
            * side)
            .min(pixels.height());
        let key = DetailKey {
            source_epoch: self.source_epoch,
            revision: if crop { 0 } else { self.preview_revision },
            crop,
            bounds: [left, top, right, bottom],
            tile_side: side,
        };
        if self
            .detail_cache
            .as_ref()
            .is_none_or(|cache| cache.key != key)
        {
            let mut previous = self
                .detail_cache
                .take()
                .filter(|cache| {
                    cache.key.source_epoch == key.source_epoch
                        && cache.key.revision == key.revision
                        && cache.key.crop == key.crop
                        && cache.key.tile_side == side
                })
                .map(|cache| cache.tiles)
                .unwrap_or_default();
            let mut tiles = Vec::new();
            for y in (top..bottom).step_by(side as usize) {
                for x in (left..right).step_by(side as usize) {
                    let rect = [
                        x,
                        y,
                        side.min(pixels.width() - x),
                        side.min(pixels.height() - y),
                    ];
                    if let Some(index) = previous.iter().position(|tile| tile.rect == rect) {
                        tiles.push(previous.swap_remove(index));
                    } else {
                        let tile =
                            image::imageops::crop_imm(pixels, x, y, rect[2], rect[3]).to_image();
                        let texture = ui.ctx().load_texture(
                            "editor_detail_tile",
                            egui::ColorImage::from_rgba_unmultiplied(
                                [rect[2] as usize, rect[3] as usize],
                                tile.as_raw(),
                            ),
                            egui::TextureOptions::NEAREST,
                        );
                        tiles.push(DetailTile { rect, texture });
                    }
                }
            }
            self.detail_cache = Some(DetailCache { key, tiles });
        }
        if let Some(cache) = &self.detail_cache {
            for tile in &cache.tiles {
                let [x, y, width, height] = tile.rect;
                let rect = egui::Rect::from_min_size(
                    full_rect.min + egui::vec2(x as f32 / ppp, y as f32 / ppp),
                    egui::vec2(width as f32 / ppp, height as f32 / ppp),
                );
                ui.painter().image(
                    tile.texture.id(),
                    rect,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
        }
    }
    fn save_dialog(&mut self, ctx: &egui::Context) {
        let Some(preview) = self.preview.clone() else {
            return;
        };
        if !preview.target_met() {
            return;
        }
        if let Err(error) = self
            .settings
            .limits
            .check_bytes(preview.bytes().len() as u64)
        {
            self.notice = Some((error.to_string(), true));
            return;
        }
        let extension = self.settings.format.extension();
        let stem = self
            .input
            .as_ref()
            .and_then(|path| path.file_stem())
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| tr("Foglio", "Page").into());
        let mut dialog = rfd::FileDialog::new()
            .set_title(tr(
                "Salva il risultato senza modificare l’originale",
                "Save the result without changing the original",
            ))
            .set_file_name(trf!(
                "{stem}-modificato.{extension}",
                "{stem}-edited.{extension}"
            ))
            .add_filter(self.settings.format.label(), &[extension]);
        if let Some(directory) = self.settings.output_dir.clone().or_else(|| {
            self.input
                .as_ref()
                .and_then(|input| input.parent().map(Path::to_owned))
        }) {
            dialog = dialog.set_directory(directory);
        }
        if let Some(mut output) = dialog.save_file() {
            if output.extension().is_none() {
                output.set_extension(extension);
            }
            let valid_extension = output
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|value| {
                    value.eq_ignore_ascii_case(extension)
                        || (self.settings.format == OutputFormat::Jpg
                            && value.eq_ignore_ascii_case("jpeg"))
                });
            if !valid_extension {
                self.notice = Some((
                    trf!(
                        "Per questo risultato scegli un nome con estensione .{extension}.",
                        "Choose a filename ending in .{extension} for this result."
                    ),
                    true,
                ));
                return;
            }
            let input = self.input.clone();
            let limits = self.settings.limits;
            let format = self.settings.format;
            let history = crate::gui_history::path();
            self.spawn(WorkKind::Save, ctx, move |cancel| {
                let result = save_preview(input.as_deref(), &output, &preview, limits, &cancel)
                    .map_err(|error| format!("{error:#}"));
                let cancelled = cancel.load(Ordering::Relaxed);
                let history_warning = record_editor_history(
                    history,
                    input.unwrap_or(output),
                    format,
                    &result,
                    cancelled,
                )
                .err()
                .map(|error| format!("{error:#}"));
                Ok(WorkOutput::SaveFinished {
                    result,
                    cancelled,
                    history_warning,
                })
            });
        }
    }
}
impl Drop for ImageEditor {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }
}

use anyhow::Context as _;

fn effective_byte_limit(settings: &ConversionSettings) -> Option<u64> {
    match (
        settings.limits.max_bytes,
        settings.image.edit.as_ref().and_then(|edit| edit.max_bytes),
    ) {
        (Some(common), Some(legacy)) => Some(common.min(legacy)),
        (common, legacy) => common.or(legacy),
    }
}

fn set_byte_limit(settings: &mut ConversionSettings, limit: Option<u64>) {
    settings.limits.max_bytes = limit;
    if let Some(edit) = &mut settings.image.edit {
        edit.max_bytes = None;
    }
}

fn prepare_preview(
    pixels: Option<Arc<RgbaImage>>,
    text: Option<Arc<str>>,
    settings: &ConversionSettings,
    cancel: &AtomicBool,
) -> anyhow::Result<(PreviewData, RgbaImage)> {
    if let Some(text) = text {
        let page = settings
            .image
            .page
            .as_ref()
            .context(tr("Scegli un formato pagina", "Choose a page format"))?;
        let pdf = page_layout::prepare(
            &[PageInput::Text(text)],
            page,
            settings.image.quality,
            cancel,
            |_| {},
        )?;
        let thumb = pdf.preview(0, PREVIEW_SIDE, cancel)?;
        return Ok((PreviewData::Pdf(pdf, settings.limits.max_bytes), thumb));
    }
    let mut recipe = settings.image.edit.clone().context(tr(
        "Impostazioni immagine mancanti",
        "Missing image settings",
    ))?;
    recipe.max_bytes = effective_byte_limit(settings);
    let source = pixels.context(tr("Apri un’immagine", "Open an image"))?;
    let pixels = image_edit::render(&source, &recipe, cancel)?;
    if settings.format == OutputFormat::Pdf {
        let page = settings.image.page.as_ref().context(tr(
            "Scegli A4 o A5 per il PDF",
            "Choose A4 or A5 for the PDF",
        ))?;
        let pdf = page_layout::prepare(
            &[PageInput::Image(Arc::new(pixels))],
            page,
            settings.image.quality,
            cancel,
            |_| {},
        )?;
        let thumb = pdf.preview(0, PREVIEW_SIDE, cancel)?;
        Ok((PreviewData::Pdf(pdf, recipe.max_bytes), thumb))
    } else {
        let encoded = image_edit::encode(
            &pixels,
            settings.format,
            settings.image.quality,
            &recipe,
            cancel,
            |_| {},
        )?;
        let thumb = thumbnail(&encoded.decoded_preview);
        Ok((PreviewData::Image(encoded), thumb))
    }
}

fn save_preview(
    input: Option<&Path>,
    output: &Path,
    preview: &PreviewData,
    limits: ConversionLimits,
    cancel: &AtomicBool,
) -> anyhow::Result<PathBuf> {
    limits.check_bytes(preview.bytes().len() as u64)?;
    anyhow::ensure!(
        preview.target_met(),
        tr(
            "Il risultato supera il peso massimo",
            "The output exceeds the size limit"
        )
    );
    image_edit::save_bytes(input, output, preview.bytes(), cancel)
}

pub(crate) fn record_editor_history(
    history: Option<PathBuf>,
    input: PathBuf,
    format: OutputFormat,
    result: &Result<PathBuf, String>,
    cancelled: bool,
) -> anyhow::Result<()> {
    use the_converter::queue::{JobState, QueueJob};
    let path = history.context(tr(
        "Cartella della cronologia non disponibile",
        "History folder unavailable",
    ))?;
    let (state, outputs, error) = match result {
        Ok(path) => (JobState::Completed, vec![path.clone()], None),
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
            id: format!("editor-{}-{stamp}", std::process::id()),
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

fn thumbnail(image: &RgbaImage) -> RgbaImage {
    if image.width().max(image.height()) <= PREVIEW_SIDE {
        return image.clone();
    }
    image::DynamicImage::ImageRgba8(image.clone())
        .thumbnail(PREVIEW_SIDE, PREVIEW_SIDE)
        .into_rgba8()
}
fn edit_controls(
    ui: &mut egui::Ui,
    edit: &mut ImageEditSettings,
    dimensions: Option<(u32, u32)>,
    crop_mode: &mut bool,
) -> bool {
    let mut changed = false;
    theme::setting_card(ui, tr("Ritaglio", "Crop"), |ui| {
        ui.horizontal(|ui| {
            let label = if *crop_mode {
                tr("Mostra risultato", "Show result")
            } else {
                tr("Seleziona area", "Select area")
            };
            if ui
                .add_enabled(
                    dimensions.is_some(),
                    egui::Button::new(label).selected(*crop_mode),
                )
                .on_hover_text(tr(
                    "Trascina sull’originale per scegliere l’area da mantenere.",
                    "Drag on the original to choose the area to keep.",
                ))
                .clicked()
            {
                *crop_mode = !*crop_mode;
            }
            if ui
                .add_enabled(
                    edit.crop.is_some(),
                    egui::Button::new(tr("Ripristina", "Reset")),
                )
                .clicked()
            {
                edit.crop = None;
                *crop_mode = false;
                changed = true;
            }
        });
        if let Some(crop) = &mut edit.crop {
            for pair in [
                [
                    (tr("Sinistra", "Left"), &mut crop.left),
                    (tr("Destra", "Right"), &mut crop.right),
                ],
                [
                    (tr("Alto", "Top"), &mut crop.top),
                    (tr("Basso", "Bottom"), &mut crop.bottom),
                ],
            ] {
                ui.columns(2, |cols| {
                    for (ui, (label, edge)) in cols.iter_mut().zip(pair) {
                        let mut percent = *edge * 100.;
                        ui.label(label);
                        if ui
                            .add_sized(
                                [ui.available_width(), 30.],
                                egui::DragValue::new(&mut percent)
                                    .range(0.0..=100.0)
                                    .speed(0.2)
                                    .suffix(" %"),
                            )
                            .changed()
                        {
                            *edge = percent / 100.;
                            changed = true;
                        }
                    }
                });
            }
            if let Some((width, height)) = dimensions {
                ui.label(trf!(
                    "Circa {} × {} px",
                    "About {} × {} px",
                    ((crop.right - crop.left) * f64::from(width))
                        .max(0.0)
                        .round(),
                    ((crop.bottom - crop.top) * f64::from(height))
                        .max(0.0)
                        .round()
                ));
            }
            ui.weak(tr(
                "Il profilo applica il ritaglio in percentuale a ogni immagine.",
                "Profiles apply the same relative crop to each image.",
            ));
        }
    });
    theme::setting_card(ui, tr("Dimensioni", "Dimensions"), |ui| {
        let mut enabled = edit.resize.is_some();
        if ui
            .checkbox(&mut enabled, tr("Ridimensiona", "Resize"))
            .changed()
        {
            edit.resize = enabled.then(|| ResizeSettings {
                width: Some(dimensions.map_or(1920, |d| d.0.min(1920))),
                ..Default::default()
            });
            changed = true;
        }
        if let Some(resize) = &mut edit.resize {
            ui.columns(2, |cols| {
                let allow_w = resize.height.is_some();
                let allow_h = resize.width.is_some();
                for (ui, (label, value, initial, allow)) in cols.iter_mut().zip([
                    (
                        tr("Larghezza", "Width"),
                        &mut resize.width,
                        dimensions.map_or(1080, |d| d.0),
                        allow_w,
                    ),
                    (
                        tr("Altezza", "Height"),
                        &mut resize.height,
                        dimensions.map_or(1080, |d| d.1),
                        allow_h,
                    ),
                ]) {
                    let mut active = value.is_some();
                    if ui
                        .add_enabled(allow, egui::Checkbox::new(&mut active, label))
                        .changed()
                    {
                        *value = active.then_some(initial);
                        changed = true;
                    }
                    if let Some(value) = value {
                        changed |= ui
                            .add_sized(
                                [ui.available_width(), 32.],
                                egui::DragValue::new(value)
                                    .range(1..=image_edit::MAX_SIDE)
                                    .speed(1)
                                    .suffix(" px"),
                            )
                            .changed();
                    } else {
                        ui.weak(tr("Automatica", "Automatic"));
                    }
                }
            });
            if resize.width.is_some() && resize.height.is_some() {
                changed |= ui
                    .checkbox(
                        &mut resize.keep_aspect,
                        tr("Mantieni proporzioni", "Keep aspect ratio"),
                    )
                    .changed();
                if resize.keep_aspect {
                    ui.weak(tr(
                        "L’immagine rientra nei limiti indicati.",
                        "The image fits within these dimensions.",
                    ));
                }
            }
        }
    });
    theme::setting_card(ui, tr("Tela e sfondo", "Canvas and background"), |ui| {
        let mut enabled = edit.canvas.is_some();
        if ui
            .checkbox(&mut enabled, tr("Personalizza la tela", "Customize canvas"))
            .changed()
        {
            edit.canvas = enabled.then(CanvasSettings::default);
            changed = true;
        }
        if let Some(canvas) = &mut edit.canvas {
            ui.columns(2, |cols| {
                for (ui, (label, value)) in cols.iter_mut().zip([
                    (tr("Larghezza", "Width"), &mut canvas.width),
                    (tr("Altezza", "Height"), &mut canvas.height),
                ]) {
                    ui.label(label);
                    changed |= ui
                        .add_sized(
                            [ui.available_width(), 32.],
                            egui::DragValue::new(value)
                                .range(1..=image_edit::MAX_SIDE)
                                .suffix(" px"),
                        )
                        .changed();
                }
            });
            ui.label(tr("Adattamento", "Fit"));
            egui::ComboBox::from_id_salt("canvas_fit")
                .width(ui.available_width())
                .truncate()
                .selected_text(match canvas.fit {
                    CanvasFit::None => tr("Dimensioni già impostate", "Keep current image size"),
                    CanvasFit::Contain => tr("Adatta dentro la tela", "Fit inside the canvas"),
                    CanvasFit::Cover => tr("Riempi e ritaglia", "Fill and crop"),
                })
                .show_ui(ui, |ui| {
                    changed |= ui
                        .selectable_value(
                            &mut canvas.fit,
                            CanvasFit::None,
                            tr("Dimensioni già impostate", "Keep current image size"),
                        )
                        .changed();
                    changed |= ui
                        .selectable_value(
                            &mut canvas.fit,
                            CanvasFit::Contain,
                            tr("Adatta dentro la tela", "Fit inside the canvas"),
                        )
                        .changed();
                    changed |= ui
                        .selectable_value(
                            &mut canvas.fit,
                            CanvasFit::Cover,
                            tr("Riempi e ritaglia", "Fill and crop"),
                        )
                        .changed();
                });
            ui.label(tr("Posizione", "Position"));
            egui::ComboBox::from_id_salt("canvas_anchor")
                .width(ui.available_width())
                .truncate()
                .selected_text(anchor_name(canvas.anchor))
                .show_ui(ui, |ui| {
                    for anchor in [
                        CanvasAnchor::TopLeft,
                        CanvasAnchor::Top,
                        CanvasAnchor::TopRight,
                        CanvasAnchor::Left,
                        CanvasAnchor::Center,
                        CanvasAnchor::Right,
                        CanvasAnchor::BottomLeft,
                        CanvasAnchor::Bottom,
                        CanvasAnchor::BottomRight,
                    ] {
                        changed |= ui
                            .selectable_value(&mut canvas.anchor, anchor, anchor_name(anchor))
                            .changed();
                    }
                });
            ui.horizontal(|ui| {
                changed |= ui
                    .add(
                        egui::DragValue::new(&mut canvas.offset_x)
                            .range(-32768..=32768)
                            .prefix("X ")
                            .suffix(" px"),
                    )
                    .changed();
                changed |= ui
                    .add(
                        egui::DragValue::new(&mut canvas.offset_y)
                            .range(-32768..=32768)
                            .prefix("Y ")
                            .suffix(" px"),
                    )
                    .changed();
            });
            ui.label(tr("Colore sfondo", "Background color"));
            ui.horizontal_wrapped(|ui| {
                changed |= ui
                    .color_edit_button_srgba_unmultiplied(&mut canvas.background)
                    .changed();
                if ui.button(tr("Bianco", "White")).clicked() {
                    canvas.background = [255, 255, 255, 255];
                    changed = true;
                }
                if ui.button(tr("Trasparente", "Transparent")).clicked() {
                    canvas.background = [0, 0, 0, 0];
                    changed = true;
                }
            });
        }
    });
    changed
}
fn anchor_name(anchor: CanvasAnchor) -> &'static str {
    match anchor {
        CanvasAnchor::TopLeft => tr("Alto a sinistra", "Top left"),
        CanvasAnchor::Top => tr("Alto", "Top"),
        CanvasAnchor::TopRight => tr("Alto a destra", "Top right"),
        CanvasAnchor::Left => tr("Sinistra", "Left"),
        CanvasAnchor::Center => tr("Centro", "Center"),
        CanvasAnchor::Right => tr("Destra", "Right"),
        CanvasAnchor::BottomLeft => tr("Basso a sinistra", "Bottom left"),
        CanvasAnchor::Bottom => tr("Basso", "Bottom"),
        CanvasAnchor::BottomRight => tr("Basso a destra", "Bottom right"),
    }
}
fn page_controls(ui: &mut egui::Ui, page: &mut PageLayoutSettings, text: bool) -> bool {
    let mut changed = false;
    theme::setting_card(ui, tr("Foglio", "Page"), |ui| {
        ui.horizontal(|ui| {
            changed |= ui
                .selectable_value(&mut page.paper, PaperSize::A4, "A4")
                .changed();
            changed |= ui
                .selectable_value(&mut page.paper, PaperSize::A5, "A5")
                .changed();
        });
        ui.horizontal(|ui| {
            changed |= ui
                .radio_value(
                    &mut page.orientation,
                    PageOrientation::Portrait,
                    tr("Verticale", "Portrait"),
                )
                .changed();
            changed |= ui
                .radio_value(
                    &mut page.orientation,
                    PageOrientation::Landscape,
                    tr("Orizzontale", "Landscape"),
                )
                .changed();
        });
        changed |= ui
            .add(
                egui::DragValue::new(&mut page.margin_mm)
                    .range(0.0..=70.0)
                    .prefix(tr("Margini ", "Margins "))
                    .suffix(" mm")
                    .speed(0.5),
            )
            .changed();
        if text {
            changed |= ui
                .add(
                    egui::DragValue::new(&mut page.font_size_pt)
                        .range(6.0..=72.0)
                        .prefix(tr("Testo ", "Text "))
                        .suffix(" pt")
                        .speed(0.5),
                )
                .changed();
            changed |= ui
                .add(
                    egui::DragValue::new(&mut page.line_height)
                        .range(1.0..=3.0)
                        .prefix(tr("Interlinea ", "Line spacing "))
                        .speed(0.05),
                )
                .changed();
            ui.label(tr("Allineamento", "Alignment"));
            egui::ComboBox::from_id_salt("page_align")
                .width(ui.available_width())
                .truncate()
                .selected_text(match page.align {
                    TextAlign::Left => tr("Allinea a sinistra", "Align left"),
                    TextAlign::Center => tr("Centra testo", "Center text"),
                    TextAlign::Right => tr("Allinea a destra", "Align right"),
                })
                .show_ui(ui, |ui| {
                    changed |= ui
                        .selectable_value(
                            &mut page.align,
                            TextAlign::Left,
                            tr("Allinea a sinistra", "Align left"),
                        )
                        .changed();
                    changed |= ui
                        .selectable_value(
                            &mut page.align,
                            TextAlign::Center,
                            tr("Centra testo", "Center text"),
                        )
                        .changed();
                    changed |= ui
                        .selectable_value(
                            &mut page.align,
                            TextAlign::Right,
                            tr("Allinea a destra", "Align right"),
                        )
                        .changed();
                });
        } else {
            ui.horizontal(|ui| {
                changed |= ui
                    .radio_value(
                        &mut page.fit,
                        ImageFit::Contain,
                        tr("Immagine intera", "Entire image"),
                    )
                    .changed();
                changed |= ui
                    .radio_value(
                        &mut page.fit,
                        ImageFit::Cover,
                        tr("Riempi foglio", "Fill the page"),
                    )
                    .changed();
            });
            changed |= ui
                .add(
                    egui::DragValue::new(&mut page.dpi)
                        .range(72..=600)
                        .prefix(tr("Risoluzione ", "Resolution "))
                        .suffix(" DPI")
                        .speed(1),
                )
                .changed();
        }
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixels() -> Arc<RgbaImage> {
        Arc::new(RgbaImage::from_pixel(2, 2, image::Rgba([20, 60, 180, 255])))
    }

    #[test]
    fn common_and_legacy_limits_use_the_minimum_until_the_size_control_is_edited() {
        let mut settings = ConversionSettings::default();
        settings.image.edit = Some(ImageEditSettings {
            max_bytes: Some(200_000),
            ..Default::default()
        });
        assert_eq!(effective_byte_limit(&settings), Some(200_000));
        settings.limits.max_bytes = Some(300_000);
        assert_eq!(effective_byte_limit(&settings), Some(200_000));
        settings.limits.max_bytes = Some(100_000);
        assert_eq!(effective_byte_limit(&settings), Some(100_000));
        set_byte_limit(&mut settings, Some(400_000));
        assert_eq!(settings.limits.max_bytes, Some(400_000));
        assert_eq!(settings.image.edit.as_ref().unwrap().max_bytes, None);
        set_byte_limit(&mut settings, None);
        assert_eq!(effective_byte_limit(&settings), None);
    }

    #[test]
    fn image_previews_send_the_common_limit_to_the_encoder_and_keep_legacy_stricter() {
        let mut settings = ConversionSettings {
            format: OutputFormat::Png,
            ..Default::default()
        };
        settings.image.edit = Some(ImageEditSettings::default());
        let cancel = AtomicBool::new(false);
        for (common, legacy) in [
            (Some(1), None),
            (Some(100_000), Some(1)),
            (Some(1), Some(100_000)),
        ] {
            settings.limits.max_bytes = common;
            settings.image.edit.as_mut().unwrap().max_bytes = legacy;
            let (preview, _) = prepare_preview(Some(pixels()), None, &settings, &cancel).unwrap();
            assert!(!preview.target_met());
            assert!(preview.bytes().len() > 1);
            assert_eq!(settings.image.edit.as_ref().unwrap().max_bytes, legacy);
        }
    }

    #[test]
    fn image_and_text_pdf_previews_apply_common_caps_without_audio_duration_rules() {
        let mut settings = ConversionSettings {
            format: OutputFormat::Pdf,
            ..Default::default()
        };
        settings.image.edit = Some(ImageEditSettings::default());
        settings.image.page = Some(PageLayoutSettings::default());
        settings.limits.max_bytes = Some(1);
        settings.limits.max_duration = Some(0.1);
        for text in [
            None,
            Some(Arc::<str>::from("Documento di prova per il limite PDF.")),
        ] {
            let (preview, _) =
                prepare_preview(Some(pixels()), text, &settings, &AtomicBool::new(false)).unwrap();
            assert!(!preview.target_met());
            let PreviewData::Pdf(pdf, limit) = preview else {
                panic!("PDF preview expected");
            };
            assert_eq!(limit, Some(1));
            let exact = pdf.exact_bytes();
            assert!(exact > 1);
            assert!(PreviewData::Pdf(pdf, Some(exact)).target_met());
        }
    }

    #[test]
    fn save_worker_rechecks_common_bytes_and_preserves_originals_and_exact_previews() {
        let cancel = AtomicBool::new(false);
        // An already prepared preview may have been encoded without a common cap.
        let encoded = image_edit::encode(
            &pixels(),
            OutputFormat::Png,
            90,
            &ImageEditSettings::default(),
            &cancel,
            |_| {},
        )
        .unwrap();
        let preview = PreviewData::Image(encoded);
        assert!(preview.target_met());
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original.png");
        let output = directory.path().join("edited.png");
        std::fs::write(&original, preview.bytes()).unwrap();
        let original_bytes = std::fs::read(&original).unwrap();
        let mut limits = ConversionLimits {
            max_bytes: Some(preview.bytes().len() as u64 - 1),
            max_duration: Some(0.1),
        };
        assert!(save_preview(Some(&original), &output, &preview, limits, &cancel).is_err());
        assert!(!output.exists());
        assert_eq!(std::fs::read(&original).unwrap(), original_bytes);
        let mut editor = ImageEditor::new(
            None,
            false,
            ConversionSettings {
                format: OutputFormat::Png,
                limits,
                ..Default::default()
            },
            ToolPaths::default(),
            vec![OutputFormat::Png],
        );
        editor.preview = Some(Arc::new(preview));
        editor.preview_revision = editor.revision;
        editor.dirty = false;
        assert!(!editor.can_save());
        limits.max_bytes = Some(original_bytes.len() as u64);
        let preview = editor.preview.as_ref().unwrap();
        save_preview(Some(&original), &output, preview, limits, &cancel).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), original_bytes);
        assert!(save_preview(Some(&original), &output, preview, limits, &cancel).is_err());
        assert_eq!(std::fs::read(&output).unwrap(), original_bytes);
    }

    #[test]
    fn actual_save_outcomes_enqueue_terminal_history_without_reclassifying_committed_outputs() {
        use the_converter::queue::JobState;
        let directory = tempfile::tempdir().unwrap();
        let history = directory.path().join("history.json");
        let input = directory.path().join("original.png");
        let output = directory.path().join("result.png");
        record_editor_history(
            Some(history.clone()),
            input.clone(),
            OutputFormat::Png,
            &Ok(output.clone()),
            true,
        )
        .unwrap();
        record_editor_history(
            Some(history.clone()),
            input.clone(),
            OutputFormat::Png,
            &Err("encoder failed".into()),
            false,
        )
        .unwrap();
        record_editor_history(
            Some(history.clone()),
            input,
            OutputFormat::Png,
            &Err("cancelled".into()),
            true,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let jobs = loop {
            let jobs = crate::gui_history::load(&history).unwrap();
            if jobs.len() == 3 {
                break jobs;
            }
            assert!(Instant::now() < deadline, "history worker did not finish");
            std::thread::sleep(Duration::from_millis(10));
        };
        let completed = jobs
            .iter()
            .find(|job| job.state == JobState::Completed)
            .unwrap();
        assert_eq!(completed.outputs.as_slice(), std::slice::from_ref(&output));
        assert!(completed.id.starts_with("editor-"));
        assert_eq!(completed.format, "PNG");
        assert!(
            jobs.iter().any(|job| job.state == JobState::Failed
                && job.error.as_deref() == Some("encoder failed"))
        );
        assert!(
            jobs.iter()
                .any(|job| job.state == JobState::Cancelled && job.outputs.is_empty())
        );
        assert!(!output.exists());
    }

    #[test]
    fn changing_txt_source_discards_previous_content() {
        let mut editor = ImageEditor::new(
            None,
            true,
            ConversionSettings::default(),
            ToolPaths::default(),
            vec![OutputFormat::Pdf],
        );
        editor.content = Content::Text("Testo del documento precedente".into());
        editor.set_input(PathBuf::from("nuova-sorgente.txt"));
        assert!(matches!(&editor.content, Content::Text(text) if text.is_empty()));
        assert!(editor.pending_load);
        assert!(!editor.can_save());
    }

    #[test]
    fn editing_after_save_request_invalidates_encoded_preview() {
        let mut editor = ImageEditor::new(
            None,
            false,
            ConversionSettings::default(),
            ToolPaths::default(),
            vec![OutputFormat::Png],
        );
        let pixels = RgbaImage::from_pixel(2, 2, image::Rgba([20, 60, 180, 255]));
        let preview = image_edit::encode(
            &pixels,
            OutputFormat::Png,
            90,
            &ImageEditSettings::default(),
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        editor.content = Content::Image(Some(Arc::new(pixels)));
        editor.preview = Some(Arc::new(PreviewData::Image(preview)));
        editor.preview_revision = editor.revision;
        editor.dirty = false;
        assert!(editor.can_save());
        editor.changed();
        assert!(!editor.can_save());
    }
}
