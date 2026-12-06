//! Drafts stay in memory until Apply. The renderer shows the last committed
//! snapshot. A failed write leaves every draft in this panel for correction.
use crate::theme::{self, FluentIcon};
use eframe::egui::{self, RichText};
use std::collections::BTreeMap;
use the_converter::{
    i18n::tr,
    pdf_forms::{Field, FieldKind},
    pdf_text::TextRun,
    trf,
};

pub(super) enum Items {
    Text(Vec<TextRun>),
    Form(Vec<Field>),
}

pub(super) struct Panel {
    pub source: (usize, u32),
    items: Items,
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

    pub fn is_form(&self) -> bool {
        matches!(self.items, Items::Form(_))
    }

    pub fn targets(&mut self, ui: &mut egui::Ui, view: crate::pdf_canvas::View, page: u32) {
        let Items::Form(fields) = &self.items else {
            return;
        };
        for (idx, field) in fields.iter().enumerate().filter(|(_, f)| !f.read_only) {
            for (n, &(_, bounds)) in field
                .locations
                .iter()
                .enumerate()
                .filter(|(_, (p, _))| *p == page)
            {
                let rect = view.bounds(bounds);
                if !ui.is_rect_visible(rect) {
                    continue;
                }
                let response = ui
                    .interact(
                        rect,
                        ui.id().with(("pdf-widget", idx, n)),
                        egui::Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(&field.name);
                let active = self.active == Some(idx) || response.hovered();
                ui.painter().rect_stroke(
                    rect,
                    2.,
                    egui::Stroke::new(
                        if active { 2.0_f32 } else { 1. },
                        egui::Color32::from_rgba_unmultiplied(
                            0,
                            95,
                            184,
                            if active { 240 } else { 110 },
                        ),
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
            }
        }
    }

    fn original(&self, index: usize) -> &str {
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

    pub fn show(&mut self, ui: &mut egui::Ui, page_number: usize) -> Request {
        let mut request = Request::None;
        let colors = theme::palette(ui.ctx());
        let form = self.is_form();
        let title = if form {
            tr("Compila modulo", "Fill form")
        } else {
            tr("Modifica testo", "Edit text")
        };
        ui.label(theme::heading(title, theme::SUBTITLE));
        if self.values.is_empty() {
            ui.label(if form {
                tr("Nessun campo compilabile. Per scrivere sulla pagina usa Testo.", "No fillable fields. Use Text to write on the page.")
            } else {
                tr("Nessun testo modificabile su questa pagina. Le scansioni e alcuni caratteri codificati richiedono l’OCR o il documento sorgente.", "No editable text on this page. Scans and some encodings require OCR or the original document.")
            });
            if ui.button(tr("Chiudi", "Close")).clicked() {
                return Request::Cancel;
            }
            return request;
        }
        if form {
            ui.weak(tr(
                "Clicca su un campo nell’anteprima o sceglilo qui. L’asterisco indica i campi obbligatori.",
                "Click a field in the preview or choose it here. An asterisk marks required fields.",
            ));
        } else {
            ui.weak(trf!("Pagina {page_number} · Modifica i frammenti nella loro posizione originale. Controlla la spaziatura dopo Applica.","Page {page_number} · Edit fragments in their original position. Check spacing after applying."));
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
                ui.add(egui::TextEdit::singleline(&mut self.replacement).desired_width((ui.available_width()-130.).max(84.))
                    .hint_text(tr("Sostituisci con","Replace with")).char_limit(5000));
                if ui.button(tr("Sostituisci tutti","Replace all")).on_hover_text(tr(
                    "Sostituisce le corrispondenze esatte sulla pagina, distinguendo maiuscole e minuscole.",
                    "Replaces exact, case-sensitive matches on this page."
                )).clicked(){self.replace();}
            });
        }
        let q = self.search.to_lowercase();
        let filtered: Vec<_> = (0..self.values.len())
            .filter(|&i| {
                q.is_empty()
                    || match &self.items {
                        Items::Text(r) => r[i].text.to_lowercase().contains(&q),
                        Items::Form(f) => f[i].name.to_lowercase().contains(&q),
                    }
            })
            .collect();
        let pages = filtered.len().div_ceil(BATCH).max(1);
        self.batch = self.batch.min(pages - 1);
        let count = self.changed().count();
        ui.horizontal(|ui| {
            ui.weak(trf!(
                "{} risultati · {count} modifiche",
                "{} results · {count} changes",
                filtered.len()
            ));
            if pages > 1 {
                if ui
                    .add_enabled(self.batch > 0, egui::Button::new("‹"))
                    .clicked()
                {
                    self.batch -= 1;
                }
                ui.label(format!("{}/{}", self.batch + 1, pages));
                if ui
                    .add_enabled(self.batch + 1 < pages, egui::Button::new("›"))
                    .clicked()
                {
                    self.batch += 1;
                }
            }
        });
        if let Some(error) = &self.error {
            egui::ScrollArea::vertical()
                .id_salt("pdf-edit-error")
                .max_height(64.)
                .show(ui, |ui| {
                    ui.colored_label(colors.error, error);
                });
        }
        let height = (ui.available_height() - 58.).max(95.);
        egui::ScrollArea::vertical()
            .id_salt(("pdf-content-list", self.source, self.batch, form))
            .max_height(height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for &i in filtered.iter().skip(self.batch * BATCH).take(BATCH) {
                    let focus = self.focus == Some(i);
                    let row = ui.push_id(i, |ui| {
                        ui.separator();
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
                                    let run = &runs[i];
                                    let label =
                                        format!("{} · {} · {:.1} pt", i + 1, run.font, run.size);
                                    ui.add(
                                        egui::Label::new(RichText::new(label).small().color(
                                            if changed {
                                                colors.accent
                                            } else {
                                                colors.secondary
                                            },
                                        ))
                                        .truncate(),
                                    )
                                    .on_hover_text(&run.text);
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
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.values[i])
                                        .desired_width(f32::INFINITY)
                                        .char_limit(100_000),
                                );
                            }
                            Items::Form(fields) => {
                                field_input(ui, &fields[i], &mut self.values[i], focus)
                            }
                        }
                    });
                    if focus {
                        row.response.scroll_to_me(Some(egui::Align::Center));
                        self.focus = None;
                    }
                    if form
                        && (row.response.contains_pointer()
                            && ui.input(|i| i.pointer.any_pressed()))
                    {
                        self.active = Some(i);
                    }
                }
            });
        ui.separator();
        let escape = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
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
                let apply = egui::Button::new(
                    RichText::new(tr("Applica", "Apply")).color(colors.accent_text),
                )
                .fill(colors.accent);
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
