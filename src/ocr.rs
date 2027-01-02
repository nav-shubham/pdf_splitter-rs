use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::ValueEnum;
use pdfium_render::prelude::*;
use unicode_general_category::{get_general_category, GeneralCategory};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_OCR_LONG_SIDE_PX: f32 = 5000.0;
const OCR_PAGE_TIMEOUT: Duration = Duration::from_secs(120);
const SELF_TEST_TIMEOUT: Duration = Duration::from_secs(30);
const TESSERACT_VERSION_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OcrMode {
    Auto,
    Off,
    Force,
}

/// Expand basic environment variables (`%VAR%` and `$VAR`) and leading `~`.
fn expand_path(raw: &str) -> PathBuf {
    let mut expanded = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '%' {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '%') {
                let name: String = chars[i + 1..i + 1 + end_rel].iter().collect();
                if let Ok(val) = env::var(&name) {
                    expanded.push_str(&val);
                } else {
                    expanded.push('%');
                    expanded.push_str(&name);
                    expanded.push('%');
                }
                i += end_rel + 2;
                continue;
            }
        } else if chars[i] == '$' && i + 1 < chars.len() {
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            if j > i + 1 {
                let name: String = chars[i + 1..j].iter().collect();
                if let Ok(val) = env::var(&name) {
                    expanded.push_str(&val);
                } else {
                    expanded.push('$');
                    expanded.push_str(&name);
                }
                i = j;
                continue;
            }
        }
        expanded.push(chars[i]);
        i += 1;
    }

    if let Some(rest) = expanded.strip_prefix("~/").or_else(|| {
        if cfg!(windows) {
            expanded.strip_prefix("~\\")
        } else {
            None
        }
    }) {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    } else if expanded == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    }

    PathBuf::from(expanded)
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Returns the tool data directory (`$SPLIT_PDF_HOME` or `<ToolData>/pdf_splitter`).
/// Never creates `ToolData` itself.
pub fn get_tool_home_dir() -> PathBuf {
    if let Ok(override_dir) = env::var("SPLIT_PDF_HOME") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return expand_path(trimmed);
        }
    }
    if cfg!(windows) {
        PathBuf::from(r"D:\ToolData\pdf_splitter")
    } else {
        PathBuf::from("/mnt/d/ToolData/pdf_splitter")
    }
}

/// Returns the user tessdata directory (`<tool_home>/tessdata`).
pub fn get_user_tessdata_dir() -> PathBuf {
    get_tool_home_dir().join("tessdata")
}

/// Returns the legacy `%LOCALAPPDATA%\split_pdf\tessdata` path if it exists and has `.traineddata` files.
pub fn find_legacy_tessdata_dir() -> Option<PathBuf> {
    let legacy = if let Some(local) = env::var_os("LOCALAPPDATA") {
        PathBuf::from(local).join("split_pdf").join("tessdata")
    } else if cfg!(windows) {
        home_dir()?
            .join("AppData")
            .join("Local")
            .join("split_pdf")
            .join("tessdata")
    } else {
        return None;
    };

    if !legacy.is_dir() {
        return None;
    }
    let has_traineddata = fs::read_dir(&legacy).ok()?.filter_map(|e| e.ok()).any(|e| {
        e.path()
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("traineddata"))
    });
    if has_traineddata {
        Some(legacy)
    } else {
        None
    }
}

pub fn parse_lang_list(ocr_lang: &str) -> Vec<String> {
    let langs: Vec<String> = ocr_lang
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if langs.is_empty() {
        vec!["eng".to_string()]
    } else {
        langs
    }
}

pub fn ocr_worker_count() -> usize {
    let cpus = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    cpus.saturating_sub(1).clamp(1, 4)
}

fn find_in_path(exe_names: &[&str]) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        for name in exe_names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn run_command_with_timeout(
    mut cmd: Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<(bool, Vec<u8>, Vec<u8>)> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().context("Failed to spawn subprocess")?;

    let stdin_handle = if let Some(data) = stdin_bytes {
        let mut stdin = child.stdin.take();
        let owned = data.to_vec();
        Some(thread::spawn(move || {
            if let Some(mut s) = stdin.take() {
                let _ = s.write_all(&owned);
            }
        }))
    } else {
        None
    };

    let stdout_handle = child.stdout.take().map(|mut out| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut err| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err.read_to_end(&mut buf);
            buf
        })
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdin_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = stdout_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    anyhow::bail!("Command timed out after {}s", timeout.as_secs());
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err).context("Failed waiting for subprocess");
            }
        }
    };

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    Ok((status.success(), stdout, stderr))
}

fn verify_tesseract_executable(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let mut cmd = Command::new(path);
    cmd.arg("--version");
    let (ok, stdout, _) = run_command_with_timeout(cmd, None, TESSERACT_VERSION_TIMEOUT).ok()?;
    if !ok {
        return None;
    }
    let out = String::from_utf8_lossy(&stdout);
    let first_line = out
        .lines()
        .next()
        .unwrap_or("unknown version")
        .trim()
        .to_string();
    Some(first_line)
}

/// Canonicalize a path while stripping Windows `\\?\` verbatim prefixes so
/// external CLI tools like Tesseract/Leptonica accept it reliably.
fn normalize_path(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let s = resolved.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    resolved
}

/// Locate Tesseract executable in resolution order:
/// 1. `--tesseract-path`
/// 2. `TESSERACT_CMD` env var
/// 3. `PATH` lookup (`tesseract`, `tesseract.exe`)
/// 4. Common Windows locations
pub fn find_tesseract(custom_path: Option<&Path>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(custom) = custom_path {
        candidates.push(expand_path(&custom.to_string_lossy()));
    } else {
        if let Ok(env_cmd) = env::var("TESSERACT_CMD") {
            if !env_cmd.trim().is_empty() {
                candidates.push(expand_path(&env_cmd));
            }
        }
        let exe_names: &[&str] = if cfg!(windows) {
            &["tesseract.exe", "tesseract"]
        } else {
            &["tesseract"]
        };
        if let Some(found) = find_in_path(exe_names) {
            candidates.push(found);
        }
        if cfg!(windows) {
            candidates.push(PathBuf::from(
                r"C:\Program Files\Tesseract-OCR\tesseract.exe",
            ));
            candidates.push(PathBuf::from(
                r"C:\Program Files (x86)\Tesseract-OCR\tesseract.exe",
            ));
            if let Some(local) = env::var_os("LOCALAPPDATA") {
                candidates.push(
                    PathBuf::from(local)
                        .join("Programs")
                        .join("Tesseract-OCR")
                        .join("tesseract.exe"),
                );
            }
        }
    }

    for cand in candidates {
        if verify_tesseract_executable(&cand).is_some() {
            return Some(normalize_path(&cand));
        }
    }
    None
}

pub fn tesseract_version_line(tesseract_path: &Path) -> String {
    verify_tesseract_executable(tesseract_path).unwrap_or_else(|| "unknown version".to_string())
}

/// Return candidate tessdata directories in resolution order:
/// 1. `--tessdata-dir`
/// 2. `TESSDATA_PREFIX` (accepts either `<prefix>/tessdata` if it's a dir, else `<prefix>`)
/// 3. `<tesseract_parent>/tessdata`
/// 4. `<ToolData>/pdf_splitter/tessdata` (or `$SPLIT_PDF_HOME/tessdata`)
pub fn get_tessdata_candidates(
    tesseract_path: Option<&Path>,
    custom_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if let Some(custom) = custom_dir {
        candidates.push(expand_path(&custom.to_string_lossy()));
    }

    if let Ok(prefix) = env::var("TESSDATA_PREFIX") {
        let trimmed = prefix.trim();
        if !trimmed.is_empty() {
            let p_prefix = expand_path(trimmed);
            let nested = p_prefix.join("tessdata");
            if nested.is_dir() {
                candidates.push(nested);
            } else {
                candidates.push(p_prefix);
            }
        }
    }

    if let Some(tp) = tesseract_path {
        if let Some(parent) = tp.parent() {
            candidates.push(parent.join("tessdata"));
        }
    }

    #[cfg(unix)]
    {
        for sys_dir in [
            "/usr/share/tesseract-ocr/5/tessdata",
            "/usr/share/tesseract-ocr/4.00/tessdata",
            "/usr/share/tesseract-ocr/tessdata",
            "/usr/share/tessdata",
            "/usr/local/share/tessdata",
        ] {
            let p = PathBuf::from(sys_dir);
            if p.is_dir() {
                candidates.push(p);
            }
        }
    }

    candidates.push(get_user_tessdata_dir());

    // Deduplicate while preserving order
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for c in candidates {
        let key = normalize_path(&c).to_string_lossy().to_string();
        if seen.insert(key) {
            result.push(c);
        }
    }
    result
}

/// Resolve the first tessdata folder containing `<lang>.traineddata` for EVERY requested language.
pub fn find_tessdata(
    tesseract_path: Option<&Path>,
    custom_dir: Option<&Path>,
    langs: &[String],
) -> Option<PathBuf> {
    for c in get_tessdata_candidates(tesseract_path, custom_dir) {
        if c.is_dir()
            && langs
                .iter()
                .all(|lang| c.join(format!("{lang}.traineddata")).is_file())
        {
            return Some(normalize_path(&c));
        }
    }
    None
}

pub fn list_installed_langs(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut langs: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let p = e.path();
            if p.is_file()
                && p.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("traineddata"))
            {
                p.file_stem()
                    .and_then(|s| s.to_str())
                    .map(ToOwned::to_owned)
            } else {
                None
            }
        })
        .collect();
    langs.sort();
    langs
}

pub fn print_missing_languages_guidance(missing_langs: &[String]) {
    let target_dir = get_user_tessdata_dir();
    for lang in missing_langs {
        println!(
            "  Missing language file: {lang}.traineddata\n  \
             Source: tesseract-ocr/tessdata_fast (https://github.com/tesseract-ocr/tessdata_fast/raw/main/{lang}.traineddata)\n  \
             Place it in: {}",
            target_dir.display()
        );
    }
    if missing_langs.len() > 1 {
        println!(
            "  Note: Tesseract reads all languages from one folder; place every requested .traineddata file in '{}'.",
            target_dir.display()
        );
    }
    if let Some(legacy_dir) = find_legacy_tessdata_dir() {
        println!(
            "  Note: Existing tessdata files were found in '{}'. Copy them to '{}'.",
            legacy_dir.display(),
            target_dir.display()
        );
    }
}

pub fn is_garbage_char(ch: char) -> bool {
    if ch == '\u{FFFD}' {
        return true;
    }
    match get_general_category(ch) {
        GeneralCategory::PrivateUse => true,
        GeneralCategory::Control
        | GeneralCategory::Format
        | GeneralCategory::Surrogate
        | GeneralCategory::Unassigned => !matches!(ch, '\r' | '\n' | '\t'),
        _ => false,
    }
}

fn inspect_objects_for_graphics<'a>(
    objects: impl Iterator<Item = PdfPageObject<'a>>,
    has_images: &mut bool,
    has_drawings: &mut bool,
) {
    for obj in objects {
        if *has_images && *has_drawings {
            return;
        }
        match obj.object_type() {
            PdfPageObjectType::Image => *has_images = true,
            PdfPageObjectType::Path | PdfPageObjectType::Shading => *has_drawings = true,
            PdfPageObjectType::XObjectForm => {
                if let Some(form) = obj.as_x_object_form_object() {
                    inspect_objects_for_graphics(form.iter(), has_images, has_drawings);
                }
            }
            _ => {}
        }
    }
}

/// Decide whether a page needs OCR.
/// Returns `(needs_ocr, reason_code)`:
/// `'disabled'`, `'blank'`, `'forced'`, `'scanned_or_sparse'`, `'garbage_text'`, `'text'`.
pub fn page_needs_ocr(page: &PdfPage<'_>, mode: OcrMode) -> (bool, &'static str) {
    if mode == OcrMode::Off {
        return (false, "disabled");
    }

    let raw_text = page.text().map(|t| t.all()).unwrap_or_default();
    let non_ws: Vec<char> = raw_text.chars().filter(|c| !c.is_whitespace()).collect();
    let num_non_ws = non_ws.len();

    let mut has_images = false;
    let mut has_drawings = false;
    inspect_objects_for_graphics(page.objects().iter(), &mut has_images, &mut has_drawings);

    // Truly blank pages get no OCR, even in force mode.
    if num_non_ws == 0 && !has_images && !has_drawings {
        return (false, "blank");
    }

    if mode == OcrMode::Force {
        return (true, "forced");
    }

    // auto mode:
    if num_non_ws < 25 && (has_images || num_non_ws == 0) {
        return (true, "scanned_or_sparse");
    }

    if num_non_ws > 0 {
        let bad_count = non_ws
            .iter()
            .copied()
            .filter(|&c| is_garbage_char(c))
            .count();
        if (bad_count as f64 / num_non_ws as f64) > 0.30 {
            return (true, "garbage_text");
        }
    }

    (false, "text")
}

/// Compute effective OCR render DPI so the page's long side never exceeds 5000 px.
pub fn effective_ocr_dpi(width_pts: f32, height_pts: f32, requested_dpi: u32) -> u32 {
    let max_side_pts = width_pts.max(height_pts);
    if max_side_pts <= 0.0 {
        return requested_dpi.max(1);
    }
    let dpi_f = requested_dpi.max(1) as f32;
    if max_side_pts * (dpi_f / 72.0) > MAX_OCR_LONG_SIDE_PX {
        ((MAX_OCR_LONG_SIDE_PX * 72.0) / max_side_pts)
            .floor()
            .max(1.0) as u32
    } else {
        requested_dpi.max(1)
    }
}

/// Render a PDF page directly to binary grayscale PGM (P5) bytes in memory,
/// returning `(pgm_bytes, effective_dpi)` after applying the 5000 px long-side cap.
/// Avoids temp image files and the `image` crate.
///
/// Renders as `BGRx` because PDFium's `FPDFBitmap_Gray` target format is a mask
/// format that can render blank, then packs to 8-bit grayscale PGM.
pub fn render_page_to_pgm(page: &PdfPage<'_>, requested_dpi: u32) -> Result<(Vec<u8>, u32)> {
    let w_pts = page.width().value.max(1.0);
    let h_pts = page.height().value.max(1.0);
    let actual_dpi = effective_ocr_dpi(w_pts, h_pts, requested_dpi);
    let scale = actual_dpi as f32 / 72.0;

    let target_w = (w_pts * scale).round().max(1.0) as i32;
    let target_h = (h_pts * scale).round().max(1.0) as i32;

    let config = PdfRenderConfig::new()
        .set_target_size(target_w, target_h)
        .set_format(PdfBitmapFormat::BGRx)
        .set_clear_color(PdfColor::WHITE)
        .use_grayscale_rendering(true)
        .render_form_data(true)
        .render_annotations(true);

    let bitmap = page
        .render_with_config(&config)
        .context("Failed to render page to bitmap")?;

    let width = bitmap.width() as usize;
    let height = bitmap.height() as usize;
    if width == 0 || height == 0 {
        anyhow::bail!("Rendered bitmap has zero dimensions ({width}x{height})");
    }

    let raw = bitmap.as_raw_bytes();
    if raw.len() < width * height * 4 {
        anyhow::bail!(
            "Rendered BGRx buffer too small: got {} bytes for {width}x{height}",
            raw.len()
        );
    }

    Ok((encode_bgrx_to_pgm_p5(&raw, width, height), actual_dpi))
}

fn encode_bgrx_to_pgm_p5(raw: &[u8], width: usize, height: usize) -> Vec<u8> {
    let stride = raw.len() / height;
    let header = format!("P5\n{width} {height}\n255\n");
    let mut pgm = Vec::with_capacity(header.len() + width * height);
    pgm.extend_from_slice(header.as_bytes());

    for row in 0..height {
        let row_start = row * stride;
        for col in 0..width {
            let px = row_start + col * 4;
            let b = raw[px] as u32;
            let g = raw[px + 1] as u32;
            let r = raw[px + 2] as u32;
            let luma = (299 * r + 587 * g + 114 * b + 500) / 1000;
            pgm.push(luma as u8);
        }
    }

    pgm
}

fn build_tesseract_command(
    tesseract_path: &Path,
    tessdata_dir: &Path,
    lang: &str,
    dpi: u32,
    set_single_thread_omp: bool,
) -> Command {
    let mut cmd = Command::new(tesseract_path);
    cmd.arg("stdin")
        .arg("stdout")
        .arg("-l")
        .arg(lang)
        .arg("--tessdata-dir")
        .arg(tessdata_dir)
        .arg("--psm")
        .arg("3")
        .arg("--dpi")
        .arg(dpi.max(1).to_string())
        .env("TESSDATA_PREFIX", tessdata_dir);

    if set_single_thread_omp {
        cmd.env("OMP_THREAD_LIMIT", "1");
    }
    cmd
}

/// Call Tesseract CLI directly via `Command` arguments (never through a shell).
/// Sends grayscale PGM to `stdin` with explicit `--dpi` (since PGM stores none)
/// and reads UTF-8 text from `stdout`. Retries once on failure/timeout.
pub fn run_tesseract_cli(
    tesseract_path: &Path,
    tessdata_dir: &Path,
    lang: &str,
    pgm_bytes: &[u8],
    dpi: u32,
    timeout: Duration,
    set_single_thread_omp: bool,
) -> (bool, String) {
    let (ok, text, _err) = run_tesseract_cli_detailed(
        tesseract_path,
        tessdata_dir,
        lang,
        pgm_bytes,
        dpi,
        timeout,
        set_single_thread_omp,
    );
    (ok, text)
}

fn run_tesseract_cli_detailed(
    tesseract_path: &Path,
    tessdata_dir: &Path,
    lang: &str,
    pgm_bytes: &[u8],
    dpi: u32,
    timeout: Duration,
    set_single_thread_omp: bool,
) -> (bool, String, String) {
    let mut last_err = String::new();
    for _attempt in 0..2 {
        let cmd = build_tesseract_command(
            tesseract_path,
            tessdata_dir,
            lang,
            dpi,
            set_single_thread_omp,
        );

        match run_command_with_timeout(cmd, Some(pgm_bytes), timeout) {
            Ok((true, stdout, _)) => {
                let text = String::from_utf8_lossy(&stdout).into_owned();
                return (true, text, String::new());
            }
            Ok((false, _, stderr)) => {
                last_err = String::from_utf8_lossy(&stderr).trim().to_string();
            }
            Err(err) => {
                last_err = format!("{err:#}");
            }
        }
    }

    (false, String::new(), last_err)
}

/// Self-test: create an in-memory PDF page with 'OCR TEST 12345', render to grayscale PGM
/// at 150 DPI, run Tesseract, and verify output contains '12345'.
pub fn run_self_test(
    pdfium: &Pdfium,
    tesseract_path: &Path,
    tessdata_dir: &Path,
    lang: &str,
) -> Result<(), String> {
    let (pgm_bytes, actual_dpi) = (|| -> Result<(Vec<u8>, u32)> {
        let mut doc = pdfium
            .create_new_pdf()
            .context("Failed to create in-memory self-test PDF")?;
        let mut page = doc
            .pages_mut()
            .create_page_at_end(PdfPagePaperSize::new_custom(
                PdfPoints::new(300.0),
                PdfPoints::new(100.0),
            ))
            .context("Failed to add self-test page")?;
        let font = doc.fonts_mut().helvetica();
        let mut obj = PdfPageTextObject::new(&doc, "OCR TEST 12345", font, PdfPoints::new(24.0))
            .context("Failed to create self-test text")?;
        obj.translate(PdfPoints::new(30.0), PdfPoints::new(45.0))
            .context("Failed to position self-test text")?;
        page.objects_mut()
            .add_text_object(obj)
            .context("Failed to place self-test text")?;
        let bytes = doc
            .save_to_bytes()
            .context("Failed to serialize self-test PDF")?;
        let loaded = pdfium
            .load_pdf_from_byte_slice(&bytes, None)
            .context("Failed to reload self-test PDF")?;
        let loaded_page = loaded
            .pages()
            .get(0)
            .context("Failed to load self-test page")?;
        render_page_to_pgm(&loaded_page, 150)
    })()
    .map_err(|e| format!("Failed to generate in-memory test page: {e:#}"))?;

    let (ok, text, err) = run_tesseract_cli_detailed(
        tesseract_path,
        tessdata_dir,
        lang,
        &pgm_bytes,
        actual_dpi,
        SELF_TEST_TIMEOUT,
        false,
    );
    if !ok {
        return Err(if err.is_empty() {
            "Tesseract invocation failed during self-test.".to_string()
        } else {
            format!("Tesseract invocation failed during self-test: {err}")
        });
    }
    if !text.contains("12345") {
        return Err(format!(
            "Output did not contain expected text '12345'. Got: {:?}",
            text.trim()
        ));
    }
    Ok(())
}

/// Render pages sequentially on the PDFium thread and OCR them on worker threads
/// fed through a bounded queue (`2 * workers`), caching results per 1-based page number.
pub fn batch_ocr_pages(
    doc: &PdfDocument<'_>,
    pages_to_ocr: &[usize],
    tesseract_path: &Path,
    tessdata_dir: &Path,
    ocr_lang: &str,
    ocr_dpi: u32,
    ocr_cache: &mut HashMap<usize, (bool, String)>,
) -> Result<()> {
    let mut to_process: Vec<usize> = pages_to_ocr
        .iter()
        .copied()
        .filter(|p| !ocr_cache.contains_key(p))
        .collect();
    to_process.sort_unstable();
    to_process.dedup();

    if to_process.is_empty() {
        return Ok(());
    }

    let workers = ocr_worker_count();
    let max_in_flight = 2 * workers;
    let set_single_thread_omp = workers > 1;
    let total = to_process.len();

    let (job_tx, job_rx) = mpsc::sync_channel::<(usize, Vec<u8>, u32)>(max_in_flight);
    let shared_rx = Arc::new(Mutex::new(job_rx));
    let (res_tx, res_rx) = mpsc::channel::<(usize, bool, String)>();

    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let rx = Arc::clone(&shared_rx);
        let tx = res_tx.clone();
        let tess = tesseract_path.to_path_buf();
        let data = tessdata_dir.to_path_buf();
        let lang = ocr_lang.to_string();
        handles.push(thread::spawn(move || loop {
            let job = {
                let Ok(guard) = rx.lock() else {
                    break;
                };
                guard.recv()
            };
            let Ok((page_num, pgm_bytes, actual_dpi)) = job else {
                break;
            };
            let (ok, text) = run_tesseract_cli(
                &tess,
                &data,
                &lang,
                &pgm_bytes,
                actual_dpi,
                OCR_PAGE_TIMEOUT,
                set_single_thread_omp,
            );
            if tx.send((page_num, ok, text)).is_err() {
                break;
            }
        }));
    }
    drop(res_tx);

    let mut completed = 0usize;
    for page_num in to_process {
        // Drain any already-finished results to print timely progress.
        while let Ok((done_p, ok, text)) = res_rx.try_recv() {
            ocr_cache.insert(done_p, (ok, text));
            completed += 1;
            println!("OCR page {completed}/{total}");
        }

        let page = doc
            .pages()
            .get((page_num - 1) as PdfPageIndex)
            .with_context(|| format!("Failed to load page {page_num} for OCR"))?;
        let (pgm, actual_dpi) = render_page_to_pgm(&page, ocr_dpi)
            .with_context(|| format!("Failed to render page {page_num} for OCR"))?;

        // Bounded queue blocks here once `2 * workers` pages are buffered/in flight,
        // preventing large scanned books from piling up in memory.
        if job_tx.send((page_num, pgm, actual_dpi)).is_err() {
            break;
        }
    }
    drop(job_tx);

    while let Ok((done_p, ok, text)) = res_rx.recv() {
        ocr_cache.insert(done_p, (ok, text));
        completed += 1;
        println!("OCR page {completed}/{total}");
    }

    for h in handles {
        let _ = h.join();
    }

    Ok(())
}

/// Diagnostics routine for `--check-ocr`. Returns `true` if all checks pass.
pub fn run_check_ocr(
    pdfium: &Pdfium,
    tesseract_path: Option<&Path>,
    tessdata_dir: Option<&Path>,
    ocr_lang: &str,
) -> bool {
    println!("\n=== OCR Diagnostics & Configuration Check ===");
    let mut all_passed = true;

    let Some(tess_path) = find_tesseract(tesseract_path) else {
        println!("FAIL Tesseract executable: NOT FOUND");
        if cfg!(windows) {
            println!(
                "  Install: winget install UB-Mannheim.TesseractOCR (then reopen the terminal), or pass --tesseract-path."
            );
        } else {
            println!(
                "  Install Tesseract (e.g. sudo apt install tesseract-ocr tesseract-ocr-eng), or pass --tesseract-path."
            );
        }
        return false;
    };

    let ver_line = tesseract_version_line(&tess_path);
    println!("OK   Tesseract executable: {}", tess_path.display());
    println!("     Version: {ver_line}");

    let req_langs = parse_lang_list(ocr_lang);
    let candidates = get_tessdata_candidates(Some(&tess_path), tessdata_dir);

    let resolved_dir = find_tessdata(Some(&tess_path), tessdata_dir, &req_langs)
        .or_else(|| candidates.iter().find(|c| c.is_dir()).cloned());

    let Some(data_dir) = resolved_dir else {
        println!("FAIL Tessdata directory: NOT FOUND");
        println!(
            "  Checked locations: {}",
            candidates
                .iter()
                .map(|c| c.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        print_missing_languages_guidance(&req_langs);
        return false;
    };

    println!("OK   Tessdata directory: {}", data_dir.display());
    let installed_langs = list_installed_langs(&data_dir);
    println!(
        "     Installed languages: {}",
        if installed_langs.is_empty() {
            "None".to_string()
        } else {
            installed_langs.join(", ")
        }
    );

    let missing_langs: Vec<String> = req_langs
        .iter()
        .filter(|l| !installed_langs.iter().any(|inst| inst == *l))
        .cloned()
        .collect();

    if !missing_langs.is_empty() {
        println!(
            "FAIL Requested language(s) missing from '{}': {}",
            data_dir.display(),
            missing_langs.join(", ")
        );
        print_missing_languages_guidance(&missing_langs);
        if req_langs.len() > 1 {
            println!(
                "  Note: Tesseract reads all languages from one folder; ensure every file in '{}' is in the same directory.",
                req_langs.join("+")
            );
        }
        all_passed = false;
    } else {
        println!(
            "OK   Requested language(s) present: {}",
            req_langs.join(", ")
        );
    }

    let test_lang = if installed_langs.iter().any(|l| l == "eng") {
        "eng".to_string()
    } else if let Some(first) = installed_langs.first() {
        first.clone()
    } else {
        req_langs[0].clone()
    };

    println!("     Running self-test (rendering 'OCR TEST 12345' with lang='{test_lang}')...");
    match run_self_test(pdfium, &tess_path, &data_dir, &test_lang) {
        Ok(()) => println!("OK   Self-test passed: Successfully recognized '12345'."),
        Err(msg) => {
            println!("FAIL Self-test failed: {msg}");
            all_passed = false;
        }
    }

    println!("=============================================");
    if all_passed {
        println!("All OCR checks passed successfully!\n");
    } else {
        println!("OCR configuration checks failed.\n");
    }
    all_passed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_bgrx_to_pgm_p5_respecting_stride() {
        // 2x2 BGRx image with 4 extra padding bytes per row (stride = 12).
        let raw = vec![
            0, 0, 0, 255, 255, 255, 255, 255, 99, 99, 99, 99, // row 0: black, white, pad
            0, 0, 255, 255, 100, 100, 100, 255, 88, 88, 88,
            88, // row 1: red (~76), gray(100), pad
        ];
        let pgm = encode_bgrx_to_pgm_p5(&raw, 2, 2);
        let expected_header = b"P5\n2 2\n255\n";
        assert!(pgm.starts_with(expected_header));
        assert_eq!(&pgm[expected_header.len()..], &[0, 255, 76, 100]);
    }

    #[test]
    fn caps_ocr_dpi_at_5000px_long_side() {
        assert_eq!(effective_ocr_dpi(595.0, 842.0, 300), 300);
        // Huge 2000pt page at 300 DPI would be 8333 px -> capped to 5000 px (180 DPI)
        assert_eq!(effective_ocr_dpi(1000.0, 2000.0, 300), 180);
    }

    #[test]
    fn classifies_garbage_characters() {
        assert!(is_garbage_char('\u{FFFD}'));
        assert!(is_garbage_char('\u{E000}')); // Private use (Co)
        assert!(is_garbage_char('\x07')); // Control
        assert!(!is_garbage_char('\n'));
        assert!(!is_garbage_char('\t'));
        assert!(!is_garbage_char('A'));
        assert!(!is_garbage_char('é'));
        assert!(!is_garbage_char('Ω'));
    }

    #[test]
    fn parses_lang_lists() {
        assert_eq!(parse_lang_list("eng+fra"), vec!["eng", "fra"]);
        assert_eq!(parse_lang_list(" eng + "), vec!["eng"]);
        assert_eq!(parse_lang_list(""), vec!["eng"]);
    }

    #[test]
    fn tesseract_command_includes_effective_dpi() {
        let cmd = build_tesseract_command(
            Path::new("tesseract"),
            Path::new("/tmp/tessdata"),
            "eng+fra",
            180,
            true,
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let pos = args
            .iter()
            .position(|a| a == "--dpi")
            .expect("missing --dpi argument");
        assert_eq!(args.get(pos + 1).map(String::as_str), Some("180"));
    }

    #[test]
    fn find_tessdata_requires_all_languages_in_same_dir() {
        let base = env::temp_dir().join(format!("split_pdf_tess_same_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(dir_a.join("eng.traineddata"), b"stub").unwrap();
        fs::write(dir_b.join("fra.traineddata"), b"stub").unwrap();

        let langs = vec!["eng".to_string(), "fra".to_string()];
        // Neither folder has both -> must not resolve when only dir_a is passed via custom_dir.
        assert!(find_tessdata(None, Some(&dir_a), &langs).is_none());

        fs::write(dir_a.join("fra.traineddata"), b"stub").unwrap();
        let found = find_tessdata(None, Some(&dir_a), &langs).expect("should find combined folder");
        assert_eq!(found, normalize_path(&dir_a));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolves_split_pdf_home_override() {
        let dir = env::temp_dir().join(format!("split_pdf_home_{}", std::process::id()));
        env::set_var("SPLIT_PDF_HOME", &dir);
        let tess = get_user_tessdata_dir();
        env::remove_var("SPLIT_PDF_HOME");
        assert_eq!(tess, dir.join("tessdata"));
    }
}
