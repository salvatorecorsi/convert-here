//! Recognize one immutable source page. Coordinates use the same visible,
//! top-left page space as the PDF editor, before any additional user rotation.
use crate::{engine, i18n::tr, ocr, tools::ToolPaths};
use anyhow::{Context, Result, bail, ensure};
use std::{fs::File, io::Read, path::Path, process::Command, sync::atomic::AtomicBool};

const MAX_SIDE: u32 = 4096;
const MAX_TSV: u64 = 8 * 1024 * 1024;
const MAX_LINES: usize = 10_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub text: String,
    /// Left edge, top edge, width and height in visible PDF points.
    pub rect: [f32; 4],
}

pub fn recognize(
    path: &Path,
    page: u32,
    size: [f32; 2],
    tools: &ToolPaths,
    language: &str,
    cancel: &AtomicBool,
) -> Result<Vec<Line>> {
    engine::cancelled(cancel)?;
    ocr::validate_language(language)?;
    ensure!(
        (1..=10_000).contains(&page)
            && size
                .iter()
                .all(|v| v.is_finite() && *v > 0. && *v <= 1_000_000.),
        tr("Pagina OCR non valida.", "Invalid OCR page.")
    );
    let tesseract = tools.tesseract.as_deref().context(tr(
        "Installa Tesseract OCR per riconoscere il testo.",
        "Install Tesseract OCR to recognize text.",
    ))?;
    let tessdata = ocr::adjacent_tessdata(tesseract, language)?;
    let renderer = tools.pdftoppm.as_deref().context(tr(
        "Installa Poppler per leggere la pagina PDF.",
        "Install Poppler to read the PDF page.",
    ))?;

    let stage = tempfile::Builder::new()
        .prefix("convert-here-page-")
        .tempdir()?;
    let base = stage.path().join("page");
    let input = base.with_extension("png");
    let longest = size[0].max(size[1]);
    let side = (longest * 300. / 72.).ceil().clamp(64., MAX_SIDE as f32) as u32;
    let mut render = Command::new(renderer);
    render
        .args([
            "-png",
            "-cropbox",
            "-singlefile",
            "-scale-to",
            &side.to_string(),
            "-f",
            &page.to_string(),
            "-l",
            &page.to_string(),
        ])
        .arg(path)
        .arg(base);
    engine::run_process(render, cancel, None, &mut |_| {}).map_err(engine::pdf_error)?;
    engine::cancelled(cancel)?;
    // Read only the PNG header. Passing the original raster to Tesseract avoids
    // allocating a second bitmap and rounding the page scale a second time.
    let pixels = image::image_dimensions(&input)?;
    ensure!(
        (1..=MAX_SIDE + 2).contains(&pixels.0) && (1..=MAX_SIDE + 2).contains(&pixels.1),
        tr(
            "Dimensioni della scansione non valide.",
            "Invalid scan dimensions."
        )
    );
    let dpi = (pixels.0.max(pixels.1) as f32 * 72. / longest)
        .round()
        .clamp(70., 2400.) as u32;

    // Automatic page layout first. Sparse mode can recover isolated labels on
    // forms when the automatic pass reports an empty page.
    for psm in [3, 11] {
        engine::cancelled(cancel)?;
        let output = stage.path().join(format!("recognized-{psm}"));
        let mut command = ocr::tesseract_command(
            &input,
            &output,
            (tesseract, tessdata.as_deref()),
            language,
            psm,
            dpi,
        );
        // The portable bundle stores .traineddata and the configs/tsv file in
        // separate locations. Set the engine parameter directly for both layouts.
        command.args(["-c", "tessedit_create_tsv=1"]);
        let result = engine::run_process(command, cancel, None, &mut |_| {});
        engine::cancelled(cancel)?;
        result.context(tr(
            "Controlla che siano installate le lingue OCR selezionate.",
            "Check that the selected OCR languages are installed.",
        ))?;
        let mut tsv = String::new();
        File::open(output.with_extension("tsv"))
            .context(tr(
                "Tesseract non ha restituito le posizioni del testo.",
                "Tesseract did not return text positions.",
            ))?
            .take(MAX_TSV + 1)
            .read_to_string(&mut tsv)?;
        ensure!(tsv.len() as u64 <= MAX_TSV, too_large());
        let lines = parse(&tsv, size, pixels, cancel)?;
        if !lines.is_empty() {
            return Ok(lines);
        }
    }
    bail!(tr(
        "Nessun testo riconosciuto. Prova un’altra lingua o controlla l’orientamento della scansione.",
        "No text recognized. Try another language or check the scan orientation."
    ))
}

fn too_large() -> &'static str {
    tr(
        "Troppo testo OCR in una sola pagina.",
        "Too much OCR text on one page.",
    )
}

fn parse(
    tsv: &str,
    [width, height]: [f32; 2],
    (px, py): (u32, u32),
    cancel: &AtomicBool,
) -> Result<Vec<Line>> {
    let mut lines: Vec<Line> = Vec::new();
    let mut previous = None;
    for row in tsv.lines() {
        engine::cancelled(cancel)?;
        // Only level 5 contains individual words. The higher levels include
        // whole paragraphs and table borders that must never become edit areas.
        if !row.starts_with("5\t") {
            continue;
        }
        let columns: Vec<_> = row.splitn(12, '\t').collect();
        let invalid = tr("Posizione OCR non valida.", "Invalid OCR location.");
        ensure!(columns.len() == 12, invalid);
        let word = columns[11].trim();
        if word.is_empty() || word.chars().any(char::is_control) {
            continue;
        }
        let key = [columns[1], columns[2], columns[3], columns[4]];
        let mut coords = [0u32; 4];
        for (value, part) in coords.iter_mut().zip(&columns[6..10]) {
            *value = part.parse().context(invalid)?;
        }
        let [left, top, w, h] = coords;
        if w == 0 || h == 0 {
            continue;
        }
        ensure!(
            left < px && top < py && w <= px - left && h <= py - top,
            invalid
        );
        let [x, y, w, h] = coords.map(|v| v as f32);
        if previous == Some(key)
            && let Some(line) = lines.last_mut()
        {
            let [lx, ly, lw, lh] = line.rect;
            let gap = (x - lx - lw).max(lx - x - w);
            // Split wide gaps even when Tesseract assigned adjacent table
            // cells the same line ID. Editing one must not cover the other.
            if gap <= 2.5 * lh.max(h) {
                let (x0, y0) = (lx.min(x), ly.min(y));
                line.rect = [x0, y0, (lx + lw).max(x + w) - x0, (ly + lh).max(y + h) - y0];
                line.text.push(' ');
                line.text.push_str(word);
                continue;
            }
        }
        ensure!(lines.len() < MAX_LINES, too_large());
        previous = Some(key);
        lines.push(Line {
            text: word.to_owned(),
            rect: [x, y, w, h],
        });
    }
    let (sx, sy) = (width / px as f32, height / py as f32);
    for line in &mut lines {
        let [x, y, w, h] = line.rect;
        line.rect = [x * sx, y * sy, w * sx, h * sy];
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_boxes_union_words_keep_accents_and_separate_table_cells() -> Result<()> {
        let rows = concat!(
            "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\r\n",
            "4\t1\t1\t1\t1\t0\t10\t10\t300\t25\t-1\t\r\n",
            "5\t1\t1\t1\t1\t1\t10\t10\t50\t20\t88\tCittà\r\n",
            "5\t1\t1\t1\t1\t2\t65\t12\t60\t22\t92\tvecchia\r\n",
            "5\t1\t1\t1\t1\t3\t220\t12\t50\t22\t99\t2026\r\n",
            "5\t1\t1\t2\t1\t1\t22\t45\t44\t20\t60\tCaffè\r\n",
            "5\t1\t2\t1\t1\t1\t22\t70\t44\t20\t80\tNuovo\r\n"
        );
        let lines = parse(rows, [200., 75.], (400, 100), &AtomicBool::new(false))?;
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].text, "Città vecchia");
        assert_eq!(lines[0].rect, [5., 7.5, 57.5, 18.]);
        assert_eq!(lines[1].text, "2026");
        assert_eq!(lines[2].text, "Caffè");
        assert_eq!(lines[3].text, "Nuovo");
        Ok(())
    }

    #[test]
    fn invalid_boxes_and_cancellation_do_not_return_partial_results() {
        let good = "5\t1\t1\t1\t1\t1\t5\t10\t5\t8\t99\tok\n";
        let cancel = AtomicBool::new(false);
        for bad in ["-1", "NaN", "98", "4294967295"] {
            let rows = format!("{good}5\t1\t1\t1\t1\t2\t{bad}\t10\t5\t8\t99\tx");
            assert!(parse(&rows, [100., 100.], (100, 100), &cancel).is_err());
        }
        assert!(parse(good, [100., 100.], (100, 100), &AtomicBool::new(true)).is_err());
        assert!(
            recognize(
                Path::new("x.pdf"),
                1,
                [10., 10.],
                &ToolPaths::default(),
                "eng",
                &AtomicBool::new(true)
            )
            .is_err()
        );
        assert!(
            recognize(
                Path::new("x.pdf"),
                0,
                [10., 10.],
                &ToolPaths::default(),
                "eng",
                &cancel
            )
            .is_err()
        );
    }

    #[test]
    fn real_ocr_uses_the_requested_cropped_page_and_keeps_source_unchanged() -> Result<()> {
        use crate::pdf_edit::{self, EditPage, Mark, MarkKind};
        let tools = ToolPaths::discover();
        if tools.pdftoppm.is_none() || tools.tesseract.is_none() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("prova è.pdf");
        let blank = EditPage {
            source: None,
            size: [850., 350.],
            rotation: 0,
            crop: None,
            marks: vec![],
        };
        let mut page = blank.clone();
        let rect = [50., 50., 750., 250.];
        page.crop = Some(rect);
        let image = image::load_from_memory(include_bytes!("../tests/fixtures/ocr.png"))?;
        page.marks.push(Mark {
            rect,
            color: [0, 0, 0],
            width: 1.,
            kind: MarkKind::Image(std::sync::Arc::new(image.into_rgba8())),
        });
        pdf_edit::save(&[], &[blank, page], &input)?;
        let original = std::fs::read(&input)?;
        let size = pdf_edit::inspect(&input, 0)?[1].size;
        assert_eq!(size, [750., 250.]);
        let lines = recognize(&input, 2, size, &tools, "eng", &AtomicBool::new(false))?;
        let hello = lines
            .iter()
            .find(|line| line.text.contains("HELLO OCR WORLD"))
            .context("missing title")?;
        let local = lines
            .iter()
            .find(|line| line.text.contains("LOCAL TEXT 12345"))
            .context("missing second line")?;
        assert!(hello.rect[1] < local.rect[1]);
        assert!(lines.iter().all(|line| {
            let [x, y, w, h] = line.rect;
            x >= 0.
                && y >= 0.
                && w > 0.
                && h > 0.
                && x + w <= size[0] + 0.01
                && y + h <= size[1] + 0.01
        }));
        assert_eq!(std::fs::read(input)?, original);
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }
}
