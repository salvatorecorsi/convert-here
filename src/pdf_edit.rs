//! Local, non-destructive PDF editing. The input paths are immutable snapshots.
//! Rebuild only the selected page tree, retaining original vector streams and
//! adding marks as a separate Form XObject, with its own resource namespace.
use crate::{i18n::tr, page_layout, pdf_merge::MAX_PAGES, pdf_ops};
use anyhow::{Context, Result, ensure};
use image::RgbaImage;
use lopdf::{Dictionary, Document, Object, ObjectId, Stream, dictionary};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Debug)]
pub struct EditPage {
    /// Source index and one-based page, or None for a blank sheet.
    pub source: Option<(usize, u32)>,
    /// Visible dimensions in points, after the original file's rotation.
    pub size: [f32; 2],
    /// Additional clockwise quarter-turns, applied to the page and its marks.
    pub rotation: u8,
    /// Optional x, y, width, height relative to the visible top left in points.
    /// This is a display crop, never secure redaction.
    pub crop: Option<[f32; 4]>,
    pub marks: Vec<Mark>,
}

#[derive(Clone, Debug)]
pub struct Mark {
    /// x, y, width, height in the same coordinate system as EditPage::crop.
    /// Lines and arrows may use signed dimensions.
    pub rect: [f32; 4],
    pub color: [u8; 3],
    pub width: f32,
    pub kind: MarkKind,
}

#[derive(Clone, Debug)]
pub enum MarkKind {
    Text {
        text: String,
        size: f32,
    },
    Image(Arc<RgbaImage>),
    /// Each stroke is a list of points normalized within the bounding rect.
    Ink(Vec<Vec<[f32; 2]>>),
    Highlight,
    Rectangle,
    Ellipse,
    Line,
    Arrow,
}

/// Unkerned PDF advance for the longest line, using the same face as export.
pub fn text_width(text: &str, size: f32) -> f32 {
    let Ok(font) = page_layout::font_bytes() else {
        return 0.0;
    };
    let Ok(face) = ttf_parser::Face::parse(font, 0) else {
        return 0.0;
    };
    let scale = size / f32::from(face.units_per_em());
    text.lines()
        .map(|line| {
            line.chars()
                .map(|c| {
                    face.glyph_index(c)
                        .and_then(|gid| face.glyph_hor_advance(gid))
                        .map_or(size, |advance| f32::from(advance) * scale)
                })
                .sum::<f32>()
        })
        .fold(0.0, f32::max)
}

fn invalid() -> &'static str {
    tr(
        "Dimensioni o coordinate PDF non valide",
        "Invalid PDF dimensions or coordinates",
    )
}

fn bounds(doc: &Document, page: &Dictionary, key: &[u8]) -> Result<[f32; 4]> {
    let values = page.get_deref(key, doc)?.as_array()?;
    ensure!(values.len() == 4, invalid());
    let mut coords = [0.0; 4];
    for (out, value) in coords.iter_mut().zip(values) {
        *out = doc.dereference(value)?.1.as_float()?;
        ensure!(out.is_finite(), invalid());
    }
    let [x, y, a, b] = coords;
    Ok([x.min(a), y.min(b), x.max(a), y.max(b)])
}

/// Map an annotation from default user space to visible page points, including
/// inherited rotation, crop origin and UserUnit. Hidden widgets have no target.
pub(crate) fn widget_bounds(
    doc: &Document,
    page: &Dictionary,
    widget: &Dictionary,
) -> Option<[f32; 4]> {
    let flags = widget
        .get_deref(b"F", doc)
        .and_then(Object::as_i64)
        .unwrap_or(0);
    if flags & (1 | 2 | 32) != 0 {
        return None;
    }
    let geo = Geometry::read(doc, page).ok()?;
    let [a, b, c, d, e, f] = geo.matrix;
    let det = a * d - b * c;
    let inverse = |x: f32, y: f32| {
        (
            (d * (x - e) - c * (y - f)) / det,
            (a * (y - f) - b * (x - e)) / det,
        )
    };
    let [x, y, u, v] = bounds(doc, widget, b"Rect").ok()?;
    let (x, y) = inverse(x, y);
    let (u, v) = inverse(u, v);
    let left = x.min(u).max(0.);
    let top = y.min(v).max(0.);
    let width = x.max(u).min(geo.size[0]) - left;
    let height = y.max(v).min(geo.size[1]) - top;
    (width > 0. && height > 0.).then_some([left, top, width, height])
}

struct Geometry {
    size: [f32; 2],
    turns: u8,
    /// PDF affine transform from visible top-left points into default user space.
    matrix: [f32; 6],
}

impl Geometry {
    fn read(doc: &Document, page: &Dictionary) -> Result<Self> {
        let [mut x, mut y, mut a, mut b] = bounds(doc, page, b"MediaBox")?;
        if page.has(b"CropBox") {
            let [u, v, w, h] = bounds(doc, page, b"CropBox")?;
            x = x.max(u);
            y = y.max(v);
            a = a.min(w);
            b = b.min(h);
        }
        let angle = if page.has(b"Rotate") {
            page.get_deref(b"Rotate", doc)?.as_i64()?
        } else {
            0
        };
        ensure!(angle % 90 == 0, invalid());
        let turns = (angle.rem_euclid(360) / 90) as u8;
        let unit = if page.has(b"UserUnit") {
            page.get_deref(b"UserUnit", doc)?.as_float()?
        } else {
            1.0
        };
        ensure!(
            unit.is_finite() && unit > 0.0 && unit <= 75_000.0,
            invalid()
        );
        let s = unit.recip();
        let mut size = [(a - x) * unit, (b - y) * unit];
        ensure!(
            size.iter()
                .all(|n| n.is_finite() && *n > 0.0 && *n <= 1_000_000.0),
            invalid()
        );
        if turns % 2 == 1 {
            size.swap(0, 1);
        }
        let matrix = match turns {
            0 => [s, 0., 0., -s, x, b],
            1 => [0., s, s, 0., x, y],
            2 => [-s, 0., 0., s, a, y],
            _ => [0., -s, -s, 0., a, b],
        };
        Ok(Self {
            size,
            turns,
            matrix,
        })
    }

    fn crop(&self, [x, y, w, h]: [f32; 4]) -> Result<Vec<Object>> {
        ensure!(
            x >= 0.
                && y >= 0.
                && w > 0.
                && h > 0.
                && x + w <= self.size[0] + 0.01
                && y + h <= self.size[1] + 0.01,
            invalid()
        );
        let [a, b, c, d, e, f] = self.matrix;
        let point = |u, v| (a * u + c * v + e, b * u + d * v + f);
        let (left, top) = point(x, y);
        let (right, bottom) = point(x + w, y + h);
        Ok(vec![
            left.min(right).into(),
            top.min(bottom).into(),
            left.max(right).into(),
            top.max(bottom).into(),
        ])
    }
}

/// Load a document for editing. Merge and split deliberately continue to use
/// the stricter static-page checks. An AcroForm needs its original catalog.
fn read(path: &Path) -> Result<(Document, Vec<pdf_ops::Page>, bool)> {
    let (_, doc, _) = pdf_ops::load(path)?;
    let pages = pdf_ops::pages(&doc)?;
    let mut interactive = false;
    let mut has_tree = false;
    if doc.catalog()?.has(b"AcroForm") {
        let form = doc.catalog()?.get_deref(b"AcroForm", &doc)?.as_dict()?;
        ensure!(
            !form.has(b"XFA"),
            tr(
                "I moduli XFA dinamici non sono supportati. Usa una versione AcroForm.",
                "Dynamic XFA forms are unsupported. Use an AcroForm version."
            )
        );
        if form.has(b"Fields") {
            has_tree = true;
            let fields = form.get_deref(b"Fields", &doc)?.as_array()?;
            for field in fields {
                let d = doc.dereference(field)?.1.as_dict()?;
                ensure!(
                    d.has(b"FT") || d.has(b"Kids"),
                    tr(
                        "Struttura del modulo PDF non valida.",
                        "Invalid PDF form structure."
                    )
                );
            }
            interactive = !fields.is_empty();
        }
    }
    for (_, page) in &pages {
        if let Ok(annotations) = page.get_deref(b"Annots", &doc) {
            for annotation in annotations.as_array()? {
                let dict = doc.dereference(annotation)?.1.as_dict()?;
                if dict
                    .get(b"Subtype")
                    .and_then(Object::as_name)
                    .is_ok_and(|s| s == b"Widget")
                {
                    ensure!(
                        has_tree,
                        tr(
                            "Il PDF contiene campi senza un modulo AcroForm valido.",
                            "The PDF contains widgets without a valid AcroForm tree."
                        )
                    );
                    interactive = true;
                }
            }
        }
    }
    Ok((doc, pages, interactive))
}

pub fn inspect_document(path: &Path, source: usize) -> Result<(Vec<EditPage>, bool)> {
    let (doc, pages, interactive) = read(path)?;
    let edits = pages
        .iter()
        .enumerate()
        .map(|(i, (_, page))| {
            Ok(EditPage {
                source: Some((source, i as u32 + 1)),
                size: Geometry::read(&doc, page)?.size,
                rotation: 0,
                crop: None,
                marks: Vec::new(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((edits, interactive))
}

pub fn inspect(path: &Path, source: usize) -> Result<Vec<EditPage>> {
    Ok(inspect_document(path, source)?.0)
}

/// Apply a set of edits to a private, independently reopenable snapshot.
/// This is also the input to the renderer, so previews use the actual PDF.
pub fn revision(
    path: &Path,
    change: impl FnOnce(&mut Document) -> Result<()>,
) -> Result<tempfile::NamedTempFile> {
    let (mut doc, pages, interactive) = read(path)?;
    change(&mut doc)?;
    doc.prune_objects();
    let mut file = tempfile::Builder::new().suffix(".pdf").tempfile()?;
    doc.save_to(file.as_file_mut())?;
    let (_, after, still_interactive) = read(file.path())?;
    ensure!(
        pages.len() == after.len() && interactive == still_interactive,
        tr(
            "La modifica ha alterato la struttura del PDF. Nessuna modifica applicata.",
            "The edit changed the PDF structure. No changes were applied."
        )
    );
    Ok(file)
}

/// A shared font and shared image objects keep duplicated pages inexpensive.
struct Assets {
    font: Option<page_layout::OverlayFont>,
    images: HashMap<*const RgbaImage, ObjectId>,
}

fn image_object(doc: &mut Document, image: &RgbaImage) -> Result<ObjectId> {
    let (w, h) = image.dimensions();
    ensure!(
        w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 24_000_000,
        tr(
            "Immagine non valida o superiore a 24 megapixel",
            "Invalid image or more than 24 megapixels"
        )
    );
    let mut dict = dictionary! {
        "Type" => "XObject", "Subtype" => "Image", "Width" => w as i64, "Height" => h as i64,
        "BitsPerComponent" => 8, "ColorSpace" => "DeviceRGB",
    };
    if image.pixels().any(|p| p[3] < 255) {
        let mut mask = dict.clone();
        mask.set("ColorSpace", "DeviceGray");
        let alpha = image.pixels().map(|p| p[3]).collect();
        dict.set("SMask", doc.add_object(Stream::new(mask, alpha)));
    }
    let rgb = image.pixels().flat_map(|p| [p[0], p[1], p[2]]).collect();
    Ok(doc.add_object(Stream::new(dict, rgb)))
}

fn draw_ellipse(stream: &mut String, [x, y, w, h]: [f32; 4]) -> Result<()> {
    // Four cubic segments, with tangents at the axis extrema.
    let (rx, ry) = (w * 0.5, h * 0.5);
    let (cx, cy) = (x + rx, y + ry);
    let (dx, dy) = (rx * 0.552_284_8, ry * 0.552_284_8);
    let (r, b) = (x + w, y + h);
    writeln!(stream, "{r} {cy} m")?;
    for [a, b, c, d, e, f] in [
        [r, cy + dy, cx + dx, b, cx, b],
        [cx - dx, b, x, cy + dy, x, cy],
        [x, cy - dy, cx - dx, y, cx, y],
        [cx + dx, y, r, cy - dy, r, cy],
    ] {
        writeln!(stream, "{a} {b} {c} {d} {e} {f} c")?;
    }
    writeln!(stream, "s")?;
    Ok(())
}

fn draw_line(stream: &mut String, mark: &Mark) -> Result<()> {
    let [x, y, w, h] = mark.rect;
    let (a, b) = (x + w, y + h);
    writeln!(stream, "{x} {y} m {a} {b} l S")?;
    let length = w.hypot(h);
    if matches!(mark.kind, MarkKind::Arrow) && length > 0.0 {
        let head = (0.4 * length).min((mark.width * 4.).max(8.));
        let (dx, dy) = (w / length * head, h / length * head);
        writeln!(
            stream,
            "{} {} m {a} {b} l {} {} l S",
            a - dx + 0.45 * dy,
            b - dy - 0.45 * dx,
            a - dx - 0.45 * dy,
            b - dy + 0.45 * dx
        )?;
    }
    Ok(())
}

fn write_text_line(
    stream: &mut String,
    codes: &BTreeMap<char, u16>,
    line: &str,
    x: f32,
    baseline: f32,
) -> Result<()> {
    write!(stream, "1 0 0 -1 {x} {baseline} Tm <")?;
    // Only hex-encoded CIDs ever enter the PDF syntax.
    for character in line.chars() {
        write!(stream, "{:04X}", codes[&character])?;
    }
    writeln!(stream, "> Tj")?;
    Ok(())
}

fn overlay(doc: &mut Document, page: &EditPage, assets: &mut Assets) -> Result<ObjectId> {
    let mut stream = String::new();
    let mut resources = Dictionary::new();
    let mut images = Dictionary::new();
    for mark in &page.marks {
        let [x, y, w, h] = mark.rect;
        ensure!(
            mark.rect
                .iter()
                .all(|n| n.is_finite() && n.abs() <= 2_000_000.0)
                && mark.width.is_finite()
                && (0.0..=10_000.0).contains(&mark.width),
            invalid()
        );
        let [r, g, b] = mark.color.map(|c| f32::from(c) / 255.);
        writeln!(
            stream,
            "q {r} {g} {b} RG {r} {g} {b} rg {} w 1 J 1 j",
            mark.width
        )?;
        match &mark.kind {
            MarkKind::Text { text, size } => {
                ensure!(
                    size.is_finite() && *size > 0.0 && *size <= 10_000.,
                    invalid()
                );
                if let Some((font, codes)) = &assets.font {
                    resources.set("Font", dictionary! {"F" => *font});
                    writeln!(stream, "BT /F {size} Tf")?;
                    for (i, line) in text.lines().enumerate() {
                        let baseline = y + (i as f32 * 1.2 + 0.9) * size;
                        write_text_line(&mut stream, codes, line, x, baseline)?;
                    }
                    writeln!(stream, "ET")?;
                }
            }
            MarkKind::Image(image) => {
                ensure!(w > 0. && h > 0., invalid());
                let key = Arc::as_ptr(image);
                let id = if let Some(id) = assets.images.get(&key) {
                    *id
                } else {
                    let id = image_object(doc, image)?;
                    assets.images.insert(key, id);
                    id
                };
                let name = format!("Im{}", id.0);
                writeln!(stream, "{w} 0 0 {} {x} {} cm /{name} Do", -h, y + h)?;
                images.set(name, id);
            }
            MarkKind::Highlight => {
                resources.set(
                    "ExtGState",
                    dictionary! {"Highlight"=>dictionary!{"Type"=>"ExtGState","ca"=>0.35_f32}},
                );
                writeln!(stream, "/Highlight gs {x} {y} {w} {h} re f")?;
            }
            MarkKind::Rectangle => writeln!(stream, "{x} {y} {w} {h} re S")?,
            MarkKind::Ellipse => draw_ellipse(&mut stream, mark.rect)?,
            MarkKind::Line | MarkKind::Arrow => draw_line(&mut stream, mark)?,
            MarkKind::Ink(strokes) => {
                ensure!(
                    strokes.iter().map(Vec::len).sum::<usize>() <= 1_000_000,
                    tr("Disegno troppo complesso", "Drawing is too complex")
                );
                for stroke in strokes.iter().filter(|s| !s.is_empty()) {
                    for (i, [u, v]) in stroke.iter().copied().enumerate() {
                        ensure!(
                            (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v),
                            invalid()
                        );
                        writeln!(
                            stream,
                            "{} {} {}",
                            x + w * u,
                            y + h * v,
                            if i == 0 { "m" } else { "l" }
                        )?;
                    }
                    if let [[u, v]] = stroke.as_slice() {
                        writeln!(stream, "{} {} l", x + w * u, y + h * v)?;
                    }
                    writeln!(stream, "S")?;
                }
            }
        }
        writeln!(stream, "Q")?;
    }
    if !images.is_empty() {
        resources.set("XObject", images);
    }
    Ok(overlay_form(doc, page.size, resources, stream))
}

fn overlay_form(
    doc: &mut Document,
    [w, h]: [f32; 2],
    resources: Dictionary,
    stream: String,
) -> ObjectId {
    doc.add_object(Stream::new(
        dictionary! {
            "Type"=>"XObject", "Subtype"=>"Form", "BBox"=>vec![0.into(),0.into(),w.into(),h.into()],
            "Resources"=>resources,
        },
        stream.into_bytes(),
    ))
}

fn add_overlay(
    doc: &mut Document,
    page: &mut Dictionary,
    geometry: &Geometry,
    form: ObjectId,
) -> Result<()> {
    // Clone only the resource dictionaries we change. A page may inherit them
    // from its ancestors or share them with any number of unedited siblings.
    let mut resources = page.get_deref(b"Resources", doc)?.as_dict()?.clone();
    let mut objects = if resources.has(b"XObject") {
        resources.get_deref(b"XObject", doc)?.as_dict()?.clone()
    } else {
        Dictionary::new()
    };
    let mut name = String::from("CH");
    while objects.has(name.as_bytes()) {
        name.push('_');
    }
    objects.set(name.as_bytes(), form);
    resources.set("XObject", objects);
    page.set("Resources", resources);

    // Isolate the old graphics state without decoding its content streams.
    let mut contents = Vec::new();
    contents.push(Object::Reference(
        doc.add_object(Stream::new(dictionary! {}, b"q\n".to_vec())),
    ));
    if let Ok(source) = page.get(b"Contents") {
        match doc.dereference(source)?.1 {
            Object::Array(items) => contents.extend_from_slice(items),
            Object::Null => (),
            _ => contents.push(source.clone()),
        }
    }
    let [a, b, c, d, e, f] = geometry.matrix;
    let end = format!("\nQ\nq {a} {b} {c} {d} {e} {f} cm /{name} Do Q\n");
    contents.push(Object::Reference(
        doc.add_object(Stream::new(dictionary! {}, end.into_bytes())),
    ));
    page.set("Contents", contents);
    Ok(())
}

/// Replace only edited OCR lines in the original page's visible coordinates.
/// The white masks conceal scanned pixels visually; this is not redaction.
pub fn apply_ocr(
    doc: &mut Document,
    page: u32,
    lines: &[crate::pdf_ocr::Line],
    changes: &BTreeMap<usize, String>,
) -> Result<()> {
    let (id, mut dict) = pdf_ops::pages(doc)?
        .into_iter()
        .nth(page.checked_sub(1).context(invalid())? as usize)
        .context(tr("Pagina mancante", "Page not found"))?;
    let geometry = Geometry::read(doc, &dict)?;
    let mut edits = Vec::new();
    for (&index, text) in changes {
        let line = lines
            .get(index)
            .context(tr("Riga OCR mancante", "OCR line not found"))?;
        if *text == line.text {
            continue;
        }
        geometry.crop(line.rect)?;
        ensure!(
            !text.chars().any(char::is_control),
            tr(
                "Inserisci una sola riga di testo.",
                "Enter a single line of text."
            )
        );
        edits.push((line.rect, text.as_str()));
    }
    if edits.is_empty() {
        return Ok(());
    }

    // Paint all the backgrounds before the text so adjacent masks cannot
    // obscure a replacement when Tesseract detects overlapping line boxes.
    let mut stream = String::from("1 g\n");
    for &([x, y, w, h], _) in &edits {
        // Raster resampling can leave a thin fringe outside the OCR ink box.
        let bleed = (h * 0.07).min(0.85);
        let left = (x - bleed).max(0.);
        let top = (y - bleed).max(0.);
        let width = (x + w + bleed).min(geometry.size[0]) - left;
        let height = (y + h + bleed).min(geometry.size[1]) - top;
        writeln!(stream, "{left} {top} {width} {height} re f")?;
    }
    let mut resources = Dictionary::new();
    if let Some((font, codes)) =
        page_layout::overlay_font(doc, edits.iter().flat_map(|(_, text)| text.chars()))?
    {
        resources.set("Font", dictionary! {"F" => font});
        let face = ttf_parser::Face::parse(page_layout::font_bytes()?, 0).map_err(|_| {
            anyhow::anyhow!(tr("Font PDF non leggibile", "The PDF font cannot be read"))
        })?;
        let em = f32::from(face.units_per_em());
        stream.push_str("0 g\n");
        for ([x, y, w, h], text) in edits {
            if text.is_empty() {
                continue;
            }
            // OCR boxes bound the actual ink, not the font's full line height.
            // Include accents, descenders and glyphs extending past the advance.
            let mut advance = 0_f32;
            let (mut left, mut right, mut bottom, mut top) = (0_f32, 0_f32, 0_f32, em * 0.65);
            for c in text.chars() {
                let gid = face.glyph_index(c).context(invalid())?;
                if let Some(b) = face.glyph_bounding_box(gid) {
                    left = left.min(advance + f32::from(b.x_min));
                    right = right.max(advance + f32::from(b.x_max));
                    bottom = bottom.min(f32::from(b.y_min));
                    top = top.max(f32::from(b.y_max));
                }
                advance += f32::from(face.glyph_hor_advance(gid).context(invalid())?);
            }
            let scale = (w / (right.max(advance) - left))
                .min(h / (top - bottom))
                .min(10_000. / em);
            let size = scale * em;
            let baseline = y + (h + (top + bottom) * scale) * 0.5;
            writeln!(stream, "BT /F {size} Tf")?;
            write_text_line(&mut stream, &codes, text, x - left * scale, baseline)?;
            stream.push_str("ET\n");
        }
    }
    let form = overlay_form(doc, geometry.size, resources, stream);
    add_overlay(doc, &mut dict, &geometry, form)?;
    doc.objects.insert(id, Object::Dictionary(dict));
    Ok(())
}

/// Import each distinct requested page once, dropping links to omitted pages.
/// Preserve an unedited dictionary for each, so edits to copies never accumulate.
struct Imported {
    originals: BTreeMap<(usize, u32), pdf_ops::Page>,
    original_order: Option<Vec<ObjectId>>,
}

fn import(doc: &mut Document, sources: &[PathBuf], pages: &[EditPage]) -> Result<Imported> {
    let mut selection = BTreeMap::<usize, BTreeSet<u32>>::new();
    for (source, number) in pages.iter().filter_map(|page| page.source) {
        selection.entry(source).or_default().insert(number);
    }
    let mut originals = BTreeMap::new();
    let missing = tr(
        "Pagina o sorgente PDF non valida",
        "Invalid PDF page or source",
    );
    for (index, numbers) in selection {
        let (source, all, interactive) = read(sources.get(index).context(missing)?)?;
        // Keeping every page exactly once lets us retain field IDs, widgets,
        // shared resources and the original document catalog without remapping.
        if numbers.len() == pages.len()
            && numbers.len() == all.len()
            && numbers.iter().copied().eq(1..=all.len() as u32)
        {
            let original_order = all.iter().map(|(id, _)| *id).collect();
            originals.extend(
                numbers
                    .into_iter()
                    .zip(all)
                    .map(|(n, page)| ((index, n), page)),
            );
            *doc = source;
            return Ok(Imported {
                originals,
                original_order: Some(original_order),
            });
        }
        ensure!(
            !interactive,
            tr(
                "Per mantenere compilabile il modulo, conserva tutte le pagine una sola volta e non unire altri PDF.",
                "To keep the form interactive, include each page exactly once and do not merge other PDFs."
            )
        );
        let mut selected = Vec::with_capacity(numbers.len());
        for number in &numbers {
            ensure!(*number != 0, missing);
            selected.push(all.get(*number as usize - 1).context(missing)?.clone());
        }
        let mut part = pdf_ops::rebuild(&source, &selected)?;
        doc.max_id
            .checked_add(u32::try_from(part.objects.len())?)
            .and_then(|n| n.checked_add(2))
            .context(missing)?;
        part.renumber_objects_with(doc.max_id + 1);
        let ids = part.get_pages();
        ensure!(ids.len() == numbers.len(), missing);
        for (number, id) in numbers.into_iter().zip(ids.into_values()) {
            originals.insert((index, number), (id, part.get_dictionary(id)?.clone()));
        }
        doc.max_id = part.max_id;
        doc.objects.extend(part.objects);
    }
    Ok(Imported {
        originals,
        original_order: None,
    })
}

fn duplicate(doc: &mut Document, page: &mut Dictionary) -> Result<ObjectId> {
    let id = doc.new_object_id();
    if page.has(b"Annots") {
        let annotations = page.get_deref(b"Annots", doc)?.as_array()?.clone();
        let mut copies = Vec::with_capacity(annotations.len());
        for annotation in annotations {
            let mut copy = doc.dereference(&annotation)?.1.as_dict()?.clone();
            copy.set("P", id);
            copies.push(Object::Reference(doc.add_object(copy)));
        }
        page.set("Annots", copies);
    }
    Ok(id)
}

fn build(sources: &[PathBuf], pages: &[EditPage]) -> Result<Document> {
    ensure!(
        !pages.is_empty() && pages.len() <= MAX_PAGES,
        crate::trf!(
            "Seleziona da 1 a {MAX_PAGES} pagine",
            "Select 1 to {MAX_PAGES} pages"
        )
    );
    let mut doc = Document::with_version("1.7");
    let Imported {
        originals,
        original_order,
    } = import(&mut doc, sources, pages)?;
    let text = pages
        .iter()
        .flat_map(|p| &p.marks)
        .filter_map(|m| match &m.kind {
            MarkKind::Text { text, .. } => Some(text.as_str()),
            _ => None,
        });
    let mut assets = Assets {
        font: page_layout::overlay_font(&mut doc, text.flat_map(str::lines).flat_map(str::chars))?,
        images: HashMap::new(),
    };
    let mut used = BTreeSet::new();
    let mut ids = Vec::with_capacity(pages.len());
    for edit in pages {
        let (id, mut page) = if let Some(key) = edit.source {
            let (id, mut page) = originals[&key].clone();
            let id = if used.insert(id) {
                id
            } else {
                duplicate(&mut doc, &mut page)?
            };
            (id, page)
        } else {
            let [w, h] = edit.size;
            (
                doc.new_object_id(),
                dictionary! {
                    "Type"=>"Page","MediaBox"=>vec![0.into(),0.into(),w.into(),h.into()],
                    "Resources"=>dictionary!{},
                },
            )
        };
        let geometry = Geometry::read(&doc, &page)?;
        ensure!(geometry.size == edit.size && edit.rotation < 4, invalid());
        page.set(
            "Rotate",
            i64::from((geometry.turns + edit.rotation) % 4) * 90,
        );
        if let Some(crop) = edit.crop {
            page.set("CropBox", geometry.crop(crop)?);
        }
        if !edit.marks.is_empty() {
            let form = overlay(&mut doc, edit, &mut assets)?;
            add_overlay(&mut doc, &mut page, &geometry, form)?;
        }
        doc.objects.insert(id, Object::Dictionary(page));
        ids.push(id);
    }
    if let Some(order) = original_order {
        if ids != order {
            // The page dictionaries already carry their inherited attributes.
            // Replace only the page tree, keeping the AcroForm and its widgets.
            let root = doc.add_object(dictionary! {
                "Type" => "Pages", "Count" => ids.len() as i64,
                "Kids" => ids.iter().copied().map(Object::Reference).collect::<Vec<_>>()
            });
            for id in &ids {
                doc.get_object_mut(*id)?.as_dict_mut()?.set("Parent", root);
            }
            doc.catalog_mut()?.set("Pages", root);
        }
    } else {
        pdf_ops::attach_pages(&mut doc, &ids)?;
    }
    doc.prune_objects();
    doc.compress();
    Ok(doc)
}

/// Publish exactly the chosen name, atomically refusing existing destinations.
pub fn save(sources: &[PathBuf], pages: &[EditPage], output: &Path) -> Result<()> {
    ensure!(
        output
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("pdf")),
        tr(
            "Scegli un nome con estensione .pdf",
            "Choose a name ending in .pdf"
        )
    );
    let mut doc = build(sources, pages)?;
    let parent = output
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    doc.save_to(file.as_file_mut())?;
    file.as_file().sync_all()?;
    file.persist_noclobber(output)
        .map_err(|e| e.error)
        .context(tr(
            "Impossibile salvare il PDF. Scegli un nome libero in una cartella scrivibile.",
            "Unable to save the PDF. Choose a new name in a writable folder.",
        ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolPaths;
    use std::{fs, process::Command};

    fn blank(w: f32, h: f32) -> EditPage {
        EditPage {
            source: None,
            size: [w, h],
            rotation: 0,
            crop: None,
            marks: vec![],
        }
    }

    fn mark(kind: MarkKind, rect: [f32; 4]) -> Mark {
        Mark {
            kind,
            rect,
            width: 2.,
            color: [0, 0, 150],
        }
    }

    fn fixture() -> Result<Document> {
        let mut doc = Document::with_version("1.7");
        let original = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 rg 150 110 10 10 re f 1 0 0 1 100 100 cm".to_vec(),
        ));
        let contents = doc.add_object(vec![Object::Reference(original)]);
        let objects = doc.add_object(dictionary! {"CH"=>original});
        let mut ids = Vec::new();
        for angle in [0, 90, 180, -90] {
            ids.push(
                doc.add_object(dictionary! {"Type"=>"Page", "Rotate"=>angle, "Contents"=>contents}),
            );
        }
        pdf_ops::attach_pages(&mut doc, &ids)?;
        let parent = doc.get_dictionary(ids[0])?.get(b"Parent")?.as_reference()?;
        let inherited = doc.get_object_mut(parent)?.as_dict_mut()?;
        inherited.set("MediaBox", vec![0.into(), 0.into(), 320.into(), 250.into()]);
        inherited.set(
            "CropBox",
            vec![10.into(), 20.into(), 310.into(), 220.into()],
        );
        inherited.set("Resources", dictionary! {"XObject"=>objects});
        Ok(doc)
    }

    #[test]
    fn ocr_replaces_only_changed_lines_on_a_rotated_scan() -> Result<()> {
        use crate::pdf_ocr::Line;
        let mut doc = fixture()?;
        let lines = [
            Line {
                text: "Citta".into(),
                rect: [20., 30., 50., 18.],
            },
            Line {
                text: "Rimuovi".into(),
                rect: [88., 135., 16., 20.],
            },
            Line {
                text: "Uguale".into(),
                rect: [40., 75., 65., 15.],
            },
        ];
        let before = doc.objects.len();
        apply_ocr(&mut doc, 2, &lines, &BTreeMap::from([(2, "Uguale".into())]))?;
        assert_eq!(doc.objects.len(), before);
        assert!(
            apply_ocr(
                &mut doc,
                2,
                &lines,
                &BTreeMap::from([(0, "\u{10ffff}".into())])
            )
            .is_err()
        );
        assert_eq!(doc.objects.len(), before);

        let edits = BTreeMap::from([
            (0, "Città €".into()),
            (1, String::new()),
            (2, "Uguale".into()),
        ]);
        apply_ocr(&mut doc, 2, &lines, &edits)?;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("ocr.pdf");
        doc.save(&path)?;
        let doc = Document::load(&path)?;
        let runs = crate::pdf_text::inspect(&doc, 2)?;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "Città €");
        assert!(text_width(&runs[0].text, runs[0].size) <= 50.01);
        assert!(crate::pdf_text::inspect(&doc, 1)?.is_empty());
        if let Some(tool) = ToolPaths::discover().pdftoppm {
            let output = Command::new(tool)
                .args(["-cropbox", "-png", "-r", "72", "-f", "2", "-singlefile"])
                .arg(&path)
                .arg(dir.path().join("page"))
                .output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let image = image::open(dir.path().join("page.png"))?.to_rgb8();
            // The original blue square on page two falls under the deleted line.
            assert_eq!(image.get_pixel(95, 145).0, [255, 255, 255]);
            assert!((30..48).any(|y| (20..70).any(|x| image.get_pixel(x, y)[0] < 100)));
        }
        Ok(())
    }

    #[test]
    fn crop_all_rotations_and_reorder_independent_copies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source.pdf");
        let second = dir.path().join("second.pdf");
        fixture()?.save(&source)?;
        save(&[], &[blank(345., 456.)], &second)?;
        let mut edits = inspect(&source, 0)?;
        let original = edits[1].clone();
        for (index, edit) in edits.iter_mut().enumerate() {
            assert_eq!(
                edit.size,
                if index % 2 == 0 {
                    [300., 200.]
                } else {
                    [200., 300.]
                }
            );
            edit.crop = Some([10., 20., 80., 60.]);
            edit.rotation = 1;
            edit.marks
                .push(mark(MarkKind::Rectangle, [11., 21., 20., 30.]));
        }
        edits.push(inspect(&second, 1)?.remove(0));
        edits.insert(0, blank(100., 110.));
        edits.push(original);
        let out = dir.path().join("export.pdf");
        save(&[source, second], &edits, &out)?;
        let result = inspect(&out, 0)?;
        assert_eq!(result.len(), 7);
        assert_eq!(result[0].size, [100., 110.]);
        assert_eq!(result[5].size, [345., 456.]);
        assert_eq!(result[6].size, [200., 300.]);
        let doc = Document::load(&out)?;
        let ids = doc.get_pages();
        let expected = [
            [20., 140., 100., 200.],
            [30., 30., 90., 110.],
            [220., 40., 300., 100.],
            [230., 130., 290., 210.],
        ];
        for (index, rect) in expected.iter().enumerate() {
            assert_eq!(result[index + 1].size, [60., 80.]);
            let id = ids[&(index as u32 + 2)];
            assert_eq!(bounds(&doc, doc.get_dictionary(id)?, b"CropBox")?, *rect);
            let content = String::from_utf8(doc.get_page_content(id)?)?;
            assert!(content.contains("150 110 10 10 re f"));
            assert!(content.contains("/CH_ Do"));
        }
        assert_ne!(ids[&3], ids[&7]);
        assert!(!String::from_utf8(doc.get_page_content(ids[&7])?)?.contains(" Do"));
        Ok(())
    }

    #[test]
    fn extracting_drops_links_to_removed_pages_and_reparents_annotations() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source.pdf");
        let mut doc = fixture()?;
        let ids = doc.get_pages();
        let link = doc.add_object(dictionary! {
            "Type"=>"Annot","Subtype"=>"Link","P"=>ids[&2],
            "Rect"=>vec![10.into(),20.into(),60.into(),70.into()],
            "Dest"=>vec![Object::Reference(ids[&1]),Object::Name(b"Fit".to_vec())],
        });
        doc.get_object_mut(ids[&2])?
            .as_dict_mut()?
            .set("Annots", vec![Object::Reference(link)]);
        doc.save(&source)?;
        let page = inspect(&source, 0)?.remove(1);
        let extracted = build(&[source], &[page.clone(), page])?;
        assert_eq!(extracted.get_pages().len(), 2);
        for id in extracted.get_pages().into_values() {
            let annotation = &extracted.get_dictionary(id)?.get(b"Annots")?.as_array()?[0];
            let dict = extracted.dereference(annotation)?.1.as_dict()?;
            assert_eq!(dict.get(b"P")?.as_reference()?, id);
            assert!(!dict.has(b"Dest"));
        }
        Ok(())
    }

    #[test]
    fn rejects_bad_edits_signatures_and_malformed_forms_without_overwriting() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("prior.pdf");
        fs::write(&output, b"unchanged")?;
        let page = blank(100., 120.);
        assert!(save(&[], std::slice::from_ref(&page), &output).is_err());
        assert_eq!(fs::read(&output)?, b"unchanged");
        let input = dir.path().join("input.pdf");
        assert!(save(&[], &[], &input).is_err());
        for crop in [
            [-1., 0., 1., 1.],
            [0., 0., 101., 1.],
            [0., 0., f32::NAN, 1.],
        ] {
            let mut edit = page.clone();
            edit.crop = Some(crop);
            assert!(save(&[], &[edit], &input).is_err());
        }
        assert!(!input.exists());
        let mut doc = fixture()?;
        doc.catalog_mut()?.set(
            "AcroForm",
            dictionary! {"Fields"=>vec![Object::Dictionary(dictionary!{})]},
        );
        doc.save(&input)?;
        assert!(inspect(&input, 0).is_err());
        let mut doc = fixture()?;
        doc.catalog_mut()?
            .set("Perms", dictionary! {"DocMDP"=>dictionary!{"Type"=>"Sig"}});
        doc.save(&input)?;
        assert!(inspect(&input, 0).is_err());
        let mut doc = fixture()?;
        let page_id = doc.get_pages()[&1];
        doc.get_object_mut(page_id)?.as_dict_mut()?.set(
            "Annots",
            vec![Object::Dictionary(dictionary! {"Subtype"=>"Widget"})],
        );
        doc.save(&input)?;
        assert!(inspect(&input, 0).is_err());
        Ok(())
    }

    #[test]
    fn poppler_renders_marks_on_original_rotations_and_extracts_unicode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source.pdf");
        fixture()?.save(&source)?;
        let mut pages = inspect(&source, 0)?;
        let image = Arc::new(RgbaImage::from_fn(2, 2, |_, y| {
            if y == 0 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([255, 0, 0, 0])
            }
        }));
        for page in &mut pages {
            page.marks = vec![
                mark(MarkKind::Image(Arc::clone(&image)), [10., 10., 40., 40.]),
                mark(
                    MarkKind::Text {
                        text: "Caffè già €\n(seconda)".into(),
                        size: 14.,
                    },
                    [60., 10., 100., 40.],
                ),
                mark(MarkKind::Highlight, [60., 10., 64., 15.]),
                mark(
                    MarkKind::Ink(vec![vec![[0., 0.], [0.5, 1.], [1., 0.]]]),
                    [10., 60., 40., 20.],
                ),
                mark(MarkKind::Ellipse, [60., 60., 30., 20.]),
                mark(MarkKind::Arrow, [135., 65., -35., 12.]),
                mark(MarkKind::Line, [10., 90., 40., 0.]),
            ];
        }
        let output = dir.path().join("edited.pdf");
        save(&[source], &pages, &output)?;
        let doc = Document::load(&output)?;
        assert_eq!(
            doc.objects
                .values()
                .filter(|o| o.as_stream().is_ok_and(|s| s.dict.has(b"SMask")))
                .count(),
            1
        );
        let tools = ToolPaths::discover();
        if let Some(tool) = tools.pdftotext {
            let result = Command::new(tool)
                .args(["-enc", "UTF-8"])
                .arg(&output)
                .arg("-")
                .output()?;
            assert!(result.status.success());
            let text = String::from_utf8(result.stdout)?;
            assert_eq!(text.matches("Caffè già €").count(), 4, "{text}");
            assert_eq!(text.matches("(seconda)").count(), 4, "{text}");
        }
        if let Some(tool) = tools.pdftoppm {
            let prefix = dir.path().join("page");
            let result = Command::new(tool)
                .args(["-cropbox", "-png", "-r", "72"])
                .arg(&output)
                .arg(&prefix)
                .output()?;
            let log = String::from_utf8_lossy(&result.stderr);
            assert!(
                result.status.success() && !log.contains("Syntax Error"),
                "{log}"
            );
            for i in 1..=4 {
                let image = image::open(dir.path().join(format!("page-{i}.png")))?.to_rgb8();
                assert_eq!(image.get_pixel(20, 20).0, [255, 0, 0]);
                assert_eq!(image.get_pixel(20, 40).0, [255, 255, 255]);
                assert!(image.get_pixel(30, 79).0[0] < 100);
                assert!(image.get_pixel(65, 11).0[0] < 210);
            }
        }
        Ok(())
    }
}
