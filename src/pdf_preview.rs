//! Render an immutable PDF snapshot for the editor. Keep Poppler off the UI
//! thread and use the same process isolation as the conversion engine.
use crate::{engine, i18n::tr};
use anyhow::{Result, ensure};
use std::{path::Path, process::Command, sync::atomic::AtomicBool};

pub fn render(
    renderer: &Path,
    input: &Path,
    page: u32,
    side: u32,
    cancel: &AtomicBool,
) -> Result<image::RgbaImage> {
    engine::cancelled(cancel)?;
    ensure!(
        page > 0 && (64..=4096).contains(&side),
        tr("Anteprima non valida", "Invalid preview")
    );
    let dir = tempfile::tempdir()?;
    let mut command = Command::new(renderer);
    command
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
        .arg(input)
        .arg(dir.path().join("preview"));
    engine::run_process(command, cancel, None, &mut |_| {}).map_err(engine::pdf_error)?;
    engine::cancelled(cancel)?;
    let mut image = image::ImageReader::open(dir.path().join("preview.png"))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(side + 2);
    limits.max_image_height = Some(side + 2);
    image.limits(limits);
    Ok(image.decode()?.into_rgba8())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_edit::{self, EditPage, Mark, MarkKind};

    #[test]
    fn renders_only_the_requested_rotated_crop_and_its_marks() {
        let Some(renderer) = crate::tools::ToolPaths::discover().pdftoppm else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prova à.pdf");
        let mut page = EditPage {
            source: None,
            size: [400., 400.],
            rotation: 0,
            crop: None,
            marks: vec![],
        };
        let first = page.clone();
        page.rotation = 1;
        page.crop = Some([50., 100., 300., 150.]);
        page.marks.push(Mark {
            rect: [70., 120., 30., 30.],
            color: [0, 0, 0],
            width: 2.,
            kind: MarkKind::Image(std::sync::Arc::new(image::RgbaImage::from_pixel(
                4,
                4,
                image::Rgba([210, 0, 0, 255]),
            ))),
        });
        pdf_edit::save(&[], &[first, page], &path).unwrap();
        let img = render(&renderer, &path, 2, 300, &AtomicBool::new(false)).unwrap();
        assert_eq!(img.dimensions(), (150, 300));
        assert!(img.get_pixel(115, 35)[1] < 20);
        assert!(img.get_pixel(35, 115)[1] > 235);
        assert!(render(&renderer, &path, 1, 300, &AtomicBool::new(true)).is_err());
    }
}
