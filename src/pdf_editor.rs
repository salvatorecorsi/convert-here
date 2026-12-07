//! Session-local PDF editor. History shares unchanged pages and original
//! snapshots. Only explicit Save/Extract actions publish a document.
#[path = "pdf_content_ui.rs"]
mod content;
#[path = "pdf_viewport.rs"]
mod viewport;
use crate::{
    pdf_canvas::Canvas,
    theme::{self, FluentIcon},
};
use anyhow::{Context, Result, ensure};
use content::{Items, Panel, Request};
use eframe::egui::{self, Color32, Key, RichText};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use the_converter::{
    i18n::tr,
    model::OutputFormat,
    pdf_edit::{self, EditPage, Mark, MarkKind},
    pdf_forms, pdf_preview, pdf_text, platform, trf,
};
use the_converter::{pdf_ocr, tools::ToolPaths};

const MAX_PAGES: usize = 10_000;
const HISTORY: usize = 50;
const FULL: u32 = 2048;
const THUMB: u32 = 160;
type SourcePage = (usize, u32);
type KeyPage = (SourcePage, u32);

#[derive(Clone)]
struct Source {
    interactive: bool,
    original: PathBuf,
    snapshot: Arc<tempfile::NamedTempFile>,
}

#[derive(Clone, Default)]
struct Book {
    sources: Vec<Source>,
    pages: Vec<Arc<EditPage>>,
    current: usize,
    version: u64,
}

#[derive(Default)]
struct Session {
    book: Book,
    undo: VecDeque<Book>,
    redo: Vec<Book>,
    revision: u64,
    saved: u64,
    dragging: bool,
}

impl Session {
    fn checkpoint(&mut self, dragging: bool) {
        if !dragging || !self.dragging {
            if self.undo.len() == HISTORY {
                self.undo.pop_front();
            }
            self.undo.push_back(self.book.clone());
        }
        self.dragging = dragging;
        self.redo.clear();
        self.revision += 1;
        self.book.version = self.revision;
    }

    fn interactive(&self) -> bool {
        self.book.sources.first().is_some_and(|s| s.interactive)
    }

    // Snapshots belong to history entries, so undo/redo also restores the
    // underlying PDF objects. A duplicate page can diverge from its sibling.
    fn revise(&mut self, key: SourcePage, snapshot: tempfile::NamedTempFile) {
        self.checkpoint(false);
        let book = &mut self.book;
        let mut source = book.sources[key.0].clone();
        source.snapshot = Arc::new(snapshot);
        if book.pages.iter().filter(|p| p.source == Some(key)).count() > 1 {
            let idx = book.sources.len();
            book.sources.push(source);
            Arc::make_mut(&mut book.pages[book.current]).source = Some((idx, key.1));
        } else {
            book.sources[key.0] = source;
        }
    }

    fn restore(&mut self, redo: bool) {
        self.dragging = false;
        if redo {
            if let Some(next) = self.redo.pop() {
                self.undo.push_back(std::mem::replace(&mut self.book, next));
            }
        } else if let Some(prev) = self.undo.pop_back() {
            self.redo.push(std::mem::replace(&mut self.book, prev));
        }
    }

    fn move_to(&mut self, to: usize) {
        if to == self.book.current || to >= self.book.pages.len() {
            return;
        }
        self.checkpoint(false);
        let page = self.book.pages.remove(self.book.current);
        self.book.pages.insert(to, page);
        self.book.current = to;
    }

    fn insert(&mut self, page: Arc<EditPage>) {
        self.checkpoint(false);
        self.book.current += 1;
        self.book.pages.insert(self.book.current, page);
    }

    fn remove(&mut self) {
        if self.book.pages.len() < 2 {
            return;
        }
        self.checkpoint(false);
        self.book.pages.remove(self.book.current);
        self.book.current = self.book.current.min(self.book.pages.len() - 1);
    }

    fn number_pages(&mut self) {
        self.checkpoint(false);
        let total = self.book.pages.len();
        for (index, page) in self.book.pages.iter_mut().enumerate() {
            let p = Arc::make_mut(page);
            let [x, y, w, h] = p.crop.unwrap_or([0., 0., p.size[0], p.size[1]]);
            let text = format!("{} / {total}", index + 1);
            let size = 11.0_f32.min(h / 4.).min(w / 12.);
            let width = pdf_edit::text_width(&text, size);
            p.marks.push(Mark {
                rect: [x + (w - width) / 2., y + h - size * 2., width, 1.2 * size],
                kind: MarkKind::Text { text, size },
                color: [50, 50, 50],
                width: 1.,
            });
        }
    }
}

struct Import {
    sources: Vec<Source>,
    pages: Vec<Arc<EditPage>>,
}

fn prepare(paths: Vec<PathBuf>, offset: usize, remaining: usize) -> Result<Import> {
    let mut import = Import {
        sources: vec![],
        pages: vec![],
    };
    ensure!(
        paths.len() <= remaining,
        tr("Troppe pagine", "Too many pages")
    );
    let single = offset == 0 && paths.len() == 1;
    for original in paths {
        ensure!(
            original.is_file(),
            tr("File PDF non valido", "Invalid PDF file")
        );
        let mut file = std::fs::File::open(&original)?;
        let mut snapshot = tempfile::Builder::new().suffix(".pdf").tempfile()?;
        std::io::copy(&mut file, snapshot.as_file_mut())?;
        let (pages, interactive) =
            pdf_edit::inspect_document(snapshot.path(), offset + import.sources.len())
                .with_context(|| platform::display_path(&original))?;
        ensure!(
            !interactive || single,
            tr(
                "Apri il modulo da solo per conservare i campi compilabili.",
                "Open the form separately to keep its fields interactive."
            )
        );
        ensure!(
            !pages.is_empty() && pages.len() + import.pages.len() <= remaining,
            tr(
                "Il documento deve contenere da 1 a 10.000 pagine",
                "The document must contain 1 to 10,000 pages"
            )
        );
        import.pages.extend(pages.into_iter().map(Arc::new));
        import.sources.push(Source {
            interactive,
            original,
            snapshot: Arc::new(snapshot),
        });
    }
    Ok(import)
}

fn page_range(input: &str, count: usize) -> Option<Vec<usize>> {
    let mut pages = Vec::new();
    for range in input.split(',') {
        let (a, b) = range.split_once('-').unwrap_or((range, range));
        let first = a.trim().parse::<usize>().ok()?;
        let last = b.trim().parse::<usize>().ok()?;
        if first == 0 || first > last || last > count || pages.len() + last - first + 1 > MAX_PAGES
        {
            return None;
        }
        pages.extend(first - 1..last);
    }
    Some(pages)
}

type Task<T> = mpsc::Receiver<Result<T, String>>;
fn task<T: Send + 'static>(job: impl FnOnce() -> Result<T> + Send + 'static) -> Task<T> {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("pdf-editor".into())
        .spawn(move || {
            let _ = tx.send(job().map_err(|e| format!("{e:#}")));
        });
    rx
}
fn poll<T>(rx: &Task<T>) -> Option<Result<T, String>> {
    match rx.try_recv() {
        Ok(result) => Some(result),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(Err(tr(
            "Operazione PDF interrotta",
            "PDF operation interrupted",
        )
        .into())),
    }
}

struct Rendering {
    started: Instant,
    key: KeyPage,
    cancel: Arc<AtomicBool>,
    rx: Task<image::RgbaImage>,
}
impl Drop for Rendering {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct Previews {
    renderer: Option<PathBuf>,
    active: Option<Rendering>,
    images: HashMap<KeyPage, Result<egui::TextureHandle, String>>,
    order: VecDeque<KeyPage>,
}
impl Previews {
    fn texture(&self, source: Option<SourcePage>, side: u32) -> Option<egui::TextureId> {
        self.images
            .get(&(source?, side))?
            .as_ref()
            .ok()
            .map(|t| t.id())
    }

    fn refresh(
        &mut self,
        ctx: &egui::Context,
        sources: &[Source],
        current: Option<SourcePage>,
        visible: Vec<SourcePage>,
    ) {
        let Some(renderer) = self.renderer.clone() else {
            return;
        };
        // Do not let a slow thumbnail block a new selection. A late result
        // belongs only to the request that owns its receiver.
        if let Some(render) = &self.active
            && current.is_some_and(|key| {
                !self.images.contains_key(&(key, FULL)) && (key, FULL) != render.key
            })
        {
            self.active = None;
        }
        if let Some(render) = &self.active
            && let Some(result) = poll(&render.rx).or_else(|| {
                (render.started.elapsed() >= Duration::from_secs(45)).then(|| {
                    Err(tr(
                        "Tempo scaduto durante l’apertura della pagina.",
                        "Page preview timed out.",
                    )
                    .to_owned())
                })
            })
        {
            let key = render.key;
            let texture = result.map(|img| {
                let pixels = egui::ColorImage::from_rgba_unmultiplied(
                    [img.width() as usize, img.height() as usize],
                    img.as_raw(),
                );
                ctx.load_texture("pdf-page", pixels, egui::TextureOptions::LINEAR)
            });
            let limit = if key.1 == FULL { 3 } else { 60 };
            if self.order.iter().filter(|k| k.1 == key.1).count() >= limit
                && let Some(index) = self.order.iter().position(|k| k.1 == key.1)
                && let Some(old) = self.order.remove(index)
            {
                self.images.remove(&old);
            }
            self.images.insert(key, texture);
            self.order.push_back(key);
            self.active = None;
            ctx.request_repaint();
        }
        let next = current
            .map(|k| (k, FULL))
            .into_iter()
            .chain(visible.into_iter().map(|k| (k, THUMB)))
            .find(|k| !self.images.contains_key(k));
        if self.active.is_some() {
            ctx.request_repaint_after(Duration::from_millis(30));
            return;
        }
        if let Some(key @ ((id, page), side)) = next {
            let snapshot = sources[id].snapshot.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            let flag = cancel.clone();
            let rx =
                task(move || pdf_preview::render(&renderer, snapshot.path(), page, side, &flag));
            self.active = Some(Rendering {
                started: Instant::now(),
                key,
                cancel,
                rx,
            });
            ctx.request_repaint_after(Duration::from_millis(30));
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Action {
    Stay,
    Back,
    Install { poppler: bool, tesseract: bool },
}

enum Event {
    Added(Import),
    Content(SourcePage, Items, Option<String>),
    Recognized(SourcePage, Vec<pdf_ocr::Line>, bool),
    Revised(SourcePage, tempfile::NamedTempFile),
    Saved {
        path: PathBuf,
        full: bool,
        warning: Option<String>,
    },
}
#[derive(Clone, Copy)]
enum Dialog {
    #[cfg(windows)]
    Ai(SourcePage),
    Leave(Action),
    Extract,
    Move,
}

pub(crate) struct PdfEditor {
    session: Session,
    panel: Option<Panel>,
    tools: ToolPaths,
    scan_cancel: Option<Arc<AtomicBool>>,
    #[cfg(windows)]
    ai_settings: crate::settings_ui::AiSettings,
    output_dir: Option<PathBuf>,
    previews: Previews,
    canvas: Canvas,
    work: Option<Task<Event>>,
    dialog: Option<Dialog>,
    zoom: f32,
    range: String,
    destination: usize,
    scroll_to_page: bool,
    error: Option<String>,
    output: Option<PathBuf>,
    closing: bool,
}

// Rendering the immutable source would otherwise bypass the editor's masks.
#[cfg(windows)]
fn ai_page_ready(page: &EditPage, key: SourcePage) -> bool {
    page.source == Some(key) && page.crop.is_none() && page.marks.is_empty()
}

fn zoom_controls(ui: &mut egui::Ui, zoom: &mut f32) {
    if ui.button("−").clicked() {
        *zoom = (*zoom / 1.25).max(0.5);
    }
    if ui
        .button(format!("{:.0}%", 100. * *zoom))
        .on_hover_text(tr("Adatta alla finestra", "Fit page"))
        .clicked()
    {
        *zoom = 1.;
    }
    if ui.button("+").clicked() {
        *zoom = (*zoom * 1.25).min(6.);
    }
}

impl PdfEditor {
    pub(crate) fn new(paths: Vec<PathBuf>, tools: ToolPaths, output_dir: Option<PathBuf>) -> Self {
        Self {
            session: Session::default(),
            panel: None,
            output_dir,
            previews: Previews {
                renderer: tools.pdftoppm.clone(),
                ..Default::default()
            },
            tools,
            scan_cancel: None,
            #[cfg(windows)]
            ai_settings: Default::default(),
            canvas: Canvas::default(),
            work: Some(task(move || prepare(paths, 0, MAX_PAGES).map(Event::Added))),
            dialog: None,
            zoom: 1.,
            range: String::new(),
            destination: 1,
            scroll_to_page: true,
            error: None,
            output: None,
            closing: false,
        }
    }

    pub(crate) fn update_tools(&mut self, tools: &ToolPaths) {
        self.tools = tools.clone();
        if self.previews.renderer != tools.pdftoppm {
            self.previews.renderer.clone_from(&tools.pdftoppm);
            self.invalidate();
        }
        if let Some(panel) = &mut self.panel {
            panel.error = None;
        }
    }

    fn receive(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.work else { return };
        let Some(event) = poll(rx) else {
            ctx.request_repaint_after(Duration::from_millis(40));
            return;
        };
        self.work = None;
        if self
            .scan_cancel
            .take()
            .is_some_and(|c| c.load(Ordering::Relaxed))
        {
            return;
        }
        match event {
            Err(e) => {
                if let Some(panel) = &mut self.panel {
                    panel.error = Some(e);
                } else {
                    self.error = Some(e);
                }
            }
            Ok(Event::Recognized(key, lines, ai)) => {
                let mut result = Panel::from_ocr(key, lines);
                result.ai_result = ai;
                if let Some(previous) = &self.panel {
                    result.language = previous.language;
                }
                self.panel = Some(result);
            }
            Ok(Event::Content(key, mut items, warning)) => {
                // Labels follow the displayed order, widget bounds keep their source page.
                if let Items::Form(fields) = &mut items {
                    let order: HashMap<_, _> = self
                        .session
                        .book
                        .pages
                        .iter()
                        .enumerate()
                        .filter_map(|(i, p)| Some((p.source?.1, i as u32 + 1)))
                        .collect();
                    for field in fields {
                        for page in &mut field.pages {
                            *page = order[page];
                        }
                        field.pages.sort_unstable();
                    }
                }
                self.canvas.deselect();
                let mut panel = Panel::new(key, items);
                panel.error = warning;
                self.panel = Some(panel);
            }
            Ok(Event::Revised(key, file)) => {
                self.session.revise(key, file);
                self.panel = None;
                self.output = None;
                self.invalidate();
                self.page_changed();
            }
            Ok(Event::Added(import)) => {
                if !self.session.book.sources.is_empty() {
                    self.session.checkpoint(false);
                }
                let book = &mut self.session.book;
                book.sources.extend(import.sources);
                book.current = book.pages.len();
                book.pages.extend(import.pages);
                self.page_changed();
            }
            Ok(Event::Saved {
                path,
                full,
                warning,
            }) => {
                if full {
                    self.session.saved = self.session.book.version;
                }
                self.error = warning;
                self.output = Some(path);
            }
        }
    }

    fn open_content(&mut self, form: bool) {
        let book = &self.session.book;
        let Some(key) = book.pages[book.current].source else {
            return;
        };
        let snapshot = book.sources[key.0].snapshot.clone();
        self.error = None;
        self.work = Some(task(move || {
            let doc = lopdf::Document::load(snapshot.path())?;
            let items = if form {
                Items::Form(pdf_forms::inspect(&doc)?)
            } else {
                match pdf_text::inspect(&doc, key.1) {
                    Ok(runs) => Items::Text(runs),
                    Err(e) => {
                        return Ok(Event::Content(
                            key,
                            Items::Text(vec![]),
                            Some(e.to_string()),
                        ));
                    }
                }
            };
            Ok(Event::Content(key, items, None))
        }));
    }

    fn content_view(&mut self, ctx: &egui::Context) -> Action {
        let mut action = Action::Stay;
        let colors = theme::palette(ctx);
        let panel = self.panel.as_mut().unwrap();
        let key = panel.source;
        let form = panel.is_form();
        let current = self.session.book.current;
        let response = egui::SidePanel::right("pdf-inspector")
            .frame(egui::Frame::new().fill(colors.canvas).inner_margin(14))
            .min_width(345.)
            .default_width(385.)
            .max_width(ctx.content_rect().width() * 0.55)
            .show(ctx, |ui| panel.show(ui, current + 1, &self.tools))
            .inner;
        match response {
            Request::Cancel => {
                self.panel = None;
                ctx.request_repaint();
                return Action::Stay;
            }
            Request::Install { poppler, tesseract } => {
                action = Action::Install { poppler, tesseract };
            }
            #[cfg(windows)]
            Request::AskAi => {
                self.ai_settings = Default::default();
                self.dialog = Some(Dialog::Ai(key));
            }
            Request::Scan(language) => {
                let snapshot = self.session.book.sources[key.0].snapshot.clone();
                let size = self.session.book.pages[current].size;
                let tools = self.tools.clone();
                let cancel = Arc::new(AtomicBool::new(false));
                self.scan_cancel = Some(cancel.clone());
                panel.error = None;
                self.work = Some(task(move || {
                    let lines = pdf_ocr::recognize(
                        snapshot.path(),
                        key.1,
                        size,
                        &tools,
                        &language,
                        &cancel,
                    )?;
                    Ok(Event::Recognized(key, lines, false))
                }));
                ctx.request_repaint();
                return Action::Stay;
            }
            Request::Page(number) => {
                if (1..=self.session.book.pages.len()).contains(&(number as usize)) {
                    self.session.book.current = number as usize - 1;
                    self.scroll_to_page = true;
                }
            }
            Request::Apply(changes) => {
                let ocr = panel.ocr.clone();
                let snapshot = self.session.book.sources[key.0].snapshot.clone();
                self.work = Some(task(move || {
                    let file = pdf_edit::revision(snapshot.path(), |doc| {
                        if form {
                            pdf_forms::apply(doc, &changes)
                        } else if let Some(lines) = &ocr {
                            pdf_edit::apply_ocr(doc, key.1, lines, &changes)
                        } else {
                            pdf_text::apply(doc, key.1, &changes)
                        }
                    })?;
                    Ok(Event::Revised(key, file))
                }));
                ctx.request_repaint();
                return Action::Stay;
            }
            Request::None => {}
        }
        let book = &mut self.session.book;
        egui::TopBottomPanel::top("pdf-review-header")
            .frame(egui::Frame::new().fill(colors.card).inner_margin(10))
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(tr("Anteprima", "Preview"));
                    if form {
                        let mut n = book.current + 1;
                        if ui
                            .add(egui::DragValue::new(&mut n).range(1..=book.pages.len()))
                            .changed()
                        {
                            book.current = n - 1;
                            self.scroll_to_page = true;
                        }
                        ui.weak(format!("/ {}", book.pages.len()));
                    }
                    zoom_controls(ui,&mut self.zoom);
                });
                if panel.dirty() {
                    ui.weak(tr("Premi Applica per aggiornare l’anteprima.", "Apply to refresh the preview."));
                } else {
                    ui.weak(tr("Ctrl + rotella per lo zoom. Trascina con la rotella premuta per spostarti.", "Ctrl + wheel to zoom. Hold the wheel and drag to pan."));
                }
            });
        let page = &book.pages[book.current];
        self.previews
            .refresh(ctx, &book.sources, page.source, vec![]);
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(colors.canvas).inner_margin(12))
            .show(ctx, |ui| {
                if let Some(texture) = self.previews.texture(page.source, FULL) {
                    let [w, h] = page.size;
                    let (w, h) = if page.rotation % 2 == 1 {
                        (h, w)
                    } else {
                        (w, h)
                    };
                    viewport::page_view(
                        ui,
                        (book.current, true),
                        page.size,
                        page.rotation,
                        &mut self.zoom,
                        |ui, scale| {
                            let (_, rect) = ui.allocate_space(egui::vec2(
                                ui.available_width().max(w * scale),
                                h * scale,
                            ));
                            let view = self.canvas.preview(
                                ui.painter(),
                                page,
                                Some(texture),
                                rect.center(),
                                scale,
                            );
                            if let Some((_, number)) = page.source {
                                panel.targets(ui, view, number);
                            }
                        },
                    );
                } else if self.previews.renderer.is_none() {
                    if ui
                        .button(tr(
                            "Installa Poppler per l’anteprima…",
                            "Install Poppler for previews…",
                        ))
                        .clicked()
                    {
                        action = Action::Install {
                            poppler: true,
                            tesseract: false,
                        };
                    }
                } else if let Some(Err(message)) =
                    self.previews.images.get(&(page.source.unwrap(), FULL))
                {
                    ui.colored_label(colors.error, message);
                } else {
                    ui.spinner();
                }
            });
        action
    }

    fn page_changed(&mut self) {
        self.canvas.deselect();
        self.scroll_to_page = true;
        self.session.dragging = false;
    }

    fn append(&mut self, paths: Vec<PathBuf>) {
        if self.session.interactive() {
            self.error = Some(
                tr(
                    "Il modulo deve restare in un PDF separato.",
                    "Keep this form in a separate PDF.",
                )
                .to_owned(),
            );
            return;
        }
        if paths.is_empty() {
            return;
        }
        let offset = self.session.book.sources.len();
        let remaining = MAX_PAGES - self.session.book.pages.len();
        self.error = None;
        self.work = Some(task(move || {
            prepare(paths, offset, remaining).map(Event::Added)
        }));
    }

    fn save(&mut self, selection: Option<Vec<usize>>) {
        let input = self.session.book.sources[0].original.clone();
        let stem = input.file_stem().unwrap_or_default().to_string_lossy();
        let full = selection.is_none();
        let suffix = if full {
            tr("modificato", "edited")
        } else {
            tr("estratto", "extract")
        };
        let mut dialog = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .set_file_name(format!("{stem}-{suffix}.pdf"));
        if let Some(dir) = self.output_dir.as_deref().or_else(|| input.parent()) {
            dialog = dialog.set_directory(dir);
        }
        let Some(mut path) = dialog.save_file() else {
            return;
        };
        if !path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("pdf"))
        {
            path.set_extension("pdf");
        }
        if path.exists() {
            self.error = Some(
                tr(
                    "Il file esiste già. Scegli un nuovo nome per la copia.",
                    "This file already exists. Choose a new name for the copy.",
                )
                .into(),
            );
            return;
        }
        let pages = match selection {
            Some(indices) => indices
                .into_iter()
                .map(|i| self.session.book.pages[i].clone())
                .collect(),
            None => self.session.book.pages.clone(),
        };
        let sources = self.session.book.sources.clone();
        self.error = None;
        self.output = None;
        self.work = Some(task(move || {
            let paths: Vec<_> = sources
                .iter()
                .map(|s| s.snapshot.path().to_owned())
                .collect();
            let pages: Vec<_> = pages.into_iter().map(Arc::unwrap_or_clone).collect();
            let result = pdf_edit::save(&paths, &pages, &path)
                .map(|_| path.clone())
                .map_err(|e| format!("{e:#}"));
            let warning = crate::image_editor::record_editor_history(
                crate::gui_history::path(),
                input,
                OutputFormat::Pdf,
                &result,
                false,
            )
            .err()
            .map(|e| format!("{e:#}"));
            result.map_err(anyhow::Error::msg)?;
            Ok(Event::Saved {
                path,
                full,
                warning,
            })
        }));
    }

    fn invalidate(&mut self) {
        self.previews.active = None;
        self.previews.images.clear();
        self.previews.order.clear();
    }

    fn history(&mut self, redo: bool) {
        let previous = self.session.book.sources.clone();
        self.session.restore(redo);
        if previous.len() != self.session.book.sources.len()
            || previous
                .iter()
                .zip(&self.session.book.sources)
                .any(|(a, b)| !Arc::ptr_eq(&a.snapshot, &b.snapshot))
        {
            self.invalidate();
        }
        self.page_changed();
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some()
            || ctx.memory(|m| m.top_modal_layer().is_some())
            || self.canvas.modal_open()
            || ctx.wants_keyboard_input()
            || egui::Popup::is_any_open(ctx)
        {
            return;
        }
        let key = |modifiers, key| ctx.input_mut(|i| i.consume_key(modifiers, key));
        if key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::Z)
            || key(egui::Modifiers::COMMAND, Key::Y)
        {
            self.history(true);
        } else if key(egui::Modifiers::COMMAND, Key::Z) {
            self.history(false);
        } else if key(egui::Modifiers::COMMAND, Key::S) {
            self.save(None);
        } else if key(egui::Modifiers::NONE, Key::PageDown) {
            let book = &mut self.session.book;
            book.current = (book.current + 1).min(book.pages.len() - 1);
            self.page_changed();
        } else if key(egui::Modifiers::NONE, Key::PageUp) {
            self.session.book.current = self.session.book.current.saturating_sub(1);
            self.page_changed();
        }
    }

    fn page_menu(&mut self, ui: &mut egui::Ui) {
        let index = self.session.book.current;
        let count = self.session.book.pages.len();
        let room = count < MAX_PAGES && !self.session.interactive();
        if self.session.interactive() {
            ui.set_max_width(280.);
            ui.weak(tr("Per mantenere il modulo compilabile, tutte le pagine devono restare nel PDF una volta sola.","Keep every page exactly once so the form remains interactive."));
        }
        if ui.button(tr("Ruota a destra", "Rotate right")).clicked() {
            self.rotate(1);
        } else if ui.button(tr("Ruota a sinistra", "Rotate left")).clicked() {
            self.rotate(3);
        } else if ui
            .add_enabled(
                room,
                egui::Button::new(tr("Duplica pagina", "Duplicate page")),
            )
            .clicked()
        {
            self.session.insert(self.session.book.pages[index].clone());
        } else if ui
            .add_enabled(
                room,
                egui::Button::new(tr("Inserisci pagina vuota", "Insert blank page")),
            )
            .clicked()
        {
            let current = &self.session.book.pages[index];
            let [_, _, w, h] = current
                .crop
                .unwrap_or([0., 0., current.size[0], current.size[1]]);
            let size = if current.rotation % 2 == 1 {
                [h, w]
            } else {
                [w, h]
            };
            self.session.insert(Arc::new(EditPage {
                source: None,
                size,
                rotation: 0,
                crop: None,
                marks: vec![],
            }));
        } else if ui
            .add_enabled(
                count > 1,
                egui::Button::new(tr("Sposta alla posizione…", "Move to position…")),
            )
            .clicked()
        {
            self.destination = index + 1;
            self.dialog = Some(Dialog::Move);
        } else if ui
            .add_enabled(
                count > 1 && !self.session.interactive(),
                egui::Button::new(tr("Elimina pagina", "Delete page")),
            )
            .clicked()
        {
            self.session.remove();
        } else if ui
            .button(tr("Numera tutte le pagine", "Number all pages"))
            .on_hover_text(tr(
                "Aggiunge numeri di pagina come testo modificabile nell’ordine attuale.",
                "Adds editable page numbers in the current order.",
            ))
            .clicked()
        {
            self.session.number_pages();
        } else if ui
            .add_enabled(
                !self.session.interactive(),
                egui::Button::new(tr("Estrai pagine…", "Extract pages…")),
            )
            .clicked()
        {
            self.range = (index + 1).to_string();
            self.dialog = Some(Dialog::Extract);
        } else {
            return;
        }
        self.page_changed();
        ui.close();
    }

    fn rotate(&mut self, turns: u8) {
        self.session.checkpoint(false);
        let book = &mut self.session.book;
        let page = Arc::make_mut(&mut book.pages[book.current]);
        page.rotation = (page.rotation + turns) % 4;
    }

    fn header(&mut self, ui: &mut egui::Ui) -> Action {
        let mut action = Action::Stay;
        ui.horizontal(|ui| {
            if theme::editor_back(ui, true, tr("Editor PDF", "PDF editor")) {
                action = Action::Back;
            }
            ui.separator();
            if ui
                .add_enabled(
                    !self.session.undo.is_empty(),
                    egui::Button::new(tr("Annulla", "Undo")),
                )
                .on_hover_text("Ctrl+Z")
                .clicked()
            {
                self.history(false);
            }
            if ui
                .add_enabled(
                    !self.session.redo.is_empty(),
                    egui::Button::new(tr("Ripeti", "Redo")),
                )
                .on_hover_text("Ctrl+Y")
                .clicked()
            {
                self.history(true);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let save = theme::primary_save(ui.ctx(), tr("Salva copia…", "Save copy…"));
                if ui.add(save).on_hover_text(tr(
                    "Ctrl+S · Salva una copia. L’unione e l’estrazione possono rimuovere segnalibri e metadati.",
                    "Ctrl+S · Save a copy. Merging or extracting pages can remove bookmarks and metadata."
                )).clicked() {
                    self.save(None);
                }
                let book = &self.session.book;
                if let Some((source, _)) = book.pages[book.current].source {
                    theme::editor_filename(ui, &book.sources[source].original);
                }
            });
        });
        action
    }

    fn tools_panel(&mut self, ui: &mut egui::Ui, page: &mut EditPage, ready: bool) -> bool {
        let mut changed = false;
        ui.spacing_mut().item_spacing.y = if theme::compact_options(ui.ctx()) {
            8.
        } else {
            12.
        };
        theme::setting_card(ui, tr("Contenuto", "Content"), |ui| {
            let size = [ui.available_width(), 34.];
            ui.add_enabled_ui(page.source.is_some(), |ui| {
                let edit = theme::primary_button(
                    ui.ctx(),
                    FluentIcon::Edit,
                    tr("Modifica testo", "Edit text"),
                );
                if ui
                    .add_sized(size, edit)
                    .on_hover_text(tr(
                        "Correggi il testo o riconoscilo da una scansione.",
                        "Edit text or recognize it from a scan.",
                    ))
                    .clicked()
                {
                    self.open_content(false);
                }
            });
            if self.session.interactive()
                && ui
                    .add_sized(size, egui::Button::new(tr("Compila modulo", "Fill form")))
                    .clicked()
            {
                self.open_content(true);
            }
        });
        theme::setting_card(ui, tr("Elementi", "Elements"), |ui| {
            ui.add_enabled_ui(ready, |ui| changed |= self.canvas.toolbar(ui, page));
        });
        theme::setting_card(ui, tr("Pagine", "Pages"), |ui| {
            theme::menu_button(ui, tr("Gestisci pagine", "Manage pages"), |ui| {
                self.page_menu(ui)
            });
            ui.add_enabled_ui(ready, |ui| changed |= self.canvas.crop_controls(ui, page));
            let add = theme::button_text(
                FluentIcon::Add,
                tr("Aggiungi PDF…", "Add PDF…"),
                theme::palette(ui.ctx()).text,
            );
            if !self.session.interactive()
                && ui
                    .add_sized([ui.available_width(), 32.], egui::Button::new(add))
                    .clicked()
                && let Some(files) = rfd::FileDialog::new()
                    .add_filter("PDF", &["pdf"])
                    .pick_files()
            {
                self.append(files);
            }
        });
        ui.weak(tr(
            "Ctrl + rotella per lo zoom. Tieni premuta la rotella e trascina per spostarti.",
            "Ctrl + wheel to zoom. Hold the wheel and drag to pan.",
        ));
        changed
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) -> Vec<SourcePage> {
        let colors = theme::palette(ui.ctx());
        let current = self.session.book.current;
        let count = self.session.book.pages.len();
        let mut visible = vec![];
        let mut select = None;
        let mut movement = None;
        ui.label(theme::heading(tr("Pagine", "Pages"), theme::SUBTITLE));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.;
            let mut n = current + 1;
            if ui
                .add(egui::DragValue::new(&mut n).range(1..=count))
                .changed()
            {
                select = Some(n - 1);
            }
            ui.weak(format!("/ {count}"));
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.;
            ui.spacing_mut().button_padding.x = 8.;
            for (icon, tip, to) in [
                (
                    FluentIcon::ChevronUp,
                    tr("Sposta su", "Move up"),
                    current.checked_sub(1),
                ),
                (
                    FluentIcon::ChevronDown,
                    tr("Sposta giù", "Move down"),
                    (current + 1 < count).then_some(current + 1),
                ),
            ] {
                if ui
                    .add_enabled(to.is_some(), egui::Button::new(theme::icon(icon, 14.)))
                    .on_hover_text(tip)
                    .clicked()
                {
                    movement = to;
                }
            }
            if ui
                .button(theme::icon(FluentIcon::Refresh, 14.))
                .on_hover_text(tr("Ruota a destra", "Rotate right"))
                .clicked()
            {
                self.rotate(1);
                self.page_changed();
            }
        });
        let row = 119.;
        let mut scroll = egui::ScrollArea::vertical().id_salt("pdf-pages");
        if self.scroll_to_page {
            self.scroll_to_page = false;
            scroll = scroll.vertical_scroll_offset(
                ((row + ui.spacing().item_spacing.y) * current as f32
                    - ui.available_height() * 0.4)
                    .max(0.),
            );
        }
        scroll.show_rows(ui, row, count, |ui, rows| {
            for index in rows {
                let page = &self.session.book.pages[index];
                let (rect, response) =
                    ui.allocate_exact_size(egui::vec2(112., row), egui::Sense::click_and_drag());
                let active = current == index;
                let over = response.hovered() || response.contains_pointer();
                let stroke = if active {
                    egui::Stroke::new(2.0_f32, colors.accent)
                } else {
                    egui::Stroke::new(1.0_f32, colors.stroke)
                };
                let painter = ui.painter();
                painter.rect(
                    rect,
                    5.,
                    if over { colors.card_hover } else { colors.card },
                    stroke,
                    egui::StrokeKind::Inside,
                );
                if let Some(id) = page.source {
                    visible.push(id);
                }
                self.canvas.thumbnail(
                    painter,
                    page,
                    self.previews.texture(page.source, THUMB),
                    rect.center_top() + egui::vec2(0., 49.),
                );
                let badge = if !page.marks.is_empty() || page.crop.is_some() || page.rotation != 0 {
                    " •"
                } else {
                    ""
                };
                painter.text(
                    rect.center_bottom() - egui::vec2(0., 14.),
                    egui::Align2::CENTER_CENTER,
                    format!("{}{badge}", index + 1),
                    theme::semibold_font(13.),
                    if active { colors.accent } else { colors.text },
                );
                if response.clicked() {
                    select = Some(index);
                }
                if response.drag_started() {
                    response.dnd_set_drag_payload(index);
                }
                if let Some(from) = response.dnd_release_payload::<usize>()
                    && *from < count
                {
                    self.session.book.current = *from;
                    movement = Some(index);
                }
                if response.dnd_hover_payload::<usize>().is_some() {
                    painter.hline(
                        rect.x_range(),
                        rect.top(),
                        egui::Stroke::new(3.0_f32, colors.accent),
                    );
                }
                response.on_hover_text(tr(
                    "Trascina per riordinare. Il punto indica una pagina modificata.",
                    "Drag to reorder. A dot indicates an edited page.",
                ));
            }
        });
        if let Some(next) = select {
            self.session.book.current = next;
            self.page_changed();
        }
        if let Some(to) = movement {
            self.session.move_to(to);
            self.page_changed();
        }
        visible
    }

    fn footer(&mut self, ui: &mut egui::Ui) {
        let colors = theme::palette(ui.ctx());
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.;
            ui.spacing_mut().button_padding = egui::vec2(8., 3.);
            zoom_controls(ui, &mut self.zoom);
            ui.separator();
            let number = self.session.book.current + 1;
            let count = self.session.book.pages.len();
            let name = trf!("Pagina {number} di {count}", "Page {number} of {count}");
            if self.session.saved != self.session.book.version {
                ui.colored_label(colors.accent, "●")
                    .on_hover_text(tr("Modifiche da salvare", "Unsaved changes"));
            }
            ui.add(egui::Label::new(name).truncate());
        });
        if let Some(error) = self.error.clone() {
            ui.horizontal_wrapped(|ui| {
                if ui.small_button("×").clicked() {
                    self.error = None;
                }
                ui.colored_label(colors.error, error);
            });
        }
        if let Some(path) = self.output.clone() {
            ui.horizontal(|ui| {
                if ui.small_button("×").clicked() {
                    self.output = None;
                }
                if ui.button(tr("Apri cartella", "Open folder")).clicked()
                    && let Some(parent) = path.parent()
                    && let Err(error) = platform::open_folder(parent)
                {
                    self.error = Some(error.to_string());
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(platform::display_path(&path)).color(colors.success),
                    )
                    .truncate(),
                );
            });
        }
    }

    fn modal(&mut self, ctx: &egui::Context, dialog: Dialog) -> Action {
        let mut action = Action::Stay;
        let response = egui::Modal::new("pdf-dialog".into()).show(ctx, |ui| {
            ui.set_width(360.);
            match dialog {
                #[cfg(windows)]
                Dialog::Ai(key) => {
                    ui.set_width(410.);
                    let book = &self.session.book;
                    let page = &book.pages[book.current];
                    let n = book.current + 1;
                    ui.heading(trf!("Scansione AI · Pagina {n}", "AI scan · Page {n}"));
                    if !ai_page_ready(page, key) {
                        ui.label(tr(
                            "Per evitare di inviare contenuti nascosti da ritagli o elementi aggiunti, salva una copia e riaprila prima della scansione AI.",
                            "To avoid sending content hidden by cropping or added elements, save and reopen a copy before using AI.",
                        ));
                    } else if !self.ai_settings.configured() {
                        self.ai_settings.show(ui);
                    } else {
                        ui.label(tr(
                            "OpenAI riceverà un’immagine di questa pagina per riconoscere il testo con GPT-4.1 mini. L’uso dell’API può avere un costo.",
                            "OpenAI will receive an image of this page for text recognition with GPT-4.1 mini. API charges may apply.",
                        ));
                        ui.weak(tr(
                            "Prosegui solo se puoi condividere il contenuto. Dopo l’invio, annullare non ritira la richiesta.",
                            "Continue only if you can share the content. Cancelling after sending cannot recall the request.",
                        ));
                        if ui.add(theme::primary_button(ctx, FluentIcon::Export,
                            tr("Invia pagina a OpenAI", "Send page to OpenAI"))).clicked()
                            && let Some(renderer) = self.tools.pdftoppm.clone()
                            && self.panel.as_ref().is_some_and(|p| p.source == key && !p.dirty() && !p.is_form())
                        {
                            let snapshot = book.sources[key.0].snapshot.clone();
                            let size = page.size;
                            let cancel = Arc::new(AtomicBool::new(false));
                            self.scan_cancel = Some(cancel.clone());
                            self.work = Some(task(move || {
                                let lines = the_converter::ai_ocr::recognize(
                                    &renderer, snapshot.path(), key.1, size, &cancel,
                                )?;
                                Ok(Event::Recognized(key, lines, true))
                            }));
                            self.dialog = None;
                            ctx.request_repaint();
                        }
                    }
                }
                Dialog::Leave(to) => {
                    ui.heading(tr("Modifiche non salvate", "Unsaved changes"));
                    ui.label(tr(
                        "Vuoi uscire e perdere le modifiche a questo PDF?",
                        "Leave and discard the changes to this PDF?",
                    ));
                    if ui
                        .button(tr("Esci senza salvare", "Discard changes"))
                        .clicked()
                    {
                        self.dialog = None;
                        if to == Action::Stay {
                            self.closing = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        } else {
                            action = to;
                        }
                    }
                }
                Dialog::Extract => {
                    ui.heading(tr("Estrai pagine", "Extract pages"));
                    ui.label(tr(
                        "Indica le pagine nell’ordine desiderato, ad esempio 1-3, 5, 2.",
                        "Enter pages in the desired order, for example 1-3, 5, 2.",
                    ));
                    ui.text_edit_singleline(&mut self.range);
                    let indices = page_range(&self.range, self.session.book.pages.len());
                    if let Some(indices) = indices {
                        if ui
                            .button(tr("Salva selezione…", "Save selection…"))
                            .clicked()
                        {
                            self.dialog = None;
                            self.save(Some(indices));
                        }
                    } else {
                        ui.colored_label(
                            theme::palette(ctx).error,
                            tr("Controlla i numeri di pagina.", "Check the page numbers."),
                        );
                    }
                }
                Dialog::Move => {
                    ui.heading(tr("Sposta alla posizione", "Move to position"));
                    ui.add(
                        egui::DragValue::new(&mut self.destination)
                            .range(1..=self.session.book.pages.len()),
                    );
                    if ui.button(tr("Sposta", "Move")).clicked() {
                        self.session.move_to(self.destination - 1);
                        self.page_changed();
                        self.dialog = None;
                    }
                }
            }
            if ui.button(tr("Annulla", "Cancel")).clicked() {
                self.dialog = None;
            }
        });
        if response.should_close() {
            self.dialog = None;
        }
        #[cfg(windows)]
        if self.dialog.is_none() {
            self.ai_settings = Default::default();
        }
        action
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context) -> Action {
        theme::sync_window_theme(ctx);
        self.receive(ctx);
        let busy = self.work.is_some();
        let dirty = self.session.saved != self.session.book.version
            || self.panel.as_ref().is_some_and(Panel::dirty);
        if ctx.input(|i| i.viewport().close_requested()) && !self.closing && (busy || dirty) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !busy {
                self.dialog = Some(Dialog::Leave(Action::Stay));
            }
        }
        if (!dirty || self.closing)
            && let Some((warning, _)) = crate::gui_history::guard_close(ctx, busy, self.closing)
        {
            self.error = Some(warning);
        }
        let mut action = Action::Stay;
        let colors = theme::palette(ctx);
        if busy || self.session.book.pages.is_empty() {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(60.);
                    ui.heading(tr("Editor PDF", "PDF editor"));
                    if busy {
                        ui.spinner();
                        if let Some(cancel) = &self.scan_cancel {
                            ui.label(tr(
                                "Riconoscimento del testo sulla pagina…",
                                "Recognizing page text…",
                            ));
                            if ui
                                .add_enabled(
                                    !cancel.load(Ordering::Relaxed),
                                    egui::Button::new(tr("Annulla", "Cancel")),
                                )
                                .clicked()
                            {
                                cancel.store(true, Ordering::Relaxed);
                                // A synchronous HTTPS receive can still be pending. The
                                // detached worker owns its snapshot and cannot apply edits.
                                self.work = None;
                                self.scan_cancel = None;
                                ctx.request_repaint();
                            }
                        } else {
                            ui.label(tr("Preparazione del PDF…", "Preparing PDF…"));
                        }
                    } else {
                        if let Some(message) = &self.error {
                            ui.colored_label(colors.error, message);
                        }
                        if ui.button(tr("Torna ai file", "Back to files")).clicked() {
                            action = Action::Back;
                        }
                    }
                });
            });
            return action;
        }
        if self.panel.is_some() {
            action = self.content_view(ctx);
            if let Some(dialog) = self.dialog {
                return self.modal(ctx, dialog);
            }
            return action;
        }
        self.shortcuts(ctx);
        if self.work.is_some() {
            ctx.request_repaint();
            return Action::Stay;
        }
        if self.dialog.is_none() && !self.canvas.modal_open() {
            let paths = ctx.input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .filter_map(|f| f.path.clone())
                    .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("pdf")))
                    .collect::<Vec<_>>()
            });
            if !paths.is_empty() {
                self.append(paths);
                ctx.request_repaint();
                return Action::Stay;
            }
        }
        let frame = egui::Frame::new()
            .fill(colors.card)
            .inner_margin(egui::Margin::symmetric(14, 8));
        egui::TopBottomPanel::top("pdf-file")
            .frame(theme::editor_header(ctx))
            .show(ctx, |ui| {
                action = self.header(ui);
            });
        if self.work.is_some() {
            ctx.request_repaint();
            return Action::Stay;
        }
        egui::TopBottomPanel::bottom("pdf-status")
            .frame(frame)
            .show(ctx, |ui| self.footer(ui));
        let visible = egui::SidePanel::left("pdf-pages-panel")
            .exact_width(145.)
            .resizable(false)
            .frame(egui::Frame::new().fill(colors.canvas).inner_margin(10))
            .show(ctx, |ui| self.sidebar(ui))
            .inner;
        let current = self.session.book.current;
        let mut page = (*self.session.book.pages[current]).clone();
        self.previews
            .refresh(ctx, &self.session.book.sources, page.source, visible);
        let texture = self.previews.texture(page.source, FULL);
        let ready = page.source.is_none() || texture.is_some();
        let mut changed = false;
        let version = self.session.book.version;
        egui::SidePanel::right("pdf-tools")
            .exact_width(260.)
            .resizable(false)
            .frame(egui::Frame::new().fill(colors.canvas).inner_margin(14))
            .show(ctx, |ui| {
                ui.label(theme::heading(tr("Strumenti", "Tools"), theme::SUBTITLE));
                ui.add_space(4.);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        changed |= self.tools_panel(ui, &mut page, ready);
                    });
            });
        if self.work.is_some()
            || version != self.session.book.version
            || current != self.session.book.current
        {
            ctx.request_repaint();
            return Action::Stay;
        }
        let background = if ctx.style().visuals.dark_mode {
            Color32::from_gray(23)
        } else {
            Color32::from_rgb(226, 230, 235)
        };
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(background).inner_margin(14))
            .show(ctx, |ui| {
                if ready {
                    viewport::page_view(ui, (current,false), page.size,page.rotation, &mut self.zoom, |ui,scale| {
                            changed |= self.canvas.show(ui, &mut page, texture, scale);
                        });
                } else {
                    ui.vertical_centered(|ui| {
                        ui.add_space(56.);
                        if self.previews.renderer.is_none() {
                            ui.heading(tr("Anteprima PDF", "PDF preview"));
                            ui.label(tr(
                                "Per vedere e annotare le pagine, configura Poppler nei motori. Puoi già organizzare ed estrarre le pagine.",
                                "Set up Poppler in Engines to preview and annotate pages. You can already organize and extract pages.",
                            ));
                            if ui.button(tr("Installa Poppler…", "Install Poppler…")).clicked() {
                                action = Action::Install {poppler:true,tesseract:false};
                            }
                        } else if let Some(source) = page.source
                            && let Some(Err(msg)) = self.previews.images.get(&(source, FULL))
                        {
                            ui.colored_label(colors.error, msg);
                            if ui.button(tr("Riprova", "Retry")).clicked() {
                                self.previews.images.remove(&(source, FULL));
                                self.previews.order.retain(|k| *k != (source, FULL));
                                ctx.request_repaint();
                            }
                        } else {
                            ui.spinner();
                            ui.label(tr("Apertura pagina…", "Opening page…"));
                        }
                    });
                }
            });
        let down = ctx.input(|i| i.pointer.primary_down());
        if changed {
            self.session.checkpoint(down || self.session.dragging);
            self.session.book.pages[current] = Arc::new(page);
        }
        if !down {
            self.session.dragging = false;
        }
        if action == Action::Back && self.session.book.version != self.session.saved {
            self.dialog = Some(Dialog::Leave(action));
            action = Action::Stay;
        }
        if let Some(dialog) = self.dialog {
            return self.modal(ctx, dialog);
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sheet(w: f32) -> Arc<EditPage> {
        Arc::new(EditPage {
            source: None,
            size: [w, 500.],
            rotation: 0,
            crop: None,
            marks: vec![],
        })
    }

    #[cfg(windows)]
    #[test]
    fn ai_requires_the_confirmed_unmasked_page() {
        let mut session = Session::default();
        let mut page = sheet(350.);
        Arc::make_mut(&mut page).source = Some((0, 2));
        assert!(ai_page_ready(&page, (0, 2)));
        assert!(!ai_page_ready(&page, (0, 1)));
        Arc::make_mut(&mut page).crop = Some([0., 0., 100., 100.]);
        assert!(!ai_page_ready(&page, (0, 2)));
        Arc::make_mut(&mut page).crop = None;
        session.book.pages.push(page);
        session.number_pages();
        assert!(!ai_page_ready(&session.book.pages[0], (0, 2)));
    }

    #[test]
    fn extraction_respects_requested_order_and_rejects_invalid_numbers() {
        assert_eq!(page_range("3, 1-2, 1", 3), Some(vec![2, 0, 1, 0]));
        for invalid in ["", "3-2", "0,1", "2,", "4", "-1", "1-", "1-2-3"] {
            assert!(page_range(invalid, 3).is_none());
        }
    }

    #[test]
    fn undo_restores_page_contents_index_and_clean_state() {
        let mut s = Session::default();
        s.book.pages = vec![sheet(200.), sheet(300.)];
        s.move_to(1);
        assert_eq!(s.book.pages[1].size[0], 200.);
        s.insert(s.book.pages[1].clone());
        s.number_pages();
        assert_eq!(s.book.pages[2].marks.len(), 1);
        s.restore(false);
        assert!(s.book.pages.iter().all(|p| p.marks.is_empty()));
        s.restore(false);
        s.restore(false);
        assert_eq!(s.book.version, s.saved);
        assert_eq!(s.book.current, 0);
        s.restore(true);
        s.remove();
        s.remove();
        assert_eq!(s.book.pages.len(), 1);
        assert_eq!(s.book.pages[0].size[0], 300.);
        assert!(s.redo.is_empty());
    }

    #[test]
    fn editing_a_duplicate_keeps_its_sibling_and_undo_restores_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.pdf");
        pdf_edit::save(&[], &[(*sheet(350.)).clone()], &path).unwrap();
        let import = prepare(vec![path], 0, 3).unwrap();
        let mut session = Session::default();
        session.book.sources = import.sources;
        session.book.pages = import.pages;
        let original = session.book.sources[0].snapshot.clone();
        session.insert(session.book.pages[0].clone());
        let file = pdf_edit::revision(original.path(), |_| Ok(())).unwrap();
        let revised = file.path().to_owned();
        session.revise((0, 1), file);
        assert_eq!(session.book.pages[0].source, Some((0, 1)));
        assert_eq!(session.book.pages[1].source, Some((1, 1)));
        assert!(Arc::ptr_eq(&original, &session.book.sources[0].snapshot));
        session.restore(false);
        assert_eq!(session.book.sources.len(), 1);
        assert_eq!(session.book.pages[1].source, Some((0, 1)));
        session.restore(true);
        assert_eq!(session.book.sources[1].snapshot.path(), revised);
    }

    #[test]
    fn snapshot_survives_source_changes_and_is_removed_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("example.pdf");
        pdf_edit::save(&[], &[(*sheet(350.)).clone()], &path).unwrap();
        let import = prepare(vec![path.clone()], 0, 3).unwrap();
        std::fs::write(&path, b"changed").unwrap();
        let snapshot = import.sources[0].snapshot.path().to_owned();
        assert_eq!(
            pdf_edit::inspect(&snapshot, 0).unwrap()[0].size,
            [350., 500.]
        );
        drop(import);
        assert!(!snapshot.exists());
    }
}
