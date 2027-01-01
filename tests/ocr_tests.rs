use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, OnceLock};

use pdfium_render::prelude::*;

fn bin_path() -> PathBuf {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_split-pdf"));
    if exe.is_file() {
        return exe;
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("debug")
        .join(if cfg!(windows) {
            "split-pdf.exe"
        } else {
            "split-pdf"
        })
}

fn ensure_pdfium_next_to_bin(bin: &Path) {
    let lib_name = Pdfium::pdfium_platform_library_name();
    let bin_dir = bin.parent().expect("bin parent");
    let dest = bin_dir.join(&lib_name);
    if !dest.is_file() {
        let fallback = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("debug")
            .join(&lib_name);
        if fallback.is_file() {
            let _ = fs::copy(fallback, dest);
        }
    }
}

fn with_pdfium<R>(f: impl FnOnce(&Pdfium) -> R) -> R {
    static PDFIUM: OnceLock<Mutex<Pdfium>> = OnceLock::new();
    let mu = PDFIUM.get_or_init(|| {
        let lib_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("debug");
        let lib_path = Pdfium::pdfium_platform_library_name_at_path(&lib_dir);
        let bindings = Pdfium::bind_to_library(&lib_path).expect("bind pdfium for ocr tests");
        Mutex::new(Pdfium::new(bindings))
    });
    let guard = mu.lock().expect("lock pdfium");
    f(&guard)
}

fn run_cli(args: &[&str], env_overrides: &[(&str, Option<&str>)]) -> Output {
    let bin = bin_path();
    ensure_pdfium_next_to_bin(&bin);
    let mut cmd = Command::new(bin);
    cmd.args(args);
    for (k, v) in env_overrides {
        match v {
            Some(val) => {
                cmd.env(k, val);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }
    cmd.output().expect("execute split-pdf")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("split_pdf_ocr_{name}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

enum PageKind<'a> {
    Text(&'a str),
    Scanned(&'a str),
}

/// Build a PDF mixing real text pages and image-only scanned pages (rendered via PDFium
/// to raw DeviceGray streams — zero external image crates required).
fn write_ocr_test_pdf(path: &Path, pages: &[PageKind<'_>]) {
    let rendered_scans: Vec<(usize, usize, Vec<u8>)> = with_pdfium(|pdfium| {
        pages
            .iter()
            .filter_map(|p| match p {
                PageKind::Scanned(text) => {
                    let mut doc = pdfium.create_new_pdf().unwrap();
                    let mut page = doc
                        .pages_mut()
                        .create_page_at_end(PdfPagePaperSize::new_custom(
                            PdfPoints::new(400.0),
                            PdfPoints::new(160.0),
                        ))
                        .unwrap();
                    let font = doc.fonts_mut().helvetica();
                    let mut obj =
                        PdfPageTextObject::new(&doc, text, font, PdfPoints::new(20.0)).unwrap();
                    obj.translate(PdfPoints::new(25.0), PdfPoints::new(70.0))
                        .unwrap();
                    page.objects_mut().add_text_object(obj).unwrap();
                    let bytes = doc.save_to_bytes().unwrap();
                    let loaded = pdfium.load_pdf_from_byte_slice(&bytes, None).unwrap();
                    let lp = loaded.pages().get(0).unwrap();
                    let w = (400.0_f32 * 150.0 / 72.0).round() as i32;
                    let h = (160.0_f32 * 150.0 / 72.0).round() as i32;
                    let cfg = PdfRenderConfig::new()
                        .set_target_size(w, h)
                        .set_format(PdfBitmapFormat::BGRx)
                        .set_clear_color(PdfColor::WHITE)
                        .use_grayscale_rendering(true);
                    let bmp = lp.render_with_config(&cfg).unwrap();
                    let bw = bmp.width() as usize;
                    let bh = bmp.height() as usize;
                    let raw = bmp.as_raw_bytes();
                    let stride = raw.len() / bh;
                    let mut packed = Vec::with_capacity(bw * bh);
                    for r in 0..bh {
                        let rs = r * stride;
                        for c in 0..bw {
                            let px = rs + c * 4;
                            let luma = (299 * raw[px + 2] as u32
                                + 587 * raw[px + 1] as u32
                                + 114 * raw[px] as u32
                                + 500)
                                / 1000;
                            packed.push(luma as u8);
                        }
                    }
                    Some((bw, bh, packed))
                }
                PageKind::Text(_) => None,
            })
            .collect()
    });

    let mut pdf = Vec::from(&b"%PDF-1.4\n"[..]);
    let mut offsets: Vec<usize> = vec![0];
    let mut next_obj = 4usize;

    let push_obj =
        |pdf: &mut Vec<u8>, offsets: &mut Vec<usize>, next_obj: &mut usize, body: &[u8]| -> usize {
            let id = *next_obj;
            *next_obj += 1;
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
            id
        };

    // Reserve ids 1 (Catalog), 2 (Pages), 3 (Font)
    let font_obj_body = b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";
    let mut page_ids = Vec::new();
    let mut scan_idx = 0usize;

    // We'll write objects in order starting at 4 by inserting placeholders for 1,2,3.
    let mut deferred: Vec<Vec<u8>> = vec![Vec::new(), Vec::new(), font_obj_body.to_vec()];

    let mut pending_objs: Vec<Vec<u8>> = Vec::new();
    for p in pages {
        match p {
            PageKind::Text(txt) => {
                let esc = txt
                    .replace('\\', "\\\\")
                    .replace('(', "\\(")
                    .replace(')', "\\)");
                let stream = format!("BT /F1 14 Tf 30 90 Td ({esc}) Tj ET");
                let content_id = next_obj;
                next_obj += 1;
                pending_objs.push(
                    format!(
                        "<< /Length {} >>\nstream\n{stream}\nendstream",
                        stream.len()
                    )
                    .into_bytes(),
                );
                let page_id = next_obj;
                next_obj += 1;
                pending_objs.push(
                    format!(
                        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 160] \
                         /Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
                    )
                    .into_bytes(),
                );
                page_ids.push(page_id);
            }
            PageKind::Scanned(_) => {
                let (bw, bh, pixels) = &rendered_scans[scan_idx];
                scan_idx += 1;
                let img_id = next_obj;
                next_obj += 1;
                let mut img_obj = format!(
                    "<< /Type /XObject /Subtype /Image /Width {bw} /Height {bh} \
                     /ColorSpace /DeviceGray /BitsPerComponent 8 /Length {} >>\nstream\n",
                    pixels.len()
                )
                .into_bytes();
                img_obj.extend_from_slice(pixels);
                img_obj.extend_from_slice(b"\nendstream");
                pending_objs.push(img_obj);

                let stream = "q 400 0 0 160 0 0 cm /Im0 Do Q";
                let content_id = next_obj;
                next_obj += 1;
                pending_objs.push(
                    format!(
                        "<< /Length {} >>\nstream\n{stream}\nendstream",
                        stream.len()
                    )
                    .into_bytes(),
                );

                let page_id = next_obj;
                next_obj += 1;
                pending_objs.push(
                    format!(
                        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 160] \
                         /Resources << /XObject << /Im0 {img_id} 0 R >> >> /Contents {content_id} 0 R >>"
                    )
                    .into_bytes(),
                );
                page_ids.push(page_id);
            }
        }
    }

    let kids = page_ids
        .iter()
        .map(|id| format!("{id} 0 R"))
        .collect::<Vec<_>>()
        .join(" ");
    deferred[0] = b"<< /Type /Catalog /Pages 2 0 R >>".to_vec();
    deferred[1] = format!(
        "<< /Type /Pages /Kids [{kids}] /Count {} >>",
        page_ids.len()
    )
    .into_bytes();

    let mut write_id = 1usize;
    for body in deferred.into_iter().chain(pending_objs) {
        push_obj(&mut pdf, &mut offsets, &mut write_id, &body);
    }

    let xref_pos = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {write_id}\n").as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for off in offsets.iter().skip(1) {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!("trailer\n<< /Size {write_id} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n")
            .as_bytes(),
    );

    fs::write(path, &pdf).expect("write ocr test pdf");
}

fn sorted_txts(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .expect("read txt dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("txt"))
        .collect();
    files.sort();
    files
}

#[test]
fn ocr_1_check_ocr_passes() {
    let res = run_cli(&["--check-ocr"], &[]);
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(
        res.status.success(),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(stdout.contains("Tesseract executable:"), "stdout: {stdout}");
    assert!(stdout.contains("Self-test passed:"), "stdout: {stdout}");
    assert!(
        stdout.contains("All OCR checks passed successfully!"),
        "stdout: {stdout}"
    );
}

#[test]
fn ocr_2_fully_scanned_pdf() {
    let dir = temp_dir("scanned");
    let pdf = dir.join("scanned.pdf");
    write_ocr_test_pdf(
        &pdf,
        &[
            PageKind::Scanned("QUICK BROWN FOX 101"),
            PageKind::Scanned("FIVE DOZEN JUGS 102"),
        ],
    );
    let out = dir.join("out");
    let res = run_cli(
        &[
            pdf.to_str().unwrap(),
            "--ranges",
            "1,2",
            "--out",
            out.to_str().unwrap(),
            "--yes",
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(res.status.success(), "stdout: {stdout}");

    let txts = sorted_txts(&out.join("txt"));
    assert_eq!(txts.len(), 2);
    let c1 = fs::read_to_string(&txts[0]).unwrap();
    let c2 = fs::read_to_string(&txts[1]).unwrap();
    assert!(c1.contains("--- Page 1 (OCR) ---"), "c1: {c1}");
    assert!(c2.contains("--- Page 2 (OCR) ---"), "c2: {c2}");
    assert!(
        c1.to_ascii_lowercase().contains("fox") || c1.contains("101"),
        "c1: {c1}"
    );
    assert!(
        c2.to_ascii_lowercase().contains("jug") || c2.contains("102"),
        "c2: {c2}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ocr_3_mixed_pdf_only_ocrs_scanned_pages() {
    let dir = temp_dir("mixed");
    let pdf = dir.join("mixed.pdf");
    write_ocr_test_pdf(
        &pdf,
        &[
            PageKind::Text("Digital page one has plenty of readable text exceeding 25 chars."),
            PageKind::Scanned("SCANNED TARGET 202"),
        ],
    );
    let out = dir.join("out");
    let res = run_cli(
        &[
            pdf.to_str().unwrap(),
            "--ranges",
            "1-2",
            "--out",
            out.to_str().unwrap(),
            "--yes",
        ],
        &[],
    );
    assert!(res.status.success());
    let txts = sorted_txts(&out.join("txt"));
    let content = fs::read_to_string(&txts[0]).unwrap();
    assert!(content.contains("--- Page 1 ---"), "content: {content}");
    assert!(
        !content.contains("--- Page 1 (OCR) ---"),
        "content: {content}"
    );
    assert!(
        content.contains("--- Page 2 (OCR) ---"),
        "content: {content}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ocr_4_bad_tessdata_prefix_falls_back() {
    let dir = temp_dir("bad_prefix");
    let pdf = dir.join("scan.pdf");
    write_ocr_test_pdf(&pdf, &[PageKind::Scanned("FALLBACK CHECK 303")]);
    let out = dir.join("out");
    let bogus = dir.join("does_not_exist_tessdata");
    let res = run_cli(
        &[
            pdf.to_str().unwrap(),
            "--ranges",
            "1",
            "--out",
            out.to_str().unwrap(),
            "--yes",
        ],
        &[("TESSDATA_PREFIX", Some(bogus.to_str().unwrap()))],
    );
    assert!(res.status.success());
    let content = fs::read_to_string(&sorted_txts(&out.join("txt"))[0]).unwrap();
    assert!(
        content.contains("--- Page 1 (OCR) ---"),
        "content: {content}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ocr_5_missing_tesseract_warns_and_writes_pdfs() {
    let dir = temp_dir("missing_tess");
    let pdf = dir.join("scan.pdf");
    write_ocr_test_pdf(&pdf, &[PageKind::Scanned("MISSING TESS 404")]);
    let out = dir.join("out");
    let bad_exe = dir.join(if cfg!(windows) {
        "no_such_tesseract.exe"
    } else {
        "no_such_tesseract"
    });
    let res = run_cli(
        &[
            pdf.to_str().unwrap(),
            "--ranges",
            "1",
            "--out",
            out.to_str().unwrap(),
            "--tesseract-path",
            bad_exe.to_str().unwrap(),
            "--yes",
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(res.status.success(), "stdout: {stdout}");
    assert!(stdout.contains("Tesseract not found"), "stdout: {stdout}");
    assert!(
        stdout.contains("OCR unavailable: Tesseract not found"),
        "stdout: {stdout}"
    );
    assert_eq!(fs::read_dir(out.join("pdf")).unwrap().count(), 1);
    assert_eq!(fs::read_dir(out.join("txt")).unwrap().count(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ocr_6_missing_lang_reports_file_source_and_tooldata_path() {
    let dir = temp_dir("missing_lang");
    let fake_home = dir.join("custom_home");
    let res = run_cli(
        &["--check-ocr", "--ocr-lang", "zzz_nonexistent"],
        &[("SPLIT_PDF_HOME", Some(fake_home.to_str().unwrap()))],
    );
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(!res.status.success(), "expected non-zero exit: {stdout}");
    assert!(
        stdout.contains("zzz_nonexistent.traineddata"),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains("tesseract-ocr/tessdata_fast"),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains(&fake_home.join("tessdata").display().to_string()),
        "stdout: {stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ocr_7_shared_page_ocrd_once() {
    let dir = temp_dir("shared_cache");
    let pdf = dir.join("shared.pdf");
    write_ocr_test_pdf(
        &pdf,
        &[
            PageKind::Text("Chapter one digital text with plenty of characters here."),
            PageKind::Scanned("SHARED PAGE 99999"),
            PageKind::Text("Chapter two digital text with plenty of characters here."),
        ],
    );
    let out = dir.join("out");
    let res = run_cli(
        &[
            pdf.to_str().unwrap(),
            "--ranges",
            "1-2,2-3",
            "--out",
            out.to_str().unwrap(),
            "--yes",
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(res.status.success(), "stdout: {stdout}");
    assert!(stdout.contains("OCR needed on 1 pages"), "stdout: {stdout}");
    assert!(stdout.contains("OCR page 1/1"), "stdout: {stdout}");

    let txts = sorted_txts(&out.join("txt"));
    assert_eq!(txts.len(), 2);
    let c1 = fs::read_to_string(&txts[0]).unwrap();
    let c2 = fs::read_to_string(&txts[1]).unwrap();
    assert!(c1.contains("--- Page 2 (OCR) ---"), "c1: {c1}");
    assert!(c2.contains("--- Page 2 (OCR) ---"), "c2: {c2}");
    assert!(
        c1.contains("99999") && c2.contains("99999"),
        "c1={c1}\nc2={c2}"
    );
    let _ = fs::remove_dir_all(&dir);
}
