//! Replace visible text-showing operations, without painting over the original.
//! Address runs by invocation order, so two uses of the same Form XObject
//! can be edited independently. Leave all unrelated bytes in the stream intact.
use crate::{i18n::tr, page_layout};
use anyhow::{Context, Result, ensure};
use lopdf::{
    Dictionary, Document, Encoding, Object, ObjectId, Stream, StringFormat,
    content::{Content, Operation},
};
use std::{collections::BTreeMap, ops::Range};

#[derive(Clone, Debug)]
pub struct TextRun {
    pub text: String,
    pub font: String,
    pub size: f32,
}

fn unsupported() -> &'static str {
    tr(
        "Flusso di testo PDF non modificabile in sicurezza.",
        "This PDF text stream cannot be edited safely.",
    )
}
fn too_complex() -> &'static str {
    tr(
        "Pagina troppo complessa per la modifica del testo.",
        "Page too complex for text editing.",
    )
}

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_RUNS: usize = 50_000;

// lopdf's content decoder can silently return a prefix on unsupported syntax.
// Locate tokens first, then decode only known operations. In particular, don't
// reinterpret binary inline images or strings containing apparent PDF commands.
fn delimiter(c: u8) -> bool {
    c.is_ascii_whitespace() || c == 0 || b"()<>[]{}/%".contains(&c)
}
fn token(data: &[u8], at: &mut usize) -> Option<Range<usize>> {
    loop {
        let c = *data.get(*at)?;
        if c == b'%' {
            while data.get(*at).is_some_and(|v| !matches!(v, b'\n' | b'\r')) {
                *at += 1;
            }
        } else if c.is_ascii_whitespace() || c == 0 {
            *at += 1;
        } else {
            break;
        }
    }
    let start = *at;
    *at += 1;
    match data[start] {
        b'(' => {
            let mut depth = 1;
            while depth > 0 {
                let c = data.get(*at)?;
                *at += 1;
                match c {
                    b'\\' => *at += 1,
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
            }
        }
        b'<' | b'>' if data.get(*at) == Some(&data[start]) => *at += 1,
        b'<' => {
            *at += data[*at..].iter().position(|&c| c == b'>')? + 1;
        }
        b'[' | b']' | b')' | b'>' | b'{' | b'}' => {}
        _ => {
            while data.get(*at).is_some_and(|&c| !delimiter(c)) {
                *at += 1;
            }
        }
    }
    Some(start..*at)
}

fn hex(s: &[u8]) -> Option<Vec<u8>> {
    let s = s.strip_prefix(b"<")?.strip_suffix(b">")?;
    if s.is_empty() || s.len() > 128 || !s.len().is_multiple_of(2) {
        return None;
    }
    s.as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}
fn code(s: &[u8], width: usize) -> Option<u16> {
    match (width, hex(s)?.as_slice()) {
        (1, [one]) => Some(u16::from(*one)),
        (2, [hi, lo]) => Some(u16::from_be_bytes([*hi, *lo])),
        _ => None,
    }
}

// Only expand 1-byte simple fonts and 2-byte Identity-H CMaps. Generic CMap
// parsers may expand an untrusted 32-bit bfrange into billions of entries.
fn unicode_map(data: &[u8], width: usize) -> Option<BTreeMap<u16, String>> {
    if data.len() > 4 * 1024 * 1024 {
        return None;
    }
    let mut at = 0;
    let mut next = || token(data, &mut at).map(|range| &data[range]);
    let mut table = BTreeMap::new();
    let mut budget = 65_536usize;
    while let Some(command) = next() {
        let end = match command {
            b"beginbfchar" => b"endbfchar".as_slice(),
            b"beginbfrange" => b"endbfrange".as_slice(),
            _ => continue,
        };
        loop {
            let lo = next()?;
            if lo == end {
                break;
            }
            let lo = code(lo, width)?;
            let hi = if command == b"beginbfrange" {
                code(next()?, width)?
            } else {
                lo
            };
            budget = budget.checked_sub(usize::from(hi.checked_sub(lo)?) + 1)?;
            let first = next()?;
            let list = first == b"[";
            let mut bytes = if list { vec![] } else { hex(first)? };
            for glyph in lo..=hi {
                if list {
                    bytes = hex(next()?)?;
                } else if glyph > lo {
                    for digit in bytes.iter_mut().rev() {
                        *digit = digit.wrapping_add(1);
                        if *digit != 0 {
                            break;
                        }
                    }
                }
                if !bytes.len().is_multiple_of(2) {
                    return None;
                }
                let units: Vec<_> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|x| u16::from_be_bytes([x[0], x[1]]))
                    .collect();
                if let Ok(value) = String::from_utf16(&units) {
                    table.insert(glyph, value);
                }
            }
            if list && next()? != b"]" {
                return None;
            }
        }
    }
    (!table.is_empty()).then_some(table)
}

struct Font {
    label: String,
    width: usize,
    glyphs: BTreeMap<u16, String>,
    reverse: BTreeMap<char, u16>,
}
impl Font {
    fn read(doc: &Document, resources: &Dictionary, key: &[u8]) -> Option<Self> {
        let font = resources
            .get_deref(b"Font", doc)
            .ok()?
            .as_dict()
            .ok()?
            .get_deref(key, doc)
            .ok()?
            .as_dict()
            .ok()?;
        let base = font
            .get(b"BaseFont")
            .and_then(Object::as_name)
            .unwrap_or(key);
        let kind = font.get(b"Subtype").ok()?.as_name().ok()?;
        let width = match kind {
            b"Type0" if font.get_deref(b"Encoding", doc).ok()?.as_name().ok()? == b"Identity-H" => {
                2
            }
            b"Type1" | b"TrueType" | b"MMType1" => 1,
            _ => return None,
        };
        let glyphs = if font.has(b"ToUnicode") {
            let stream = font.get_deref(b"ToUnicode", doc).ok()?.as_stream().ok()?;
            unicode_map(&stream.get_plain_content().ok()?, width)?
        } else {
            if width != 1 || matches!(base, b"Symbol" | b"ZapfDingbats") {
                return None;
            }
            let mut simple = font.clone();
            simple.set("Type", "Font");
            if font.has(b"Encoding") {
                let encoding = font.get_deref(b"Encoding", doc).ok()?;
                let name = match encoding {
                    Object::Name(name) => name.as_slice(),
                    Object::Dictionary(d) if !d.has(b"Differences") => {
                        d.get(b"BaseEncoding").ok()?.as_name().ok()?
                    }
                    _ => return None,
                };
                if !matches!(
                    name,
                    b"WinAnsiEncoding" | b"MacRomanEncoding" | b"StandardEncoding"
                ) {
                    return None;
                }
                simple.set("Encoding", Object::Name(name.to_vec()));
            } else if kind == b"TrueType" {
                return None;
            }
            let Encoding::OneByteEncoding(map) = simple.get_font_encoding(doc).ok()? else {
                return None;
            };
            map.iter()
                .enumerate()
                .filter_map(|(k, v)| {
                    Some((k as u16, char::from_u32(u32::from((*v)?))?.to_string()))
                })
                .collect()
        };
        let mut reverse = BTreeMap::new();
        for (&k, v) in &glyphs {
            let mut chars = v.chars();
            if let Some(c) = chars.next()
                && chars.next().is_none()
            {
                reverse.entry(c).or_insert(k);
            }
        }
        Some(Self {
            label: String::from_utf8_lossy(base).into_owned(),
            width,
            glyphs,
            reverse,
        })
    }
    fn decode(&self, op: &Operation) -> Option<String> {
        let mut text = String::new();
        let last = op.operands.last()?;
        let items = if op.operator == "TJ" {
            last.as_array().ok()?.as_slice()
        } else {
            std::slice::from_ref(last)
        };
        let mut gap = false;
        for item in items {
            if let Ok(n) = item.as_float() {
                gap |= n < -180.;
                continue;
            }
            let bytes = item.as_str().ok()?;
            if !bytes.len().is_multiple_of(self.width) {
                return None;
            }
            for chunk in bytes.chunks_exact(self.width) {
                let k = if self.width == 1 {
                    u16::from(chunk[0])
                } else {
                    u16::from_be_bytes([chunk[0], chunk[1]])
                };
                let glyph = self.glyphs.get(&k)?;
                if gap && !text.is_empty() && !text.ends_with(' ') && !glyph.starts_with(' ') {
                    text.push(' ');
                }
                gap = false;
                text.push_str(glyph);
                if text.len() > 64 * 1024 {
                    return None;
                }
            }
        }
        (!text.trim().is_empty() && !text.contains(|c: char| c.is_control() || c == '\u{fffd}'))
            .then_some(text)
    }
    fn encode(&self, text: &str) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        for c in text.chars() {
            let k = *self.reverse.get(&c)?;
            if self.width == 1 {
                bytes.push(k as u8);
            } else {
                bytes.extend(k.to_be_bytes());
            }
        }
        Some(bytes)
    }
}

#[derive(Clone, Default)]
struct State {
    font: Option<(Vec<u8>, f32)>,
    rendering: i64,
}
struct Plan {
    data: Vec<u8>,
    resources: Dictionary,
    edits: Vec<(Range<usize>, Edit)>,
}
enum Edit {
    Text {
        op: Operation,
        bytes: Option<Vec<u8>>,
        text: String,
        original: (Vec<u8>, f32),
    },
    Form {
        dict: Dictionary,
        plan: Box<Plan>,
    },
}

struct Scan<'a> {
    doc: &'a Document,
    changes: &'a BTreeMap<usize, String>,
    runs: Vec<TextRun>,
    fallback: String,
    remaining: usize,
    forms: usize,
}

fn operation(data: &[u8], expected: &[u8]) -> Option<Operation> {
    let mut instructions = Content::decode(data).ok()?.operations;
    let op = instructions.pop()?;
    (instructions.is_empty() && op.operator.as_bytes() == expected).then_some(op)
}

impl Scan<'_> {
    fn stream(&mut self, data: Vec<u8>, resources: &Dictionary, depth: usize) -> Result<Plan> {
        self.remaining = self
            .remaining
            .checked_sub(data.len())
            .context(too_complex())?;
        let mut edits = Vec::new();
        let mut fonts = BTreeMap::new();
        let mut state = State::default();
        let mut stack = Vec::new();
        let mut nesting = 0usize;
        let mut marked = vec![false];
        let mut pos = 0;
        let mut start = None;
        while let Some(span) = token(&data, &mut pos) {
            let word = &data[span.clone()];
            let first = *start.get_or_insert(span.start);
            match word {
                b"[" | b"<<" => {
                    nesting += 1;
                    ensure!(nesting <= 32, too_complex());
                    continue;
                }
                b"]" | b">>" => {
                    nesting = nesting.checked_sub(1).context(unsupported())?;
                    continue;
                }
                b"null" | b"true" | b"false" => continue,
                _ if nesting != 0
                    || !(word[0].is_ascii_alphabetic() || matches!(word, b"'" | b"\"")) =>
                {
                    continue;
                }
                _ => {}
            }
            start = None;
            let range = first..span.end;
            let raw = &data[range.clone()];
            match word {
                // Never scan binary inline-image data as content operators.
                b"BI" => break,
                b"q" => {
                    ensure!(stack.len() < 128, too_complex());
                    stack.push(state.clone());
                }
                b"Q" => state = stack.pop().unwrap_or_default(),
                b"Tr" => {
                    state.rendering = operation(raw, word)
                        .and_then(|o| o.operands.first()?.as_i64().ok())
                        .unwrap_or(3)
                }
                b"BMC" | b"BDC" => {
                    ensure!(marked.len() < 128, too_complex());
                    let actual = word == b"BDC"
                        && operation(raw, word).is_none_or(|o| {
                            let props = match o.operands.get(1) {
                                Some(Object::Dictionary(props)) => Some(props),
                                Some(Object::Name(name)) => resources
                                    .get_deref(b"Properties", self.doc)
                                    .and_then(Object::as_dict)
                                    .and_then(|d| d.get_deref(name, self.doc))
                                    .and_then(Object::as_dict)
                                    .ok(),
                                _ => None,
                            };
                            props.is_none_or(|d| d.has(b"ActualText"))
                        });
                    marked.push(actual || marked.last() == Some(&true));
                }
                b"EMC" => {
                    if marked.len() > 1 {
                        marked.pop();
                    }
                }
                b"Tf" => {
                    state.font = operation(raw, word).and_then(|o| {
                        let name = o.operands.first()?.as_name().ok()?;
                        let size = o.operands.get(1)?.as_float().ok()?;
                        (size.is_finite() && size > 0.).then(|| (name.to_vec(), size))
                    })
                }
                b"gs" => {
                    if let Some(op) = operation(raw, word)
                        && let Some(Object::Name(name)) = op.operands.first()
                        && let Ok(gs) = resources
                            .get_deref(b"ExtGState", self.doc)
                            .and_then(Object::as_dict)
                            .and_then(|d| d.get_deref(name, self.doc))
                            .and_then(Object::as_dict)
                        && gs.has(b"Font")
                    {
                        state.font = None;
                    }
                }
                b"Do" if depth < 12 && marked.last() != Some(&true) => {
                    let Some(op) = operation(raw, word) else {
                        continue;
                    };
                    let Some(Object::Name(name)) = op.operands.first() else {
                        continue;
                    };
                    let Ok(form) = resources
                        .get_deref(b"XObject", self.doc)
                        .and_then(Object::as_dict)
                        .and_then(|d| d.get_deref(name, self.doc))
                        .and_then(Object::as_stream)
                    else {
                        continue;
                    };
                    if !matches!(form.dict.get(b"Subtype"),Ok(Object::Name(tag)) if tag==b"Form") {
                        continue;
                    }
                    self.forms += 1;
                    ensure!(self.forms <= 2048, too_complex());
                    let child_resources = if form.dict.has(b"Resources") {
                        form.dict.get_deref(b"Resources", self.doc)?.as_dict()?
                    } else {
                        resources
                    };
                    let Ok(body) = form.get_plain_content() else {
                        continue;
                    };
                    let child = self.stream(body, child_resources, depth + 1)?;
                    if !child.edits.is_empty() {
                        edits.push((
                            range,
                            Edit::Form {
                                dict: form.dict.clone(),
                                plan: Box::new(child),
                            },
                        ));
                    }
                }
                b"Tj" | b"TJ" | b"'" | b"\""
                    if state.rendering < 3 && marked.last() != Some(&true) =>
                {
                    let Some((key, size)) = &state.font else {
                        continue;
                    };
                    ensure!(fonts.len() < 256 || fonts.contains_key(key), too_complex());
                    let Some(font) = fonts
                        .entry(key.clone())
                        .or_insert_with(|| Font::read(self.doc, resources, key))
                    else {
                        continue;
                    };
                    let Some(op) = operation(raw, word) else {
                        continue;
                    };
                    let Some(text) = font.decode(&op) else {
                        continue;
                    };
                    ensure!(self.runs.len() < MAX_RUNS, too_complex());
                    if let Some(new) = self.changes.get(&self.runs.len())
                        && new != &text
                    {
                        ensure!(
                            new.len() <= 65536 && !new.contains(char::is_control),
                            tr(
                                "Inserisci una sola riga di testo per frammento.",
                                "Enter one line of text per fragment."
                            )
                        );
                        let bytes = font.encode(new);
                        if bytes.is_none() {
                            self.fallback.push_str(new);
                        }
                        edits.push((
                            range,
                            Edit::Text {
                                op,
                                bytes,
                                text: new.clone(),
                                original: (key.clone(), *size),
                            },
                        ));
                    }
                    self.runs.push(TextRun {
                        text,
                        font: font.label.clone(),
                        size: *size,
                    });
                }
                _ => {}
            }
        }
        Ok(Plan {
            data,
            resources: if edits.is_empty() {
                Dictionary::new()
            } else {
                resources.clone()
            },
            edits,
        })
    }
}

fn page_data(doc: &Document, page: u32) -> Result<(ObjectId, Dictionary, Vec<u8>)> {
    let id = *doc
        .get_pages()
        .get(&page)
        .context(tr("Pagina mancante", "Page not found"))?;
    let mut node = doc.get_dictionary(id)?;
    let mut data = vec![];
    if node.has(b"Contents") {
        let content = node.get_deref(b"Contents", doc)?;
        let streams = match content {
            Object::Array(parts) => parts.as_slice(),
            Object::Null => &[],
            _ => std::slice::from_ref(content),
        };
        for part in streams {
            let stream = doc.dereference(part)?.1.as_stream()?;
            let bytes = stream.get_plain_content().context(unsupported())?;
            ensure!(data.len() + bytes.len() <= MAX_BYTES, too_complex());
            data.extend_from_slice(&bytes);
            data.push(b'\n');
        }
    }
    for _ in 0..128 {
        if node.has(b"Resources") {
            return Ok((
                id,
                node.get_deref(b"Resources", doc)?.as_dict()?.clone(),
                data,
            ));
        }
        if !node.has(b"Parent") {
            return Ok((id, Dictionary::new(), data));
        }
        node = node.get_deref(b"Parent", doc)?.as_dict()?;
    }
    anyhow::bail!(too_complex())
}

fn scan<'a>(
    doc: &'a Document,
    page: u32,
    changes: &'a BTreeMap<usize, String>,
) -> Result<(ObjectId, Plan, Scan<'a>)> {
    let (id, resources, data) = page_data(doc, page)?;
    let mut scanner = Scan {
        doc,
        changes,
        runs: vec![],
        fallback: String::new(),
        remaining: MAX_BYTES,
        forms: 0,
    };
    let plan = scanner.stream(data, &resources, 0)?;
    Ok((id, plan, scanner))
}

pub fn inspect(doc: &Document, page: u32) -> Result<Vec<TextRun>> {
    Ok(scan(doc, page, &BTreeMap::new())?.2.runs)
}

// Resolve the inherited dictionary before mutating it. Every changed Form and
// its resources are private to this Do invocation, even within a shared page.
fn bind(
    doc: &Document,
    resources: &mut Dictionary,
    category: &str,
    id: ObjectId,
) -> Result<Object> {
    let mut group = if resources.has(category.as_bytes()) {
        resources
            .get_deref(category.as_bytes(), doc)?
            .as_dict()?
            .clone()
    } else {
        Dictionary::new()
    };
    let mut name = format!("CHedit{}", id.0);
    while group.has(name.as_bytes()) {
        name.push('_');
    }
    group.set(name.as_bytes(), id);
    resources.set(category, group);
    Ok(Object::Name(name.into_bytes()))
}

impl Plan {
    fn write(
        mut self,
        doc: &mut Document,
        fallback: Option<&page_layout::OverlayFont>,
    ) -> Result<(Vec<u8>, Dictionary)> {
        let mut data = vec![];
        let mut at = 0;
        let mut fallback_name = None;
        for (range, edit) in self.edits {
            data.extend_from_slice(&self.data[at..range.start]);
            let mut operations = vec![];
            match edit {
                Edit::Form { mut dict, plan } => {
                    let (bytes, res) = plan.write(doc, fallback)?;
                    dict.set("Resources", res);
                    let mut new = Stream::new(dict, vec![]);
                    new.set_plain_content(bytes);
                    let id = doc.add_object(new);
                    let name = bind(doc, &mut self.resources, "XObject", id)?;
                    operations.push(Operation::new("Do", vec![name]));
                }
                Edit::Text {
                    mut op,
                    bytes,
                    text,
                    original: (name, size),
                } => {
                    let switch = bytes.is_none();
                    let bytes = if let Some(bytes) = bytes {
                        bytes
                    } else {
                        let (id, map) = fallback.context(unsupported())?;
                        if fallback_name.is_none() {
                            fallback_name = Some(bind(doc, &mut self.resources, "Font", *id)?);
                        }
                        operations.push(Operation::new(
                            "Tf",
                            vec![fallback_name.clone().unwrap(), size.into()],
                        ));
                        text.chars().flat_map(|c| map[&c].to_be_bytes()).collect()
                    };
                    let operand = op.operands.last_mut().context(unsupported())?;
                    let value = Object::String(bytes, StringFormat::Hexadecimal);
                    if op.operator == "TJ" {
                        // Keep initial offsets and any trailing advance. Kerning
                        // between old glyphs no longer applies to the replacement.
                        let list = operand.as_array_mut()?;
                        let first = list
                            .iter()
                            .position(|item| item.as_str().is_ok())
                            .context(unsupported())?;
                        let end = list
                            .iter()
                            .rposition(|item| item.as_str().is_ok())
                            .context(unsupported())?;
                        list.splice(first..=end, [value]);
                    } else {
                        *operand = value;
                    }
                    operations.push(op);
                    if switch {
                        operations
                            .push(Operation::new("Tf", vec![Object::Name(name), size.into()]));
                    }
                }
            }
            data.push(b'\n');
            data.extend(Content { operations }.encode()?);
            data.push(b'\n');
            at = range.end;
        }
        data.extend_from_slice(&self.data[at..]);
        Ok((data, self.resources))
    }
}

pub fn apply(doc: &mut Document, page: u32, changes: &BTreeMap<usize, String>) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let (id, plan, scanner) = scan(doc, page, changes)?;
    ensure!(
        changes.keys().all(|&k| k < scanner.runs.len()),
        tr(
            "Frammento non disponibile. Riapri la pagina.",
            "Text fragment unavailable. Reopen the page."
        )
    );
    if plan.edits.is_empty() {
        return Ok(());
    }
    let text = scanner.fallback;
    let fallback = if text.is_empty() {
        None
    } else {
        page_layout::overlay_font(doc, text.chars())?
    };
    let (bytes, resources) = plan.write(doc, fallback.as_ref())?;
    let contents = doc.add_object(Stream::new(Dictionary::new(), bytes));
    let page = doc.get_dictionary_mut(id)?;
    page.set("Contents", contents);
    page.set("Resources", resources);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;

    fn fixture(content: &[u8]) -> Result<Document> {
        let mut doc = Document::with_version("1.7");
        let stream = doc.add_object(Stream::new(dictionary! {}, content.to_vec()));
        let font = doc.add_object(dictionary! {
            "Type"=>"Font","Subtype"=>"Type1","BaseFont"=>"Helvetica","Encoding"=>"WinAnsiEncoding"
        });
        let resources = doc.add_object(dictionary! {"Font"=>dictionary!{"F1"=>font}});
        let ids = [0, 1].map(|_| {
            doc.add_object(dictionary! {
                "Type"=>"Page","MediaBox"=>vec![0.into(),0.into(),500.into(),400.into()],
                "Contents"=>stream,
            })
        });
        crate::pdf_ops::attach_pages(&mut doc, &ids)?;
        let parent = doc.get_dictionary(ids[0])?.get(b"Parent")?.as_reference()?;
        doc.get_dictionary_mut(parent)?.set("Resources", resources);
        Ok(doc)
    }
    fn texts(doc: &Document, page: u32) -> Vec<String> {
        inspect(doc, page)
            .unwrap()
            .into_iter()
            .map(|r| r.text)
            .collect()
    }

    #[test]
    fn edits_exact_occurrences_including_tj_arrays_and_quotes() -> Result<()> {
        let mut doc = fixture(
            br#"BT /F1 16 Tf 12 TL 25 300 Td
            (Caff\350 \200) Tj (dup) ' 2 1 (dup) " [ -20 (Pro) -12 (filo) -250 (A) 3 ] TJ
            (nested \(Tj\) and % comment) Tj ET % (ignored) Tj
            1 0 0 rg 0 0 15 12 re f"#,
        )?;
        let original = texts(&doc, 1);
        assert_eq!(
            original,
            [
                "Caffè €",
                "dup",
                "dup",
                "Profilo A",
                "nested (Tj) and % comment"
            ]
        );
        let changes = BTreeMap::from([
            (0, "Già pronto".into()),
            (2, "€ 50".into()),
            (3, "Nuovo".into()),
        ]);
        apply(&mut doc, 1, &changes)?;
        assert_eq!(texts(&doc, 2), original);
        assert_eq!(
            texts(&doc, 1),
            [
                "Già pronto",
                "dup",
                "€ 50",
                "Nuovo",
                "nested (Tj) and % comment"
            ]
        );
        let content = String::from_utf8(doc.get_page_content(doc.get_pages()[&1])?)?;
        assert!(content.contains("2 1 <80203530>"));
        assert!(content.contains("% (ignored) Tj"));
        assert!(content.contains("1 0 0 rg 0 0 15 12 re f"));
        assert!(!content.contains("(Pro)"));
        Ok(())
    }

    #[test]
    fn isolates_each_form_invocation_and_supports_new_subset_glyphs() -> Result<()> {
        let mut doc = fixture(b"/Label Do /Label Do")?;
        let (font, codes) = page_layout::overlay_font(&mut doc, "vecchio".chars())?.unwrap();
        let value: String = "vecchio"
            .chars()
            .map(|c| format!("{:04X}", codes[&c]))
            .collect();
        let form=doc.add_object(Stream::new(dictionary!{
            "Type"=>"XObject","Subtype"=>"Form","Resources"=>dictionary!{"Font"=>dictionary!{"F"=>font}},
            "BBox"=>vec![0.into(),0.into(),300.into(),100.into()]
        },format!("BT /F 14 Tf 1 0 0 1 10 20 Tm <{value}> Tj ET").into_bytes()));
        let page = doc.get_pages()[&1];
        doc.get_dictionary_mut(page)?.set(
            "Resources",
            dictionary! {"XObject"=>dictionary!{"Label"=>form}},
        );
        assert_eq!(texts(&doc, 1), ["vecchio", "vecchio"]);
        apply(&mut doc, 1, &BTreeMap::from([(1, "Città nuova €".into())]))?;
        assert_eq!(texts(&doc, 1), ["vecchio", "Città nuova €"]);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes)?;
        let mut reopened = Document::load_mem(&bytes)?;
        apply(&mut reopened, 1, &BTreeMap::from([(0, "chi".into())]))?;
        assert_eq!(texts(&reopened, 1), ["chi", "Città nuova €"]);
        Ok(())
    }

    #[test]
    fn skips_hidden_or_ambiguous_text_and_rejects_unsupported_input() -> Result<()> {
        let mut doc = fixture(
            br#"BT /F1 12 Tf (A) Tj q 3 Tr (hidden) Tj Q
           /Span << /ActualText (alias) >> BDC (alias glyph) Tj EMC
           (B) Tj ET BI /W 2 /H 2 ID (image) Tj EI"#,
        )?;
        assert_eq!(texts(&doc, 1), ["A", "B"]);
        for (i, s) in [(2, "gone"), (0, "line\nbreak"), (0, "\u{1F984}")] {
            assert!(apply(&mut doc, 1, &BTreeMap::from([(i, s.into())])).is_err());
            assert_eq!(texts(&doc, 1), ["A", "B"]);
        }
        assert!(inspect(&doc, 0).is_err());
        Ok(())
    }
    #[test]
    fn parses_bounded_ranges_including_explicit_destinations() {
        let data =
            b"2 beginbfrange <0001> <0003> <0041> <0010> <0011> [<00E0><00660069>] endbfrange";
        let table = unicode_map(data, 2).unwrap();
        assert_eq!(table[&3], "C");
        assert_eq!(table[&16], "à");
        assert_eq!(table[&17], "fi");
        assert!(
            unicode_map(b"1 beginbfrange <00000000> <FFFFFFFF> <0041> endbfrange", 2).is_none()
        );
    }
}
