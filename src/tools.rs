use crate::i18n::tr;
use crate::model::{ConversionSettings, MediaKind, OutputFormat};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolPaths {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
    pub pdftoppm: Option<PathBuf>,
    pub pdftotext: Option<PathBuf>,
    pub pdfinfo: Option<PathBuf>,
    pub soffice: Option<PathBuf>,
    pub tesseract: Option<PathBuf>,
    pub heif_enc: Option<PathBuf>,
    pub heif_dec: Option<PathBuf>,
    pub whisper_cli: Option<PathBuf>,
    pub whisper_model: Option<PathBuf>,
}

impl ToolPaths {
    pub fn discover() -> Self {
        Self {
            ffmpeg: find_tool("ffmpeg"),
            ffprobe: find_tool("ffprobe"),
            pdftoppm: find_tool("pdftoppm"),
            pdftotext: find_tool("pdftotext"),
            pdfinfo: find_tool("pdfinfo"),
            soffice: find_tool("soffice"),
            tesseract: find_tool("tesseract"),
            heif_enc: find_tool("heif-enc"),
            heif_dec: find_tool("heif-dec"),
            whisper_cli: find_tool("whisper-cli"),
            whisper_model: find_whisper_model(),
        }
    }
    /// Apply explicit user selections after automatic discovery. Companion tools
    /// are taken from the same installation unless the user selected them separately.
    pub fn configured(overrides: &BTreeMap<String, PathBuf>) -> Self {
        let mut tools = Self::discover();
        tools.apply_overrides(overrides);
        tools
    }

    fn apply_overrides(&mut self, overrides: &BTreeMap<String, PathBuf>) {
        for (key, path) in overrides {
            if key == "whisper-model" {
                self.set_model(path.clone());
            } else {
                self.set(key, path.clone());
            }
        }
        if !overrides.contains_key("whisper-model")
            && let Some(cli) = overrides.get("whisper-cli")
            && let Some(model) = cli.parent().and_then(|directory| {
                find_model_in_roots(&[
                    directory.to_owned(),
                    directory.parent().unwrap_or(directory).to_owned(),
                ])
            })
        {
            self.whisper_model = Some(resolve_managed_path(model));
        }
        for (key, path) in overrides {
            let companion = match key.as_str() {
                "ffmpeg" => "ffprobe",
                "ffprobe" => "ffmpeg",
                "heif-enc" => "heif-dec",
                "heif-dec" => "heif-enc",
                _ => continue,
            };
            if overrides.contains_key(companion) {
                continue;
            }
            if let Some(parent) = path.parent() {
                let executable = parent.join(executable_name(companion));
                if executable_available(&executable) {
                    self.set(companion, executable);
                }
            }
        }
        // Keep Poppler metadata and rendering in the same installation. A
        // manually selected companion always wins. With several explicit
        // installations, the renderer is the anchor for unspecified tools.
        if let Some(anchor) = ["pdftoppm", "pdftotext", "pdfinfo"]
            .into_iter()
            .filter_map(|key| overrides.get(key))
            .find(|path| executable_available(path))
            .and_then(|path| path.parent())
        {
            for companion in ["pdftoppm", "pdftotext", "pdfinfo"] {
                if !overrides.contains_key(companion) {
                    // Also clear a stale discovered tool when this installation
                    // lacks it, rather than silently mixing Poppler versions.
                    self.set(companion, anchor.join(executable_name(companion)));
                }
            }
        }
    }

    fn set(&mut self, key: &str, path: PathBuf) {
        let path = executable_available(&path).then(|| resolve_managed_path(path));
        match key {
            "ffmpeg" => self.ffmpeg = path,
            "ffprobe" => self.ffprobe = path,
            "pdftoppm" => self.pdftoppm = path,
            "pdftotext" => self.pdftotext = path,
            "pdfinfo" => self.pdfinfo = path,
            "soffice" => self.soffice = path,
            "tesseract" => self.tesseract = path,
            "heif-enc" => self.heif_enc = path,
            "heif-dec" => self.heif_dec = path,
            "whisper-cli" => self.whisper_cli = path,
            _ => {}
        }
    }
    fn set_model(&mut self, path: PathBuf) {
        self.whisper_model = model_available(&path).then(|| resolve_managed_path(path));
    }
    /// Prerequisites depend on the source codec and explicit OCR choice.
    pub fn missing_for_input(&self, input: &Path, settings: &ConversionSettings) -> Option<String> {
        let kind = MediaKind::from_path(input);
        if settings.format == OutputFormat::Pdf
            && settings.image.page.is_some()
            && input
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("txt"))
        {
            return None;
        }
        let modern_input = kind == MediaKind::Image && crate::modern_images::is_modern_input(input);
        if modern_input && !tool_exists(&self.heif_dec) {
            return Some(tr("Per leggere HEIC/HEIF e AVIF serve libheif. Apri Impostazioni → Motori → libheif → Installa.", "Reading HEIC/HEIF and AVIF requires libheif. Open Settings → Conversion engines → libheif → Install.").into());
        }
        if kind == MediaKind::Image
            && matches!(settings.format, OutputFormat::Avif | OutputFormat::Heic)
            && !tool_exists(&self.heif_enc)
        {
            return Some(tr("Per creare HEIC e AVIF serve libheif. Apri Impostazioni → Motori → libheif → Installa: il pacchetto include decoder ed encoder.", "Creating HEIC and AVIF requires libheif. Open Settings → Conversion engines → libheif → Install: the package includes decoders and encoders.").into());
        }
        let pdf_ocr = kind == MediaKind::Pdf
            && settings.ocr.enabled
            && matches!(
                settings.format,
                OutputFormat::Txt | OutputFormat::Docx | OutputFormat::Html
            );
        if kind == MediaKind::Image && settings.format == OutputFormat::Txt || pdf_ocr {
            if !tool_exists(&self.tesseract) {
                return Some(tr("Per riconoscere il testo apri Impostazioni → Motori → Tesseract OCR → Installa. Italiano e inglese sono inclusi.", "To recognize text, open Settings → Conversion engines → Tesseract OCR → Install. Italian and English are included.").into());
            }
            if pdf_ocr && !tool_exists(&self.pdftoppm) {
                return Some(tr("Per riconoscere le pagine PDF con OCR serve anche Poppler. Apri Impostazioni → Motori per installarlo oppure seleziona pdftoppm.exe già presente.", "Recognizing PDF pages with OCR also requires Poppler. Open Settings → Conversion engines to install it or select an existing pdftoppm.exe.").into());
            }
            return None;
        }
        self.missing_for(kind, settings.format)
    }
    pub fn missing_for(&self, kind: MediaKind, format: OutputFormat) -> Option<String> {
        if matches!(kind, MediaKind::Audio | MediaKind::Video) && format == OutputFormat::Txt {
            if !tool_exists(&self.ffmpeg) || !tool_exists(&self.ffprobe) {
                return Some(tr("Per trascrivere audio e video servono FFmpeg e FFprobe. Installa FFmpeg in Impostazioni → Motori.","Transcribing audio and video requires FFmpeg and FFprobe. Install FFmpeg in Settings → Conversion engines.").into());
            }
            if !tool_exists(&self.whisper_cli) {
                return Some(tr("Per la trascrizione locale serve Whisper. Installalo in Impostazioni → Motori.","Local transcription requires Whisper. Install it in Settings → Conversion engines.").into());
            }
            if !self
                .whisper_model
                .as_ref()
                .is_some_and(|path| model_available(path))
            {
                return Some(tr("Manca il modello locale di Whisper. Installa Whisper con il modello Tiny multilingue in Impostazioni → Motori oppure seleziona un modello già presente.","The local Whisper model is missing. Install Whisper with multilingual Tiny in Settings → Conversion engines, or select an existing model.").into());
            }
            return None;
        }
        let missing = match kind {
            MediaKind::Audio | MediaKind::Video if !tool_exists(&self.ffmpeg) => Some(tr(
                "Per convertire audio e video serve FFmpeg. Apri Impostazioni → Motori per installarlo oppure seleziona ffmpeg.exe già presente sul PC.",
                "Converting audio and video requires FFmpeg. Open Settings → Conversion engines to install it or select ffmpeg.exe already on your PC.",
            )),
            MediaKind::Pdf
                if matches!(
                    format,
                    OutputFormat::Txt | OutputFormat::Docx | OutputFormat::Html
                ) && !tool_exists(&self.pdftotext) =>
            {
                Some(tr(
                    "Per esportare il testo incorporato dei PDF serve Poppler. Apri Impostazioni → Motori per installarlo oppure seleziona pdftotext.exe. Per le scansioni puoi abilitare OCR locale.",
                    "Exporting embedded PDF text requires Poppler. Open Settings → Conversion engines to install it or select pdftotext.exe. You can enable local OCR for scanned pages.",
                ))
            }
            MediaKind::Pdf
                if matches!(format, OutputFormat::Png | OutputFormat::Jpg)
                    && !tool_exists(&self.pdftoppm) =>
            {
                Some(tr(
                    "Per esportare le pagine PDF serve Poppler. Apri Impostazioni → Motori per installarlo oppure seleziona pdftoppm.exe già presente sul PC.",
                    "Exporting PDF pages requires Poppler. Open Settings → Conversion engines to install it or select pdftoppm.exe already on your PC.",
                ))
            }
            MediaKind::Document | MediaKind::Spreadsheet | MediaKind::Html
                if !tool_exists(&self.soffice) =>
            {
                Some(tr(
                    "Per convertire documenti Office, fogli di calcolo, CSV e HTML serve LibreOffice. Apri Impostazioni → Motori e seleziona soffice.exe nella sua cartella program.",
                    "Converting Office documents, spreadsheets, CSV and HTML requires LibreOffice. Open Settings → Conversion engines and select soffice.exe in its program folder.",
                ))
            }
            _ => None,
        };
        missing.map(str::to_owned)
    }
}

fn tool_exists(path: &Option<PathBuf>) -> bool {
    path.as_ref().is_some_and(|path| executable_available(path))
}

/// Windows batch files require a command processor; conversion tools must be
/// existing EXEs instead. Custom filenames and case-insensitive EXE suffixes work.
pub fn executable_available(path: &Path) -> bool {
    path.is_file()
        && (!cfg!(windows)
            || path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")))
}

/// Model files are data and are never passed to Command as executable paths.
pub fn model_available(path: &Path) -> bool {
    path.is_file()
}

fn find_whisper_model() -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Some(root) = std::env::var_os("THE_CONVERTER_TOOLS")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        roots.push(root);
    }
    roots.extend(user_tools_directories());
    if let Ok(executable) = std::env::current_exe() {
        roots.extend(application_roots(&executable));
    }
    find_model_in_roots(&roots).map(resolve_managed_path)
}

fn find_model_in_roots(roots: &[PathBuf]) -> Option<PathBuf> {
    for root in roots {
        for suffix in [
            "whisper/models/ggml-tiny.bin",
            "whisper/ggml-tiny.bin",
            "models/ggml-tiny.bin",
            "ggml-tiny.bin",
        ] {
            let path = root.join(suffix);
            if model_available(&path) {
                return Some(path);
            }
        }
    }
    None
}

fn find_tool(name: &str) -> Option<PathBuf> {
    find_tool_path(name).map(resolve_managed_path)
}

// MSIX can redirect managed tools to the package's LocalCache. Windows
// accepts the logical executable path in CreateProcess but can fail to find
// adjacent DLLs. Child processes also lack access to redirected model files.
// Use physical paths without changing saved preferences or discovery order.
// Leave external tools and execution aliases alone.
fn resolve_managed_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if user_tools_directories()
        .iter()
        .any(|directory| path.starts_with(directory))
        && let Ok(physical) = path.canonicalize()
        && !crate::package::same_path(&physical, &path)
    {
        return physical;
    }
    path
}

fn find_tool_path(name: &str) -> Option<PathBuf> {
    let exe = executable_name(name);
    let mut roots = Vec::new();
    if let Some(root) = std::env::var_os("THE_CONVERTER_TOOLS").map(PathBuf::from)
        && root.is_absolute()
    {
        roots.push(root);
    }
    roots.extend(user_tools_directories());
    if let Ok(app) = std::env::current_exe() {
        roots.extend(application_roots(&app));
    }
    if let Some(base) = directories::BaseDirs::new() {
        roots.push(base.data_local_dir().join("Microsoft/WinGet/Links"));
    }
    if let Some(path) = find_in_roots(&exe, &roots) {
        return Some(path);
    }
    // Explorer and MSIX activations have different working directories. Only use
    // absolute PATH entries, never an engine found beside an arbitrary input file.
    if let Ok(path) = which::which_global(&exe)
        && executable_available(&path)
    {
        return Some(path);
    }
    if name == "soffice" {
        for env in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(env) {
                let path = PathBuf::from(root).join("LibreOffice/program").join(&exe);
                if executable_available(&path) {
                    return Some(path);
                }
            }
        }
        if let Some(base) = directories::BaseDirs::new() {
            let path = base
                .data_local_dir()
                .join("Programs/LibreOffice/program")
                .join(&exe);
            if executable_available(&path) {
                return Some(path);
            }
        }
    }
    if name == "tesseract" {
        for variable in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(root) = std::env::var_os(variable) {
                for suffix in ["Tesseract-OCR", "Programs/Tesseract-OCR"] {
                    let path = PathBuf::from(&root).join(suffix).join(&exe);
                    if executable_available(&path) {
                        return Some(path);
                    }
                }
            }
        }
    }
    None
}

fn executable_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

/// Personal engine location shared by portable and packaged builds. Merely
/// discovering tools never downloads or creates anything.
pub fn user_tools_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| dirs.data_local_dir().join("ConvertHere").join("tools"))
}

fn user_tools_directories() -> Vec<PathBuf> {
    let Some(base) = directories::BaseDirs::new() else {
        return Vec::new();
    };
    user_tools_directories_at(base.data_local_dir())
}

fn user_tools_directories_at(base: &Path) -> Vec<PathBuf> {
    vec![
        base.join("ConvertHere").join("tools"),
        base.join("Corsivo/TheConverter/tools"),
        base.join("SalvatoreCorsi/TheConverter/tools"),
        base.join("Programs/The Converter/tools"),
    ]
}

fn application_roots(executable: &Path) -> Vec<PathBuf> {
    let Some(parent) = executable.parent() else {
        return Vec::new();
    };
    // A portable build may carry engines alongside the EXE. The same read-only
    // probes are harmless inside WindowsApps; never search its parent directories.
    let mut roots = vec![parent.join("tools"), parent.to_owned()];
    let configuration = if parent.file_name().is_some_and(|name| name == "deps") {
        parent.parent()
    } else {
        Some(parent)
    };
    if let Some(configuration) = configuration
        && configuration
            .file_name()
            .is_some_and(|name| name == "debug" || name == "release")
        && let Some(target) = configuration.parent()
        && target.file_name().is_some_and(|name| name == "target")
        && let Some(project) = target.parent()
        && project.join("Cargo.toml").is_file()
    {
        roots.push(project.join("tools"));
    }
    roots
}

fn find_in_roots(executable: &str, roots: &[PathBuf]) -> Option<PathBuf> {
    for root in roots {
        for suffix in [
            "",
            "bin",
            "ffmpeg/bin",
            "poppler/Library/bin",
            "poppler/bin",
            "LibreOffice/program",
            "libheif/bin",
            "libheif/ucrt64/bin",
            "tesseract",
            "tesseract/bin",
            "tesseract/ucrt64/bin",
            "Tesseract-OCR",
            "whisper/bin",
            "whisper/Release",
        ] {
            let path = root.join(suffix).join(executable);
            if executable_available(&path) {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whisper_model_is_data_companion_discovery_and_explicit_selection_wins() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("whisper/bin");
        let models = root.path().join("whisper/models");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&models).unwrap();
        let cli = bin.join(executable_name("whisper-cli"));
        let model = models.join("ggml-tiny.bin");
        std::fs::write(&cli, b"inert exe").unwrap();
        std::fs::write(&model, b"inert model").unwrap();
        assert_eq!(
            find_in_roots(&executable_name("whisper-cli"), &[root.path().to_owned()]),
            Some(cli.clone())
        );
        assert_eq!(
            find_model_in_roots(&[root.path().to_owned()]),
            Some(model.clone())
        );
        let mut tools = ToolPaths::default();
        tools.apply_overrides(&BTreeMap::from([("whisper-cli".into(), cli.clone())]));
        assert_eq!(tools.whisper_model, Some(model));
        let manual = root.path().join("my selected model.data");
        std::fs::write(&manual, b"custom model").unwrap();
        tools.apply_overrides(&BTreeMap::from([
            ("whisper-cli".into(), cli.clone()),
            ("whisper-model".into(), manual.clone()),
        ]));
        assert_eq!(tools.whisper_model, Some(manual));
        tools.apply_overrides(&BTreeMap::from([
            ("whisper-cli".into(), cli),
            ("whisper-model".into(), root.path().join("missing-model")),
        ]));
        assert!(
            tools.whisper_model.is_none(),
            "Invalid explicit data must not silently choose another model"
        );
    }

    #[test]
    fn local_transcription_requires_probe_cli_and_model_without_affecting_audio_conversion() {
        let root = tempfile::tempdir().unwrap();
        let mut tools = ToolPaths::default();
        for kind in [MediaKind::Audio, MediaKind::Video] {
            assert!(tools.missing_for(kind, OutputFormat::Txt).is_some());
        }
        let ffmpeg = root.path().join(executable_name("ffmpeg"));
        std::fs::write(&ffmpeg, b"inert exe").unwrap();
        tools.ffmpeg = Some(ffmpeg);
        assert!(
            tools
                .missing_for(MediaKind::Audio, OutputFormat::Mp3)
                .is_none()
        );
        assert!(
            tools
                .missing_for(MediaKind::Audio, OutputFormat::Txt)
                .unwrap()
                .contains("FFprobe")
        );
        for name in ["ffprobe", "whisper-cli"] {
            let path = root.path().join(executable_name(name));
            std::fs::write(&path, b"inert exe").unwrap();
            tools.set(name, path);
        }
        assert!(
            tools
                .missing_for(MediaKind::Audio, OutputFormat::Txt)
                .is_some()
        );
        let data = root.path().join("tiny.bin");
        std::fs::write(&data, b"inert model").unwrap();
        tools.set_model(data);
        for kind in [MediaKind::Audio, MediaKind::Video] {
            assert!(tools.missing_for(kind, OutputFormat::Txt).is_none());
        }
        assert!(tools.tesseract.is_none());
    }

    #[test]
    fn personal_tools_prefer_the_new_location_and_keep_legacy_discovery() {
        let directory = tempfile::tempdir().unwrap();
        let roots = user_tools_directories_at(directory.path());
        assert_eq!(roots[0], directory.path().join("ConvertHere").join("tools"));
        let legacy = roots[1].join("ffmpeg/bin");
        std::fs::create_dir_all(&legacy).unwrap();
        let name = executable_name("ffmpeg");
        std::fs::write(legacy.join(&name), b"inert legacy engine").unwrap();
        assert_eq!(find_in_roots(&name, &roots), Some(legacy.join(&name)));
        assert!(!roots[0].exists());
        let current = roots[0].join("ffmpeg/bin");
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join(&name), b"inert current engine").unwrap();
        assert_eq!(find_in_roots(&name, &roots), Some(current.join(&name)));
        assert!(
            roots
                .iter()
                .any(|path| path.ends_with("SalvatoreCorsi/TheConverter/tools"))
        );
        assert!(
            roots
                .iter()
                .any(|path| path.ends_with("Programs/The Converter/tools"))
        );
    }

    #[test]
    fn packaged_discovery_does_not_escape_the_application_directory() {
        let package = PathBuf::from("WindowsApps/Corsivo.TheConverter_1.0.0.0_x64/example");
        let roots = application_roots(&package.join("the-converter.exe"));
        assert_eq!(roots, vec![package.join("tools"), package]);
    }

    #[test]
    fn development_tools_are_found_without_a_working_directory_dependency() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname='fixture'\n",
        )
        .unwrap();
        let executable = root.path().join("target/debug/deps/test.exe");
        assert!(application_roots(&executable).contains(&root.path().join("tools")));
    }

    #[test]
    fn engine_discovery_reads_nested_installations_without_creating_files() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("poppler/Library/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let name = executable_name("pdftoppm");
        let executable = bin.join(&name);
        std::fs::write(&executable, []).unwrap();
        assert_eq!(
            find_in_roots(&name, &[root.path().to_owned()]),
            Some(executable)
        );
        assert!(find_in_roots(&executable_name("ffmpeg"), &[root.path().to_owned()]).is_none());
        assert!(!root.path().join("ffmpeg").exists());
    }

    #[test]
    fn native_image_conversion_does_not_require_optional_engines() {
        let tools = ToolPaths::default();
        assert!(
            tools
                .missing_for(MediaKind::Image, OutputFormat::Jpg)
                .is_none()
        );
        assert!(
            tools
                .missing_for(MediaKind::Image, OutputFormat::Pdf)
                .is_none()
        );
        assert!(
            tools
                .missing_for(MediaKind::Audio, OutputFormat::Mp3)
                .unwrap()
                .contains("Motori")
        );
        assert!(
            tools
                .missing_for(MediaKind::Pdf, OutputFormat::Txt)
                .unwrap()
                .contains("pdftotext.exe")
        );
    }

    #[test]
    fn english_engine_guidance_names_the_correct_tool_without_changing_capabilities() {
        crate::i18n::with_language(crate::i18n::Language::English, || {
            let tools = ToolPaths::default();
            let audio = tools
                .missing_for(MediaKind::Audio, OutputFormat::Mp3)
                .unwrap();
            assert!(audio.contains("Settings → Conversion engines"));
            assert!(audio.contains("ffmpeg.exe"));
            let pdf_text = tools
                .missing_for(MediaKind::Pdf, OutputFormat::Txt)
                .unwrap();
            assert!(pdf_text.contains("pdftotext.exe"));
            assert!(pdf_text.contains("local OCR"));
            assert!(
                tools
                    .missing_for(MediaKind::Image, OutputFormat::Pdf)
                    .is_none()
            );
        });
    }

    #[test]
    fn selecting_an_installation_picks_its_companion_and_respects_manual_choices() {
        let root = tempfile::tempdir().unwrap();
        let ffmpeg = root.path().join(executable_name("ffmpeg"));
        let ffprobe = root.path().join(executable_name("ffprobe"));
        std::fs::write(&ffmpeg, []).unwrap();
        std::fs::write(&ffprobe, []).unwrap();
        let mut overrides = BTreeMap::from([("ffmpeg".to_owned(), ffmpeg.clone())]);
        let mut tools = ToolPaths::default();
        tools.apply_overrides(&overrides);
        assert_eq!(tools.ffmpeg, Some(ffmpeg));
        assert_eq!(tools.ffprobe, Some(ffprobe));
        let manual = root.path().join("manual-ffprobe.exe");
        std::fs::write(&manual, []).unwrap();
        overrides.insert("ffprobe".into(), manual.clone());
        tools.apply_overrides(&overrides);
        assert_eq!(tools.ffprobe, Some(manual));
    }

    #[test]
    fn selecting_any_poppler_tool_picks_all_three_companions() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["pdftoppm", "pdftotext", "pdfinfo"] {
            std::fs::write(directory.path().join(executable_name(name)), []).unwrap();
        }
        for selected in ["pdftoppm", "pdftotext", "pdfinfo"] {
            let mut tools = ToolPaths::default();
            tools.apply_overrides(&BTreeMap::from([(
                selected.to_owned(),
                directory.path().join(executable_name(selected)),
            )]));
            assert_eq!(
                tools.pdftoppm,
                Some(directory.path().join(executable_name("pdftoppm")))
            );
            assert_eq!(
                tools.pdftotext,
                Some(directory.path().join(executable_name("pdftotext")))
            );
            assert_eq!(
                tools.pdfinfo,
                Some(directory.path().join(executable_name("pdfinfo")))
            );
        }
    }

    #[test]
    fn explicit_poppler_paths_win_and_metadata_follows_the_renderer_installation() {
        let renderer = tempfile::tempdir().unwrap();
        let text = tempfile::tempdir().unwrap();
        for directory in [renderer.path(), text.path()] {
            for name in ["pdftoppm", "pdftotext", "pdfinfo"] {
                std::fs::write(directory.join(executable_name(name)), []).unwrap();
            }
        }
        let mut overrides = BTreeMap::from([
            (
                "pdftoppm".into(),
                renderer.path().join(executable_name("pdftoppm")),
            ),
            (
                "pdftotext".into(),
                text.path().join(executable_name("pdftotext")),
            ),
        ]);
        let mut tools = ToolPaths::default();
        tools.apply_overrides(&overrides);
        assert_eq!(
            tools.pdftotext,
            Some(text.path().join(executable_name("pdftotext")))
        );
        assert_eq!(
            tools.pdfinfo,
            Some(renderer.path().join(executable_name("pdfinfo")))
        );
        overrides.insert(
            "pdfinfo".into(),
            text.path().join(executable_name("pdfinfo")),
        );
        tools.apply_overrides(&overrides);
        assert_eq!(
            tools.pdfinfo,
            Some(text.path().join(executable_name("pdfinfo")))
        );
    }

    #[test]
    fn selecting_a_poppler_installation_clears_stale_companions_from_other_builds() {
        let directory = tempfile::tempdir().unwrap();
        let renderer = directory.path().join(executable_name("pdftoppm"));
        std::fs::write(&renderer, []).unwrap();
        let mut tools = ToolPaths {
            pdftotext: Some(PathBuf::from("another-build/pdftotext.exe")),
            pdfinfo: Some(PathBuf::from("another-build/pdfinfo.exe")),
            ..Default::default()
        };
        tools.apply_overrides(&BTreeMap::from([("pdftoppm".into(), renderer)]));
        assert!(tools.pdfinfo.is_none());
        assert!(tools.pdftotext.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_tools_accept_custom_exes_but_never_batch_or_script_files() {
        let directory = tempfile::tempdir().unwrap();
        let custom = directory.path().join("FFmpeg custom build.EXE");
        std::fs::write(&custom, []).unwrap();
        assert!(executable_available(&custom));
        assert!(!executable_available(&directory.path().join("missing.exe")));
        let folder = directory.path().join("folder.exe");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(!executable_available(&folder));
        for extension in ["cmd", "bat", "ps1", "com"] {
            let path = directory.path().join(format!("not-a-tool.{extension}"));
            std::fs::write(&path, b"This fixture is never executed").unwrap();
            assert!(!executable_available(&path));
            let mut tools = ToolPaths::default();
            tools.apply_overrides(&BTreeMap::from([
                ("ffmpeg".into(), path.clone()),
                ("ffprobe".into(), path.clone()),
                ("pdfinfo".into(), path),
            ]));
            assert!(tools.ffmpeg.is_none());
            assert!(tools.ffprobe.is_none());
            assert!(tools.pdfinfo.is_none());
            assert!(
                tools
                    .missing_for(MediaKind::Audio, OutputFormat::Mp3)
                    .is_some()
            );
        }
        let mut tools = ToolPaths::default();
        tools.apply_overrides(&BTreeMap::from([("ffmpeg".into(), custom.clone())]));
        assert_eq!(tools.ffmpeg, Some(custom));
        assert!(
            tools
                .missing_for(MediaKind::Audio, OutputFormat::Mp3)
                .is_none()
        );
    }
}
