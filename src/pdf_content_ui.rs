//! Drafts stay in memory until Apply. The renderer shows the last committed
//! snapshot. A failed write leaves every draft in this panel for correction.
use crate::theme::{self, FluentIcon};
use eframe::egui::{self, RichText};
use std::collections::BTreeMap;
use the_converter::{
    i18n::tr,
    pdf_forms::{Field, FieldKind},
    pdf_ocr::Line,
    pdf_text::TextRun,
    tools::{ToolPaths, executable_available},
    trf,
};

pub(super) enum Items {
    Text(Vec<TextRun>),
    Form(Vec<Field>),
}

pub(super) struct Panel {
    pub source: (usize, u32),
    items: Items,
    pub ocr: Option<Vec<Line>>,
    pub(super) language: &'static str,
    scan_requested: bool,
    pub(super) ai_result: bool,
    values: Vec<String>,
    search: String,
    replacement: String,
    batch: usize,
    focus: Option<usize>,
    active: Option<usize>,
    confirm: bool,
    pub error: Option<String>,
}

#[derive(Default)]
pub(super) enum Request {
    #[default]
    None,
    Page(u32),
    Install {
        poppler: bool,
        tesseract: bool,
    },
    Scan(String),
    #[cfg(windows)]
    AskAi,
    Apply(BTreeMap<usize, String>),
    Cancel,
}

const BATCH: usize = 50;

impl Panel {
    pub fn new(source: (usize, u32), items: Items) -> Self {
        let values = match &items {
            Items::Text(runs) => runs.iter().map(|r| r.text.clone()).collect(),
            Items::Form(fields) => fields.iter().map(|f| f.value.clone()).collect(),
        };
        Self {
            source,
            items,
            ocr: None,
            language: "ita+eng",
            scan_requested: false,
            ai_result: false,
            values,
            search: String::new(),
            replacement: String::new(),
            batch: 0,
            focus: None,
            active: None,
            confirm: false,
            error: None,
        }
    }

    pub fn from_ocr(source: (usize, u32), lines: Vec<Line>) -> Self {
        let mut panel = Self::new(source, Items::Text(Vec::new()));
        panel.values = lines.iter().map(|line| line.text.clone()).collect();
        panel.ocr = Some(lines);
        panel
    }

    pub fn is_form(&self) -> bool {
        matches!(self.items, Items::Form(_))
    }

    pub fn targets(&mut self, ui: &mut egui::Ui, view: crate::pdf_canvas::View, page: u32) {
        let accent = theme::palette(ui.ctx()).accent;
        let mut target = |idx: usize, n: usize, bounds, label: &str| {
            let rect = view.bounds(bounds);
            if !ui.is_rect_visible(rect) {
                return;
            }
            let response = ui
                .interact(
                    rect,
                    ui.id().with(("pdf-widget", idx, n)),
                    egui::Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(label);
            let active = self.active == Some(idx) || response.hovered();
            ui.painter().rect_stroke(
                rect,
                2.,
                egui::Stroke::new(
                    if active { 2.0_f32 } else { 1. },
                    if active {
                        accent
                    } else {
                        accent.gamma_multiply(0.42)
                    },
                ),
                egui::StrokeKind::Inside,
            );
            if response.clicked() {
                self.search.clear();
                self.batch = idx / BATCH;
                self.focus = Some(idx);
                self.active = Some(idx);
                ui.ctx().request_repaint();
            }
        };
        if let Some(lines) = &self.ocr {
            if page == self.source.1 {
                for (idx, line) in lines.iter().enumerate() {
                    target(idx, 0, line.rect, &self.values[idx]);
                }
            }
        } else if let Items::Form(fields) = &self.items {
            for (idx, field) in fields.iter().enumerate().filter(|(_, f)| !f.read_only) {
                for (n, &(p, bounds)) in field.locations.iter().enumerate() {
                    if p == page {
                        target(idx, n, bounds, &field.name);
                    }
                }
            }
        }
    }

    fn original(&self, index: usize) -> &str {
        if let Some(lines) = &self.ocr {
            return &lines[index].text;
        }
        match &self.items {
            Items::Text(runs) => &runs[index].text,
            Items::Form(fields) => &fields[index].value,
        }
    }

    fn changed(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.values.len()).filter(|&i| self.values[i] != self.original(i))
    }

    pub fn dirty(&self) -> bool {
        self.changed().next().is_some()
    }

    fn replace(&mut self) {
        if self.search.is_empty() || self.is_form() {
            return;
        }
        self.scan_requested = false;
        // Validate the whole batch first to avoid partial changes and unbounded expansion.
        let mut total = 0usize;
        let mut matches = Vec::new();
        for (i, value) in self.values.iter().enumerate() {
            let count = value.matches(&self.search).count();
            if count == 0 {
                continue;
            }
            let len = (value.len() - count * self.search.len())
                .saturating_add(count.saturating_mul(self.replacement.len()));
            total = total.saturating_add(len);
            if len > 100_000 || total > 4_000_000 {
                self.error =
                    Some(tr("Sostituzione troppo lunga.", "Replacement is too long.").into());
                return;
            }
            matches.push(i);
        }
        if matches.is_empty() {
            self.error = Some(
                tr(
                    "Nessuna corrispondenza esatta. Controlla le maiuscole.",
                    "No exact matches. Check capitalization.",
                )
                .into(),
            );
            return;
        }
        for i in matches {
            self.values[i] = self.values[i].replace(&self.search, &self.replacement);
        }
        self.error = None;
    }

    fn scan_controls(&mut self, ui: &mut egui::Ui, tools: &ToolPaths, request: &mut Request) {
        let languages = [
            ("ita+eng", tr("Italiano e inglese", "Italian and English")),
            ("ita", tr("Italiano", "Italian")),
            ("eng", tr("Inglese", "English")),
        ];
        ui.label(tr("Lingua per Tesseract", "Tesseract language"));
        egui::ComboBox::from_id_salt("pdf-ocr-language")
            .selected_text(
                languages
                    .iter()
                    .find(|(code, _)| *code == self.language)
                    .map_or(languages[0].1, |(_, label)| *label),
            )
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for (code, label) in languages {
                    if ui
                        .selectable_value(&mut self.language, code, label)
                        .changed()
                    {
                        self.error = None;
                    }
                }
            });
        let poppler = !tools.pdftoppm.as_deref().is_some_and(executable_available);
        let tesseract = !tools.tesseract.as_deref().is_some_and(executable_available);
        let (icon, label) = match (poppler, tesseract) {
            (true, true) => (
                FluentIcon::Download,
                tr(
                    "Installa Poppler e Tesseract",
                    "Install Poppler and Tesseract",
                ),
            ),
            (true, false) => (
                FluentIcon::Download,
                tr("Installa Poppler", "Install Poppler"),
            ),
            (false, true) => (
                FluentIcon::Download,
                tr("Installa Tesseract OCR", "Install Tesseract OCR"),
            ),
            (false, false) => (
                FluentIcon::Document,
                tr("Scansiona in locale", "Scan locally"),
            ),
        };
        if poppler || tesseract {
            ui.weak(tr(
                "Installa i componenti mancanti per scansionare la pagina sul tuo computer.",
                "Install the missing tools to scan this page on your computer.",
            ));
        }
        let action = theme::primary_button(ui.ctx(), icon, label)
            .min_size(egui::vec2(ui.available_width(), 32.));
        if ui.add(action).clicked() {
            self.error = None;
            *request = if poppler || tesseract {
                Request::Install { poppler, tesseract }
            } else {
                self.scan_requested = true;
                Request::Scan(self.language.to_owned())
            };
        }
        if !poppler && !tesseract && self.scan_requested && self.error.is_some() {
            ui.weak(tr(
                "Se mancano i dati della lingua, scegli un’altra lingua o reinstalla Tesseract.",
                "If language data is missing, choose another language or reinstall Tesseract.",
            ));
            if ui
                .button(tr("Reinstalla Tesseract OCR", "Reinstall Tesseract OCR"))
                .clicked()
            {
                *request = Request::Install {
                    poppler: false,
                    tesseract: true,
                };
            }
        }
        #[cfg(windows)]
        if !poppler {
            ui.separator();
            ui.weak(tr(
                "In alternativa, puoi inviare questa pagina a OpenAI con la tua chiave API.",
                "You can also send this page to OpenAI with your API key.",
            ));
            if ui
                .add_sized(
                    [ui.available_width(), 32.],
                    egui::Button::new(tr("Scansiona con AI…", "Scan with AI…")),
                )
                .clicked()
            {
                self.scan_requested = false;
                self.error = None;
                *request = Request::AskAi;
            }
        }
    }

    fn search_controls(&mut self, ui: &mut egui::Ui) {
        let form = self.is_form();
        let title = if form {
            tr("Campi del modulo", "Form fields")
        } else if self.ai_result {
            tr("Testo riconosciuto con AI", "AI-recognized text")
        } else if self.ocr.is_some() {
            tr("Testo riconosciuto", "Recognized text")
        } else {
            tr("Testo della pagina", "Page text")
        };
        theme::setting_card(ui, title, |ui| {
            if form {
                ui.weak(tr(
                    "Seleziona un campo nella pagina o nell’elenco. L’asterisco indica i campi obbligatori.",
                    "Choose a field on the page or in the list. An asterisk marks required fields.",
                ));
            } else if self.ocr.is_some() {
                if self.ai_result {
                    ui.label(tr(
                        "L’AI può sbagliare. Verifica il testo e i riquadri prima di applicare le modifiche.",
                        "AI can make mistakes. Check the text and boxes before applying edits.",
                    ));
                }
                ui.weak(tr(
                    "Seleziona una riga nella pagina. Solo le righe corrette avranno uno sfondo bianco. L’originale resta nel PDF sotto la correzione.",
                    "Select a line on the page. Only corrected lines get a white background. The original remains in the PDF underneath.",
                ));
                let copy = theme::button_text(
                    FluentIcon::Copy,
                    tr("Copia tutto il testo", "Copy all text"),
                    theme::palette(ui.ctx()).text,
                );
                if ui.button(copy).clicked() {
                    ui.ctx().copy_text(self.values.join("\n"));
                }
            } else {
                ui.weak(tr(
                    "Il testo mantiene la sua posizione. Controlla la spaziatura dopo aver applicato le modifiche.",
                    "Text keeps its original position. Check spacing after applying your changes.",
                ));
            }
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.search)
                        .desired_width(f32::INFINITY)
                        .hint_text(if form {
                            tr("Cerca un campo", "Find a field")
                        } else {
                            tr("Cerca nel testo originale", "Find in original text")
                        })
                        .char_limit(500),
                )
                .changed()
            {
                self.batch = 0;
                self.error = None;
            }
            if !form && !self.search.is_empty() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.;
                    ui.add(egui::TextEdit::singleline(&mut self.replacement)
                        .desired_width((ui.available_width() - 150.).max(70.))
                        .hint_text(tr("Sostituisci con","Replace with")).char_limit(5000));
                    if ui.button(tr("Sostituisci tutti","Replace all")).on_hover_text(tr(
                        "Sostituisce le corrispondenze esatte sulla pagina, distinguendo maiuscole e minuscole.",
                        "Replaces exact, case-sensitive matches on this page."
                    )).clicked() { self.replace(); }
                });
            }
        });
    }

    pub fn show(&mut self, ui: &mut egui::Ui, page_number: usize, tools: &ToolPaths) -> Request {
        let mut request = Request::None;
        let colors = theme::palette(ui.ctx());
        let form = self.is_form();
        let title = if form {
            tr("Compila modulo", "Fill form")
        } else {
            tr("Modifica testo", "Edit text")
        };
        ui.horizontal(|ui| {
            ui.label(theme::heading(title, theme::SUBTITLE));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.weak(trf!("Pagina {page_number}", "Page {page_number}"));
            });
        });
        let escape = ui.memory(|m| m.allows_interaction(ui.layer_id()))
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if let Some(error) = &self.error {
            egui::ScrollArea::vertical()
                .id_salt("pdf-edit-error")
                .max_height(64.)
                .show(ui, |ui| {
                    ui.colored_label(colors.error, error);
                });
        }
        if self.values.is_empty() {
            egui::ScrollArea::vertical()
                .id_salt("pdf-empty-content")
                .max_height((ui.available_height() - 46.).max(90.))
                .show(ui, |ui| {
                    if form {
                        theme::setting_card(ui, tr("Campi del modulo", "Form fields"), |ui| {
                            ui.label(tr(
                                "Nessun campo compilabile. Per scrivere sulla pagina scegli Aggiungi elemento e poi Testo.",
                                "No fillable fields. To write on this page, choose Add element, then Text.",
                            ));
                        });
                    } else {
                        theme::setting_card(ui, tr("Riconoscimento testo (OCR)", "Text recognition (OCR)"), |ui| {
                            ui.label(tr(
                                "Questa pagina non contiene testo modificabile direttamente. Usa l’OCR per riconoscere le righe, copiarle o correggerle.",
                                "This page has no directly editable text. Use OCR to recognize, copy or correct lines.",
                            ));
                            self.scan_controls(ui, tools, &mut request);
                        });
                    }
                });
            if ui
                .add_sized(
                    [ui.available_width(), 32.],
                    egui::Button::new(tr("Chiudi", "Close")),
                )
                .clicked()
                || escape
            {
                return Request::Cancel;
            }
            return request;
        }
        self.search_controls(ui);
        let q = self.search.to_lowercase();
        let filtered: Vec<_> = (0..self.values.len())
            .filter(|&i| {
                q.is_empty()
                    || match &self.items {
                        Items::Text(_) => self.original(i).to_lowercase().contains(&q),
                        Items::Form(f) => f[i].name.to_lowercase().contains(&q),
                    }
            })
            .collect();
        let pages = filtered.len().div_ceil(BATCH).max(1);
        self.batch = self.batch.min(pages - 1);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.;
            if filtered.len() == 1 {
                ui.weak(tr("1 risultato", "1 result"));
            } else {
                ui.weak(trf!("{} risultati", "{} results", filtered.len()));
            }
            if pages > 1 {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(self.batch + 1 < pages, egui::Button::new("›"))
                        .on_hover_text(tr("Risultati successivi", "Next results"))
                        .clicked()
                    {
                        self.batch += 1;
                    }
                    ui.label(format!("{}/{}", self.batch + 1, pages));
                    if ui
                        .add_enabled(self.batch > 0, egui::Button::new("‹"))
                        .on_hover_text(tr("Risultati precedenti", "Previous results"))
                        .clicked()
                    {
                        self.batch -= 1;
                    }
                });
            }
        });
        let height = (ui.available_height() - 54.).max(60.);
        egui::ScrollArea::vertical()
            .id_salt((
                "pdf-content-list",
                self.source,
                self.batch,
                form,
                self.ocr.is_some(),
            ))
            .max_height(height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if !form {
                    // Preserve row positions when the first keystroke creates a draft.
                    ui.add_enabled_ui(!self.dirty(), |ui| {
                        theme::options_frame(ui, |ui| {
                            egui::CollapsingHeader::new(theme::heading(
                                tr("Riconoscimento testo (OCR)", "Text recognition (OCR)"),
                                theme::BODY,
                            ))
                            .id_salt(("pdf-ocr-controls", self.source, self.ocr.is_some()))
                            .show(ui, |ui| self.scan_controls(ui, tools, &mut request));
                        });
                    })
                    .response
                    .on_disabled_hover_text(tr(
                        "Applica o annulla le modifiche prima di avviare l’OCR.",
                        "Apply or cancel your changes before starting OCR.",
                    ));
                }
                for &i in filtered.iter().skip(self.batch * BATCH).take(BATCH) {
                    let focus = self.focus == Some(i);
                    let row = ui.push_id(i, |ui| {
                        theme::options_frame(ui, |ui| {
                            let changed = self.values[i] != self.original(i);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.;
                                if changed
                                    && ui
                                        .small_button(theme::icon(FluentIcon::Refresh, 12.))
                                        .on_hover_text(tr("Ripristina", "Reset"))
                                        .clicked()
                                {
                                    self.values[i] = self.original(i).to_owned();
                                }
                                match &self.items {
                                    Items::Text(runs) => {
                                        let label = if self.ocr.is_some() {
                                            trf!("Riga {}", "Line {}", i + 1)
                                        } else {
                                            let run = &runs[i];
                                            format!("{} · {} · {:.1} pt", i + 1, run.font, run.size)
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                theme::heading(label, theme::BODY).color(
                                                    if changed || self.active == Some(i) {
                                                        colors.accent
                                                    } else {
                                                        colors.text
                                                    },
                                                ),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(self.original(i));
                                    }
                                    Items::Form(fields) => {
                                        let f = &fields[i];
                                        if let Some(&p) = f.pages.first()
                                            && ui.small_button(trf!("Pag. {p}", "P. {p}")).clicked()
                                        {
                                            request = Request::Page(p);
                                        }
                                        let label = if f.required {
                                            format!("{} *", f.name)
                                        } else {
                                            f.name.clone()
                                        };
                                        ui.add(
                                            egui::Label::new(RichText::new(label).strong().color(
                                                if changed || self.active == Some(i) {
                                                    colors.accent
                                                } else {
                                                    colors.text
                                                },
                                            ))
                                            .truncate(),
                                        )
                                        .on_hover_text(&f.name);
                                    }
                                }
                            });
                            match &self.items {
                                Items::Text(_) => {
                                    let response = ui.add(
                                        egui::TextEdit::singleline(&mut self.values[i])
                                            .id_salt("pdf-line")
                                            .desired_width(f32::INFINITY)
                                            .char_limit(100_000),
                                    );
                                    if focus {
                                        response.request_focus();
                                    }
                                    if response.has_focus() {
                                        self.active = Some(i);
                                    }
                                }
                                Items::Form(fields) => {
                                    field_input(ui, &fields[i], &mut self.values[i], focus)
                                }
                            }
                        });
                    });
                    if focus {
                        row.response.scroll_to_me(Some(egui::Align::Center));
                        self.focus = None;
                    }
                    if (form || self.ocr.is_some())
                        && (row.response.contains_pointer()
                            && ui.input(|i| i.pointer.any_pressed()))
                    {
                        self.active = Some(i);
                    }
                }
            });
        ui.separator();
        let count = self.changed().count();
        if self.confirm {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button(tr("Scarta modifiche", "Discard changes"))
                    .clicked()
                {
                    request = Request::Cancel;
                }
                if ui.button(tr("Continua", "Keep editing")).clicked() || escape {
                    self.confirm = false;
                }
            });
        } else {
            ui.horizontal(|ui| {
                let label = if count > 0 {
                    trf!("Applica ({count})", "Apply ({count})")
                } else {
                    tr("Applica", "Apply").into()
                };
                let apply = theme::primary_button(ui.ctx(), FluentIcon::Check, &label);
                if ui.add_enabled(count > 0, apply).clicked() {
                    request = Request::Apply(
                        self.changed()
                            .map(|i| (i, self.values[i].clone()))
                            .collect(),
                    );
                }
                if ui.button(tr("Annulla", "Cancel")).clicked() || escape {
                    if count == 0 {
                        request = Request::Cancel;
                    } else {
                        self.confirm = true;
                    }
                }
            });
        }
        request
    }
}

fn field_input(ui: &mut egui::Ui, field: &Field, value: &mut String, focus: bool) {
    if matches!(field.kind, FieldKind::Unsupported) {
        ui.weak(tr(
            "Campo non supportato · invariato",
            "Unsupported field · unchanged",
        ));
        return;
    }
    ui.add_enabled_ui(!field.read_only, |ui| match &field.kind {
        FieldKind::Text { multiline, max_len } => {
            let edit = if *multiline {
                egui::TextEdit::multiline(value).desired_rows(3)
            } else {
                egui::TextEdit::singleline(value)
            };
            let response = ui.add(
                edit.char_limit(max_len.unwrap_or(100_000).min(100_000))
                    .desired_width(f32::INFINITY),
            );
            if focus {
                response.request_focus();
            }
        }
        FieldKind::Check { on } => {
            let mut checked = value == on;
            if ui
                .checkbox(&mut checked, tr("Selezionato", "Checked"))
                .changed()
            {
                *value = if checked { on.clone() } else { "Off".into() };
            }
        }
        FieldKind::Radio(options) => {
            ui.horizontal_wrapped(|ui| {
                for (export, label) in options {
                    ui.radio_value(value, export.clone(), label);
                }
            });
        }
        FieldKind::Choice { options, editable } => {
            let label = options
                .iter()
                .find(|(k, _)| k == value)
                .map(|(_, label)| label.as_str())
                .unwrap_or(value.as_str());
            egui::ComboBox::from_id_salt("pdf-choice")
                .selected_text(label)
                .truncate()
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    for (export, label) in options {
                        ui.selectable_value(value, export.clone(), label);
                    }
                });
            if *editable {
                ui.add(
                    egui::TextEdit::singleline(value)
                        .desired_width(f32::INFINITY)
                        .char_limit(100_000),
                );
            }
        }
        FieldKind::Unsupported => {}
    });
    if field.read_only {
        ui.weak(tr("Sola lettura", "Read only"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ocr_drafts_preserve_source_coordinates_and_original_text() {
        let lines = vec![
            Line {
                text: "Uno".into(),
                rect: [1., 12., 40., 10.],
            },
            Line {
                text: "Due Due".into(),
                rect: [1., 32., 80., 10.],
            },
        ];
        let mut panel = Panel::from_ocr((2, 3), lines.clone());
        assert!(!panel.is_form());
        assert!(!panel.dirty());
        panel.search = "Due".into();
        panel.replacement = "Tre".into();
        panel.replace();
        assert_eq!(panel.changed().collect::<Vec<_>>(), [1]);
        assert_eq!(panel.original(1), "Due Due");
        assert_eq!(panel.values.join("\n"), "Uno\nTre Tre");
        assert_eq!(panel.ocr.as_ref(), Some(&lines));
        panel.values[1] = panel.original(1).to_owned();
        assert!(!panel.dirty());
    }

    #[test]
    fn replacement_uses_stable_indices_and_originals() {
        let items = Items::Text(
            ["Ciao Ciao", "ciao", "Ciao"]
                .iter()
                .map(|text| TextRun {
                    text: text.to_string(),
                    font: "Helvetica".into(),
                    size: 12.,
                })
                .collect(),
        );
        let mut panel = Panel::new((0, 1), items);
        panel.search = "Ciao".into();
        panel.replacement = "Salve".into();
        panel.replace();
        assert_eq!(panel.changed().collect::<Vec<_>>(), vec![0, 2]);
        assert_eq!(panel.values, ["Salve Salve", "ciao", "Salve"]);
        assert_eq!(panel.original(0), "Ciao Ciao");
    }
}
