//! AcroForm field values and widget appearances. Never flatten the document or
//! execute form actions. The caller works on a private, unsigned PDF snapshot.
use crate::{i18n::tr, page_layout};
use anyhow::{Context, Result, bail, ensure};
use lopdf::{
    Dictionary, Document, Object, ObjectId, Stream, decode_text_string, dictionary, text_string,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

const MAX_FIELDS: usize = 50_000;
const MAX_TEXT: usize = 100_000;

#[derive(Debug, Clone)]
pub struct Field {
    pub name: String,
    pub value: String,
    pub pages: Vec<u32>,
    /// One-based source page and visible [left, top, width, height] for each widget.
    pub locations: Vec<(u32, [f32; 4])>,
    pub read_only: bool,
    pub required: bool,
    pub kind: FieldKind,
}

#[derive(Debug, Clone)]
pub enum FieldKind {
    Text {
        multiline: bool,
        max_len: Option<usize>,
    },
    Check {
        on: String,
    },
    Radio(Vec<(String, String)>),
    Choice {
        options: Vec<(String, String)>,
        editable: bool,
    },
    Unsupported,
}

pub fn inspect(doc: &Document) -> Result<Vec<Field>> {
    Ok(read(doc)?.into_iter().map(|entry| entry.field).collect())
}

pub fn apply(doc: &mut Document, changes: &BTreeMap<usize, String>) -> Result<()> {
    update(doc, changes)
}

struct Entry {
    field: Field,
    id: ObjectId,
    widgets: Vec<ObjectId>,
    flags: i64,
    align: i64,
    orphan: bool,
    style: Style,
}

fn malformed() -> &'static str {
    tr(
        "Il modulo contiene campi ambigui o collegamenti non validi.",
        "The form contains ambiguous fields or invalid links.",
    )
}
fn invalid() -> &'static str {
    tr(
        "Valore non consentito dal campo.",
        "This value is not allowed for the field.",
    )
}
fn text(obj: &Object) -> Result<String> {
    let value = match obj {
        Object::Name(bytes) => std::str::from_utf8(bytes)?.to_owned(),
        Object::Null => String::new(),
        // lopdf drops CR/LF control codes from PDFDocEncoding. Preserve
        // line endings in both ASCII and mixed single-byte form values.
        Object::String(bytes, _)
            if !bytes.starts_with(&[0xfe, 0xff])
                && !bytes.starts_with(&[0xef, 0xbb, 0xbf])
                && bytes.iter().any(|b| matches!(b, b'\r' | b'\n')) =>
        {
            let mut value = String::new();
            for line in bytes.split_inclusive(|b| matches!(b, b'\r' | b'\n')) {
                let ending = line.last().copied().filter(|b| matches!(b, b'\r' | b'\n'));
                let body = &line[..line.len() - usize::from(ending.is_some())];
                value.push_str(&decode_text_string(&Object::string_literal(body))?);
                if let Some(b) = ending {
                    value.push(char::from(b));
                }
            }
            value
        }
        _ => decode_text_string(obj)?,
    };
    Ok(value
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n"))
}

fn is_widget(dict: &Dictionary) -> bool {
    dict.get(b"Subtype")
        .and_then(Object::as_name)
        .is_ok_and(|name| name == b"Widget")
}

fn integer(dict: &Dictionary, key: &[u8], doc: &Document) -> i64 {
    dict.get_deref(key, doc)
        .and_then(Object::as_i64)
        .unwrap_or(0)
}

fn options(doc: &Document, attrs: &Dictionary) -> Result<Vec<(String, String)>> {
    let mut items = Vec::new();
    if let Ok(opt) = attrs.get_deref(b"Opt", doc) {
        for item in opt.as_array()? {
            ensure!(items.len() < MAX_FIELDS, malformed());
            let item = doc.dereference(item)?.1;
            if let Object::Array(pair) = item {
                ensure!(pair.len() == 2, malformed());
                items.push((
                    text(doc.dereference(&pair[0])?.1)?,
                    text(doc.dereference(&pair[1])?.1)?,
                ));
            } else {
                let value = text(item)?;
                items.push((value.clone(), value));
            }
        }
    }
    Ok(items)
}
fn states<'a>(doc: &'a Document, widget: &'a Dictionary) -> Option<&'a Dictionary> {
    widget
        .get_deref(b"AP", doc)
        .ok()?
        .as_dict()
        .ok()?
        .get_deref(b"N", doc)
        .ok()?
        .as_dict()
        .ok()
}

fn button_kind(
    doc: &Document,
    widgets: &[ObjectId],
    flags: i64,
    attrs: &Dictionary,
) -> Result<FieldKind> {
    let radio = flags & (1 << 15) != 0;
    let labels = options(doc, attrs)?;
    let mut values = vec![];
    for (idx, &id) in widgets.iter().enumerate() {
        let widget = doc.get_dictionary(id)?;
        let Some(appearances) = states(doc, widget) else {
            return Ok(FieldKind::Unsupported);
        };
        let mut names = appearances
            .iter()
            .filter(|(name, _)| name.as_slice() != b"Off");
        let Some((name, _)) = names.next() else {
            return Ok(FieldKind::Unsupported);
        };
        if !appearances.has(b"Off") || names.next().is_some() {
            return Ok(FieldKind::Unsupported);
        }
        let Ok(on) = std::str::from_utf8(name) else {
            return Ok(FieldKind::Unsupported);
        };
        if !values.iter().any(|(v, _)| v == on) {
            let label = labels.get(idx).map_or(on, |(_, display)| display);
            values.push((on.to_string(), label.to_string()));
        }
    }
    Ok(if radio && !values.is_empty() {
        FieldKind::Radio(values)
    } else if values.len() == 1 {
        FieldKind::Check {
            on: values.remove(0).0,
        }
    } else {
        FieldKind::Unsupported
    })
}

fn kind(doc: &Document, attrs: &Dictionary, flags: i64, widgets: &[ObjectId]) -> Result<FieldKind> {
    // Password, file picker, rich text, push buttons, multi-select lists and
    // certificate fields are preserved without exposing their sensitive values.
    Ok(
        match attrs.get_deref(b"FT", doc).and_then(Object::as_name) {
            Ok(b"Tx") if flags & ((1 << 13) | (1 << 20) | (1 << 25)) == 0 => {
                let max_len = usize::try_from(integer(attrs, b"MaxLen", doc))
                    .ok()
                    .filter(|n| *n > 0);
                FieldKind::Text {
                    multiline: flags & (1 << 12) != 0,
                    max_len,
                }
            }
            Ok(b"Btn") if flags & (1 << 16) == 0 => button_kind(doc, widgets, flags, attrs)?,
            Ok(b"Ch") if flags & (1 << 21) == 0 => FieldKind::Choice {
                options: options(doc, attrs)?,
                editable: flags & (1 << 18) != 0,
            },
            _ => FieldKind::Unsupported,
        },
    )
}

struct Tree<'a> {
    doc: &'a Document,
    pages: BTreeMap<ObjectId, (u32, Option<[f32; 4]>)>,
    seen: BTreeSet<ObjectId>,
    names: BTreeSet<String>,
    entries: Vec<Entry>,
}
impl Tree<'_> {
    fn walk(
        &mut self,
        id: ObjectId,
        parent: Option<ObjectId>,
        prefix: &str,
        inherited: &Dictionary,
        depth: usize,
    ) -> Result<()> {
        ensure!(
            depth < 64 && self.seen.len() < MAX_FIELDS && self.seen.insert(id),
            malformed()
        );
        let doc = self.doc;
        let node = doc.get_dictionary(id)?;
        if let Ok(link) = node.get(b"Parent") {
            ensure!(Some(link.as_reference()?) == parent, malformed());
        }
        let mut attrs = inherited.clone();
        for key in [
            b"FT".as_slice(),
            b"Ff",
            b"Q",
            b"MaxLen",
            b"Opt",
            b"V",
            b"DA",
        ] {
            if let Ok(value) = node.get(key) {
                attrs.set(key, value.clone());
            }
        }
        let part = node
            .get_deref(b"T", doc)
            .ok()
            .map(text)
            .transpose()?
            .unwrap_or_default();
        let full = if prefix.is_empty() {
            part
        } else if part.is_empty() {
            prefix.into()
        } else {
            format!("{prefix}.{part}")
        };
        ensure!(full.len() <= 4096, malformed());
        let mut widgets = Vec::new();
        let mut children = Vec::new();
        if is_widget(node) {
            widgets.push(id);
        }
        if let Ok(kids) = node.get_deref(b"Kids", doc) {
            for kid in kids.as_array()? {
                let kid = kid.as_reference()?;
                let child = doc.get_dictionary(kid)?;
                if is_widget(child) && !child.has(b"T") {
                    ensure!(
                        self.seen.len() < MAX_FIELDS && self.seen.insert(kid),
                        malformed()
                    );
                    ensure!(
                        child.get(b"Parent").and_then(Object::as_reference).ok() == Some(id),
                        malformed()
                    );
                    widgets.push(kid);
                } else {
                    children.push(kid);
                }
            }
        }
        if !children.is_empty() {
            ensure!(widgets.is_empty(), malformed());
            for kid in children {
                self.walk(kid, Some(id), &full, &attrs, depth + 1)?;
            }
            return Ok(());
        }
        let flags = if attrs.has(b"Ff") {
            attrs.get_deref(b"Ff", doc)?.as_i64()?
        } else {
            0
        };
        let kind = kind(doc, &attrs, flags, &widgets)?;
        let mut pages = BTreeSet::new();
        let mut locations = Vec::new();
        for &wid in &widgets {
            if let Some(&(page, bounds)) = self.pages.get(&wid) {
                pages.insert(page);
                if let Some(rect) = bounds {
                    locations.push((page, rect));
                }
            }
        }
        let editable =
            widgets.iter().all(|wid| self.pages.contains_key(wid)) && !widgets.is_empty();
        let read_only = flags & 1 != 0 || matches!(kind, FieldKind::Unsupported) || !editable;
        let value = if matches!(kind, FieldKind::Unsupported) {
            String::new()
        } else if let Ok(v) = attrs.get_deref(b"V", doc) {
            text(v)?
        } else if matches!(kind, FieldKind::Check { .. } | FieldKind::Radio(_)) {
            widgets
                .iter()
                .filter_map(|&wid| {
                    doc.get_dictionary(wid)
                        .ok()?
                        .get_deref(b"AS", doc)
                        .ok()?
                        .as_name()
                        .ok()
                })
                .find(|n| *n != b"Off")
                .map_or("Off".into(), |n| String::from_utf8_lossy(n).into_owned())
        } else {
            String::new()
        };
        let name = if full.is_empty() {
            format!("#{}", id.0)
        } else {
            full
        };
        ensure!(self.names.insert(name.clone()), malformed());
        self.entries.push(Entry {
            id,
            widgets,
            flags,
            align: integer(&attrs, b"Q", doc),
            orphan: false,
            style: style(doc, &attrs),
            field: Field {
                name,
                value,
                pages: pages.into_iter().collect(),
                locations,
                read_only,
                required: flags & 2 != 0,
                kind,
            },
        });
        Ok(())
    }
}

fn read(doc: &Document) -> Result<Vec<Entry>> {
    let form = doc.catalog()?.get_deref(b"AcroForm", doc)?.as_dict()?;
    ensure!(
        !form.has(b"XFA"),
        tr(
            "Moduli dinamici XFA non supportati.",
            "Dynamic XFA forms are unsupported."
        )
    );
    let mut tree = Tree {
        doc,
        pages: BTreeMap::new(),
        seen: BTreeSet::new(),
        names: BTreeSet::new(),
        entries: Vec::new(),
    };
    for (index, (_, page)) in crate::pdf_ops::pages(doc)?.into_iter().enumerate() {
        let number = index as u32 + 1;
        if let Ok(annots) = page.get_deref(b"Annots", doc) {
            for annot in annots.as_array()? {
                let (id, object) = doc.dereference(annot)?;
                if let Ok(widget) = object.as_dict()
                    && is_widget(widget)
                {
                    let bounds = crate::pdf_edit::widget_bounds(doc, &page, widget);
                    ensure!(
                        tree.pages
                            .insert(id.context(malformed())?, (number, bounds))
                            .is_none(),
                        malformed()
                    );
                }
            }
        }
    }
    for field in form.get_deref(b"Fields", doc)?.as_array()? {
        tree.walk(field.as_reference()?, None, "", &Dictionary::new(), 0)?;
    }
    // Repair only unambiguous standalone widgets missing from /Fields. A
    // same-named canonical field or an unresolved parent is never guessed.
    let orphans: Vec<_> = tree
        .pages
        .keys()
        .filter(|id| !tree.seen.contains(id))
        .copied()
        .collect();
    for id in orphans {
        let widget = doc.get_dictionary(id)?;
        ensure!(
            !widget.has(b"Parent") && widget.has(b"T") && widget.has(b"FT") && !widget.has(b"Kids"),
            malformed()
        );
        tree.walk(id, None, "", &Dictionary::new(), 0)?;
        tree.entries.last_mut().context(malformed())?.orphan = true;
    }
    Ok(tree.entries)
}

fn validate(entry: &Entry, value: &str) -> Result<()> {
    ensure!(
        !entry.field.read_only,
        tr(
            "Questo campo è di sola lettura.",
            "This field is read-only."
        )
    );
    ensure!(
        value.len() <= MAX_TEXT && !value.chars().any(|c| c.is_control() && c != '\n'),
        invalid()
    );
    match &entry.field.kind {
        FieldKind::Text { multiline, max_len } => {
            ensure!(*multiline || !value.contains('\n'), invalid());
            if let Some(max) = max_len {
                ensure!(
                    value.chars().count() <= *max,
                    crate::trf!(
                        "Il campo accetta al massimo {max} caratteri.",
                        "This field accepts at most {max} characters."
                    )
                );
            }
        }
        FieldKind::Check { on } => ensure!(value == "Off" || value == on, invalid()),
        FieldKind::Radio(options) => ensure!(
            options.iter().any(|(v, _)| v == value)
                || (value == "Off" && entry.flags & (1 << 14) == 0),
            invalid()
        ),
        FieldKind::Choice { options, editable } => ensure!(
            (*editable || options.iter().any(|(v, _)| v == value))
                && !display(entry, value).contains('\n'),
            invalid()
        ),
        FieldKind::Unsupported => bail!(invalid()),
    }
    Ok(())
}

fn display<'a>(entry: &'a Entry, value: &'a str) -> &'a str {
    match &entry.field.kind {
        FieldKind::Choice { options, .. } => options
            .iter()
            .find(|(v, _)| v == value)
            .map_or(value, |(_, label)| label),
        FieldKind::Text { .. } => value,
        _ => "",
    }
}

// Only copy validated numbers from /DA and /MK, never executable PDF syntax.
fn color(numbers: &[Object], stroke: bool) -> Option<String> {
    let op = match numbers.len() {
        1 => "g",
        3 => "rg",
        4 => "k",
        _ => return None,
    };
    let mut result = String::new();
    for n in numbers {
        let n = n.as_float().ok()?;
        if !n.is_finite() {
            return None;
        }
        write!(result, "{} ", n.clamp(0., 1.)).ok()?;
    }
    result.push_str(if stroke {
        match op {
            "g" => "G",
            "rg" => "RG",
            _ => "K",
        }
    } else {
        op
    });
    Some(result)
}
struct Style {
    size: f32,
    color: String,
}
fn style(doc: &Document, attrs: &Dictionary) -> Style {
    let mut result = Style {
        size: 12.,
        color: "0 g".into(),
    };
    let default = doc
        .catalog()
        .and_then(|c| c.get_deref(b"AcroForm", doc))
        .and_then(Object::as_dict);
    if let Ok(bytes) = attrs
        .get_deref(b"DA", doc)
        .or_else(|_| default?.get_deref(b"DA", doc))
        .and_then(Object::as_str)
        && bytes.len() <= 4096
        && let Ok(content) = lopdf::content::Content::decode(bytes)
    {
        for op in content.operations {
            match op.operator.as_str() {
                "Tf" => {
                    if let Some(size) = op.operands.last().and_then(|o| o.as_float().ok())
                        && size.is_finite()
                        && size > 0.
                    {
                        result.size = size.min(240.);
                    }
                }
                "g" | "rg" | "k" => {
                    if let Some(c) = color(&op.operands, false) {
                        result.color = c;
                    }
                }
                _ => {}
            }
        }
    }
    result
}

fn appearance_box(doc: &Document, widget: &Dictionary) -> Result<(f32, f32, Vec<Object>)> {
    let rect = widget.get_deref(b"Rect", doc)?.as_array()?;
    ensure!(rect.len() == 4, malformed());
    let v = |i: usize| doc.dereference(&rect[i])?.1.as_float();
    let w = (v(2)? - v(0)?).abs();
    let h = (v(3)? - v(1)?).abs();
    ensure!(
        [w, h].iter().all(|x| (0.01..=1_000_000.).contains(x)),
        malformed()
    );
    let rotation = widget
        .get_deref(b"MK", doc)
        .and_then(Object::as_dict)
        .map_or(0, |mk| integer(mk, b"R", doc))
        .rem_euclid(360);
    let (width, height, matrix) = match rotation {
        0 => (w, h, [1., 0., 0., 1., 0., 0.]),
        90 => (h, w, [0., 1., -1., 0., w, 0.]),
        180 => (w, h, [-1., 0., 0., -1., w, h]),
        270 => (h, w, [0., -1., 1., 0., 0., h]),
        _ => bail!(malformed()),
    };
    Ok((
        width,
        height,
        matrix.into_iter().map(Object::Real).collect(),
    ))
}

fn background(doc: &Document, widget: &Dictionary, w: f32, h: f32, s: &mut String) -> Result<f32> {
    let border = widget
        .get_deref(b"BS", doc)
        .and_then(Object::as_dict)
        .and_then(|bs| bs.get_deref(b"W", doc))
        .and_then(Object::as_float)
        .unwrap_or_else(|_| {
            widget
                .get_deref(b"Border", doc)
                .ok()
                .and_then(|o| o.as_array().ok())
                .and_then(|a| a.get(2))
                .and_then(|v| v.as_float().ok())
                .unwrap_or(1.)
        })
        .max(0.)
        .min(w.min(h) / 4.);
    if let Ok(mk) = widget.get_deref(b"MK", doc).and_then(Object::as_dict) {
        let paint =
            |key: &[u8], stroke| color(mk.get_deref(key, doc).ok()?.as_array().ok()?, stroke);
        if let Some(bg) = paint(b"BG", false) {
            writeln!(s, "{bg} 0 0 {w} {h} re f")?;
        }
        if border > 0.
            && let Some(bc) = paint(b"BC", true)
        {
            let d = border * 0.5;
            writeln!(
                s,
                "{bc} {border} w {d} {d} {} {} re S",
                w - border,
                h - border
            )?;
        }
    }
    Ok((border + 2.).min(w.min(h) * 0.2))
}

fn wrap_lines<'a>(text: &'a str, metrics: &ttf_parser::Face<'_>, max_width: f32) -> Vec<&'a str> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut start = 0;
        let mut width = 0.;
        let mut last_break = None;
        for (offset, ch) in paragraph.char_indices() {
            let advance = metrics
                .glyph_index(ch)
                .and_then(|id| metrics.glyph_hor_advance(id))
                .map_or(0., |width| {
                    f32::from(width) / f32::from(metrics.units_per_em())
                });
            if offset > start && width + advance > max_width {
                if let Some((pos, measured)) = last_break.take() {
                    lines.push(&paragraph[start..pos]);
                    start = pos;
                    width -= measured;
                }
                if offset > start && width + advance > max_width {
                    lines.push(&paragraph[start..offset]);
                    start = offset;
                    width = 0.;
                }
            }
            width += advance;
            if ch.is_whitespace() {
                last_break = Some((offset + ch.len_utf8(), width));
            }
        }
        lines.push(&paragraph[start..]);
    }
    lines
}

fn appearance(
    doc: &Document,
    widget: &Dictionary,
    entry: &Entry,
    label: &str,
    font: Option<&page_layout::OverlayFont>,
) -> Result<Stream> {
    let (w, h, matrix) = appearance_box(doc, widget)?;
    let mut s = String::from("q\n");
    let pad = background(doc, widget, w, h, &mut s)?;
    let mut resources = Dictionary::new();
    if let Some((font, cids)) = font
        && !label.is_empty()
    {
        resources.set("Font", dictionary! {"CHFill"=>*font});
        let width = w - 2. * pad;
        let height = h - 2. * pad;
        let multi = matches!(
            entry.field.kind,
            FieldKind::Text {
                multiline: true,
                ..
            }
        );
        let mut size = entry.style.size.min(height / 1.2);
        let face = ttf_parser::Face::parse(page_layout::font_bytes()?, 0)
            .map_err(|_| anyhow::anyhow!(malformed()))?;
        let mut lines = if multi {
            wrap_lines(label, &face, width / size)
        } else {
            vec![label]
        };
        if multi {
            for _ in 0..16 {
                let target = height / (1.2 * lines.len() as f32);
                if size <= target + 0.001 {
                    break;
                }
                size = (size * 0.9).max(target);
                lines = wrap_lines(label, &face, width / size);
            }
            size = size.min(height / (1.2 * lines.len() as f32));
        }
        let comb = if entry.flags & (1 << 24) != 0
            && let FieldKind::Text { max_len, .. } = entry.field.kind
        {
            max_len
        } else {
            None
        };
        let measured = crate::pdf_edit::text_width;
        if let Some(cells) = comb {
            size = size.min(width / cells as f32);
        } else {
            let longest = lines
                .iter()
                .map(|line| measured(line, 1.))
                .fold(0., f32::max);
            if longest > 0. {
                size = size.min(width / longest);
            }
        }
        ensure!(
            size >= 1.,
            tr(
                "Il testo è troppo lungo per l’area del campo.",
                "The text is too long for the field area."
            )
        );
        writeln!(
            s,
            "/Tx BMC q {pad} {pad} {width} {height} re W n BT /CHFill {size} Tf {}",
            entry.style.color
        )?;
        let mut y = if multi {
            h - pad - size * 0.94
        } else {
            (h - size * 0.68) / 2.
        };
        for line in lines {
            if let Some(cells) = comb {
                let step = width / cells as f32;
                for (i, c) in line.chars().enumerate() {
                    let x = pad + (i as f32 + 0.5) * step - measured(&c.to_string(), size) * 0.5;
                    writeln!(s, "1 0 0 1 {x} {y} Tm <{:04X}> Tj", cids[&c])?;
                }
            } else {
                let spare = (width - measured(line, size)).max(0.);
                let x = pad
                    + match entry.align {
                        1 => spare * 0.5,
                        2 => spare,
                        _ => 0.,
                    };
                write!(s, "1 0 0 1 {x} {y} Tm <")?;
                for ch in line.chars() {
                    write!(s, "{:04X}", cids[&ch])?;
                }
                writeln!(s, "> Tj")?;
            }
            y -= size * 1.2;
        }
        writeln!(s, "ET Q EMC")?;
    }
    writeln!(s, "Q")?;
    Ok(Stream::new(
        dictionary! {"Type"=>"XObject","Subtype"=>"Form",
        "BBox"=>vec![0.into(),0.into(),w.into(),h.into()],"Matrix"=>matrix,"Resources"=>resources},
        s.into_bytes(),
    ))
}

fn update(doc: &mut Document, changes: &BTreeMap<usize, String>) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let fields = read(doc)?;
    let mut edits = Vec::new();
    for (&index, value) in changes {
        let entry = fields.get(index).context(invalid())?;
        if value == &entry.field.value {
            continue;
        }
        validate(entry, value).with_context(|| entry.field.name.clone())?;
        edits.push((entry, value.as_str()));
    }
    if edits.is_empty() {
        return Ok(());
    }
    let font = page_layout::overlay_font(
        doc,
        edits
            .iter()
            .flat_map(|(e, v)| display(e, v).split('\n').flat_map(str::chars)),
    )?;
    for (entry, value) in edits {
        let is_btn = matches!(
            entry.field.kind,
            FieldKind::Radio(_) | FieldKind::Check { .. }
        );
        let encoded = if is_btn {
            Object::Name(value.as_bytes().to_owned())
        } else {
            text_string(&value.replace('\n', "\r"))
        };
        let canonical = doc.get_dictionary_mut(entry.id)?;
        canonical.set("V", encoded.clone());
        if let FieldKind::Choice { options, .. } = &entry.field.kind {
            if let Some(i) = options.iter().position(|(v, _)| v == value) {
                canonical.set("I", vec![Object::Integer(i as i64)]);
                if entry.flags & (1 << 17) == 0 {
                    canonical.set("TI", i as i64);
                }
            } else {
                canonical.remove(b"I");
            }
        }
        for &id in &entry.widgets {
            let widget = doc.get_dictionary(id)?;
            if is_btn {
                let states = states(doc, widget).context(malformed())?;
                let state = if states.has(value.as_bytes()) {
                    value
                } else {
                    "Off"
                };
                ensure!(
                    states.get_deref(state.as_bytes(), doc)?.as_stream().is_ok(),
                    malformed()
                );
                doc.get_dictionary_mut(id)?
                    .set("AS", Object::Name(state.as_bytes().to_owned()));
            } else {
                let stream = appearance(doc, widget, entry, display(entry, value), font.as_ref())
                    .with_context(|| entry.field.name.clone())?;
                let appearance = doc.add_object(stream);
                let widget = doc.get_dictionary_mut(id)?;
                widget.set("AP", dictionary! {"N"=>appearance});
                widget.remove(b"AS");
            }
            let widget = doc.get_dictionary_mut(id)?;
            if id != entry.id && widget.has(b"V") {
                widget.set("V", encoded.clone());
            }
        }
    }
    let mut form = doc
        .catalog()?
        .get_deref(b"AcroForm", doc)?
        .as_dict()?
        .clone();
    let mut roots = form.get_deref(b"Fields", doc)?.as_array()?.clone();
    roots.extend(
        fields
            .iter()
            .filter(|entry| entry.orphan)
            .map(|entry| Object::Reference(entry.id)),
    );
    form.set("Fields", roots);
    form.set("NeedAppearances", false);
    if let Ok(id) = doc.catalog()?.get(b"AcroForm")?.as_reference() {
        *doc.get_dictionary_mut(id)? = form;
    } else {
        doc.catalog_mut()?.set("AcroForm", form);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn form_fixture() -> Result<Document> {
        let mut doc = Document::with_version("1.7");
        let mut pages = vec![];
        for _ in 0..2 {
            pages.push(doc.add_object(dictionary!{"Type"=>"Page","MediaBox"=>vec![0.into(),0.into(),400.into(),500.into()],"Resources"=>dictionary!{}}));
        }
        crate::pdf_ops::attach_pages(&mut doc, &pages)?;
        let name=doc.add_object(dictionary!{"FT"=>"Tx","T"=>text_string("Nome"),"Ff"=>4098,"MaxLen"=>30,"V"=>text_string("Prima")});
        let first=doc.add_object(dictionary!{"Parent"=>name,"Subtype"=>"Widget","Rect"=>vec![30.into(),40.into(),330.into(),120.into()]});
        let second=doc.add_object(dictionary!{"Parent"=>name,"Subtype"=>"Widget","Rect"=>vec![30.into(),40.into(),330.into(),120.into()]});
        doc.get_dictionary_mut(name)?
            .set("Kids", vec![first.into(), second.into()]);
        let ro=doc.add_object(dictionary!{"FT"=>"Tx","T"=>text_string("Codice"),"Ff"=>1,"V"=>text_string("Q0"),"Subtype"=>"Widget","Rect"=>vec![30.into(),140.into(),220.into(),170.into()]});
        let option=doc.add_object(dictionary!{"FT"=>"Ch","T"=>text_string("Sede"),"Opt"=>vec![Object::Array(vec![text_string("A"),text_string("Roma")]), Object::Array(vec![text_string("B"),text_string("Città")])], "V"=>text_string("A"), "I"=>vec![0.into()], "Subtype"=>"Widget","Rect"=>vec![30.into(),190.into(),200.into(),215.into()]});
        let make_state = |doc: &mut Document, name: &str| {
            let mut states = Dictionary::new();
            for key in ["Off", name] {
                let stream = Stream::new(
                    dictionary! {"Type"=>"XObject","Subtype"=>"Form","BBox"=>vec![0.into(),0.into(),20.into(),20.into()]},
                    b"q Q".to_vec(),
                );
                states.set(key, doc.add_object(stream));
            }
            dictionary! {"N"=>states}
        };
        let check_ap = make_state(&mut doc, "Attivo");
        let check=doc.add_object(dictionary!{"FT"=>"Btn","T"=>text_string("OK"),"V"=>"Off","AS"=>"Off","AP"=>check_ap,"Subtype"=>"Widget","Rect"=>vec![30.into(),230.into(),50.into(),250.into()]});
        let radio = doc
            .add_object(dictionary! {"FT"=>"Btn","T"=>text_string("Radio"),"Ff"=>49152,"V"=>"A"});
        let mut buttons = vec![];
        for state in ["A", "B"] {
            let ap = make_state(&mut doc, state);
            let widget=doc.add_object(dictionary!{"Parent"=>radio,"Subtype"=>"Widget","Rect"=>vec![30.into(),270.into(),50.into(),290.into()],"AP"=>ap,"AS"=>if state=="A"{"A"}else{"Off"}});
            buttons.push(Object::Reference(widget));
        }
        doc.get_dictionary_mut(radio)?.set("Kids", buttons.clone());
        let mut annots = vec![first.into(), ro.into(), option.into(), check.into()];
        annots.extend(buttons);
        doc.get_dictionary_mut(pages[0])?.set("Annots", annots);
        doc.get_dictionary_mut(pages[1])?
            .set("Annots", vec![second.into()]);
        let form=doc.add_object(dictionary!{"Fields"=>vec![name.into(),ro.into(),option.into(),check.into(),radio.into()],"NeedAppearances"=>true});
        doc.catalog_mut()?.set("AcroForm", form);
        Ok(doc)
    }

    #[test]
    fn shared_unicode_widgets_and_choices_remain_interactive() -> Result<()> {
        let mut doc = form_fixture()?;
        let fields = inspect(&doc)?;
        assert_eq!(fields[0].pages, [1, 2]);
        assert_eq!(
            fields[0].locations,
            [(1, [30., 380., 300., 80.]), (2, [30., 380., 300., 80.])]
        );
        assert!(fields[0].required && fields[1].read_only);
        assert!(matches!(&fields[2].kind,FieldKind::Choice{options,..} if options[1].1=="Città"));
        let edits = BTreeMap::from([
            (0, "Città di Como\nGià qui".into()),
            (2, "B".into()),
            (3, "Attivo".into()),
            (4, "B".into()),
        ]);
        apply(&mut doc, &edits)?;
        let mut data = vec![];
        doc.save_to(&mut data)?;
        let mut reopened = Document::load_mem(&data)?;
        let entries = read(&reopened)?;
        assert_eq!(entries.len(), 5);
        for (index, value) in &edits {
            assert_eq!(&entries[*index].field.value, value);
        }
        assert_eq!(entries[1].field.value, "Q0");
        assert!(
            !reopened
                .catalog()?
                .get_deref(b"AcroForm", &reopened)?
                .as_dict()?
                .get(b"NeedAppearances")?
                .as_bool()?
        );
        for &id in entries[0].widgets.iter().chain(&entries[2].widgets) {
            let ap = reopened
                .get_dictionary(id)?
                .get(b"AP")?
                .as_dict()?
                .get_deref(b"N", &reopened)?
                .as_stream()?;
            assert!(!ap.content.is_empty());
            assert!(ap.dict.get(b"Resources")?.as_dict()?.has(b"Font"));
        }
        assert_eq!(
            reopened
                .get_dictionary(entries[2].id)?
                .get(b"I")?
                .as_array()?[0]
                .as_i64()?,
            1
        );
        for (id, state) in [
            (entries[3].id, "Attivo"),
            (entries[4].widgets[0], "Off"),
            (entries[4].widgets[1], "B"),
        ] {
            assert_eq!(
                reopened.get_dictionary(id)?.get(b"AS")?.as_name()?,
                state.as_bytes()
            );
        }
        apply(
            &mut reopened,
            &BTreeMap::from([(3, "Off".into()), (0, "".into())]),
        )?;
        let cleared = inspect(&reopened)?;
        assert!(cleared[0].value.is_empty());
        assert_eq!(cleared[3].value, "Off");
        Ok(())
    }
    #[test]
    fn ascii_and_pdfdoc_multiline_values_preserve_breaks() -> Result<()> {
        assert_eq!(
            text(&Object::string_literal(b"A\r\nB\rC\nD\xe8".as_slice()))?,
            "A\nB\nC\nDè"
        );
        let mut doc = form_fixture()?;
        apply(&mut doc, &BTreeMap::from([(0, "Line 1\nLine 2".into())]))?;
        let mut bytes = vec![];
        doc.save_to(&mut bytes)?;
        assert_eq!(
            inspect(&Document::load_mem(&bytes)?)?[0].value,
            "Line 1\nLine 2"
        );
        Ok(())
    }

    #[test]
    fn validates_flags_options_and_entire_request_before_writing() -> Result<()> {
        for (index, bad) in [
            (0, "1234567890123456789012345678901"),
            (1, "new"),
            (2, "Città"),
            (3, "Yes"),
            (4, "Off"),
            (5, "x"),
        ] {
            let mut doc = form_fixture()?;
            let mut edits = BTreeMap::from([(0, "Changed".to_string())]);
            edits.insert(index, bad.into());
            assert!(apply(&mut doc, &edits).is_err());
            assert_eq!(inspect(&doc)?[0].value, "Prima");
        }
        Ok(())
    }
    #[test]
    fn repairs_only_unambiguous_orphan_widgets() -> Result<()> {
        let mut doc = form_fixture()?;
        let form = doc.catalog()?.get(b"AcroForm")?.as_reference()?;
        let roots = doc
            .get_dictionary_mut(form)?
            .get_mut(b"Fields")?
            .as_array_mut()?;
        let option = roots.remove(2).as_reference()?;
        let mut ambiguous = doc.clone();
        ambiguous
            .get_dictionary_mut(option)?
            .set("T", text_string("Nome"));
        assert!(inspect(&ambiguous).is_err());
        let entries = read(&doc)?;
        assert_eq!(entries.last().unwrap().id, option);
        apply(&mut doc, &BTreeMap::from([(entries.len() - 1, "B".into())]))?;
        assert_eq!(
            doc.get_dictionary(form)?.get(b"Fields")?.as_array()?.len(),
            5
        );
        assert_eq!(inspect(&doc)?.last().unwrap().value, "B");
        Ok(())
    }

    #[test]
    fn revised_form_survives_page_reordering_overlay_and_refill() -> Result<()> {
        use crate::pdf_edit::{self, Mark, MarkKind};
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("edited.pdf");
        form_fixture()?.save(&input)?;
        let original = std::fs::read(&input)?;
        let snapshot = pdf_edit::revision(&input, |doc| {
            apply(
                doc,
                &BTreeMap::from([(0, "Città\nComo".into()), (3, "Attivo".into())]),
            )
        })?;
        let (mut pages, interactive) = pdf_edit::inspect_document(snapshot.path(), 0)?;
        assert!(interactive);
        pages.swap(0, 1);
        pages[0].marks.push(Mark {
            kind: MarkKind::Rectangle,
            rect: [10., 20., 30., 40.],
            color: [12, 34, 56],
            width: 1.,
        });
        pdf_edit::save(&[snapshot.path().to_owned()], &pages, &output)?;
        let mut result = Document::load(&output)?;
        let fields = inspect(&result)?;
        assert_eq!(fields.len(), 5);
        assert_eq!(fields[0].value, "Città\nComo");
        assert_eq!(fields[0].pages, [1, 2]);
        assert_eq!(fields[3].value, "Attivo");
        assert_eq!(fields[3].pages, [2]);
        let content = result.get_page_content(result.get_pages()[&1])?;
        assert!(String::from_utf8(content)?.contains(" Do"));
        apply(&mut result, &BTreeMap::from([(0, "Torino".into())]))?;
        assert_eq!(inspect(&result)?[0].value, "Torino");
        assert_eq!(std::fs::read(input)?, original);
        Ok(())
    }

    #[test]
    fn partial_form_export_and_xfa_are_rejected() -> Result<()> {
        use crate::pdf_edit;
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("form.pdf");
        let output = dir.path().join("partial.pdf");
        let mut doc = form_fixture()?;
        doc.save(&input)?;
        let pages = pdf_edit::inspect(&input, 0)?;
        assert!(pdf_edit::save(std::slice::from_ref(&input), &pages[..1], &output).is_err());
        assert!(!output.exists());
        let form = doc.catalog()?.get(b"AcroForm")?.as_reference()?;
        doc.get_dictionary_mut(form)?
            .set("XFA", Vec::<Object>::new());
        let xfa = dir.path().join("xfa.pdf");
        doc.save(&xfa)?;
        assert!(inspect(&doc).is_err());
        assert!(pdf_edit::inspect_document(&xfa, 0).is_err());
        assert!(pdf_edit::revision(&xfa, |_| Ok(())).is_err());
        Ok(())
    }
}
