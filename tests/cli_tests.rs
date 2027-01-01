use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, OnceLock};

use pdfium_render::prelude::*;

struct OutlineSpec {
    title: String,
    page: usize, // 1-based (may intentionally exceed page count for testing)
    children: Vec<OutlineSpec>,
}

fn pdf_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            c => out.push(c),
        }
    }
    out
}

/// Build a minimal valid PDF with optional nested outlines (including intentionally
/// out-of-range bookmark pages) and optional text per page.
fn write_synthetic_pdf(path: &Path, page_texts: &[Option<&str>], outlines: &[OutlineSpec]) {
    let mut objs: Vec<String> = Vec::new();
    let add = |objs: &mut Vec<String>, body: String| -> usize {
        objs.push(body);
        objs.len() // 1-based PDF object ID
    };

    let catalog_id = add(&mut objs, String::new()); // 1
    let pages_id = add(&mut objs, String::new()); // 2
    let font_id = add(
        &mut objs,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ); // 3

    let mut page_ids = Vec::with_capacity(page_texts.len());
    for text in page_texts {
        let content_stream = match text {
            Some(t) => format!("BT /F1 12 Tf 50 750 Td ({}) Tj ET", pdf_escape(t)),
            None => "0.2 0.2 0.2 RG 0.95 0.95 0.95 rg 50 50 400 700 re B".to_string(),
        };
        let content_id = add(
            &mut objs,
            format!(
                "<< /Length {} >>\nstream\n{}\nendstream",
                content_stream.len(),
                content_stream
            ),
        );
        let page_id = add(
            &mut objs,
            format!(
                "<< /Type /Page /Parent {pages_id} 0 R /MediaBox [0 0 595 842] \
                 /Resources << /Font << /F1 {font_id} 0 R >> >> /Contents {content_id} 0 R >>"
            ),
        );
        page_ids.push(page_id);
    }

    let kids = page_ids
        .iter()
        .map(|id| format!("{id} 0 R"))
        .collect::<Vec<_>>()
        .join(" ");
    objs[pages_id - 1] = format!(
        "<< /Type /Pages /Kids [{kids}] /Count {} >>",
        page_ids.len()
    );

    let outlines_ref = if outlines.is_empty() {
        String::new()
    } else {
        let root_id = add(&mut objs, String::new());

        fn emit_level(
            objs: &mut Vec<String>,
            parent_id: usize,
            page_ids: &[usize],
            items: &[OutlineSpec],
        ) -> (usize, usize, usize) {
            let ids: Vec<usize> = items
                .iter()
                .map(|_| {
                    objs.push(String::new());
                    objs.len()
                })
                .collect();

            let mut total_count = items.len();
            for (i, spec) in items.iter().enumerate() {
                let id = ids[i];
                let prev = if i > 0 {
                    format!(" /Prev {} 0 R", ids[i - 1])
                } else {
                    String::new()
                };
                let next = if i + 1 < ids.len() {
                    format!(" /Next {} 0 R", ids[i + 1])
                } else {
                    String::new()
                };
                let child_part = if spec.children.is_empty() {
                    String::new()
                } else {
                    let (first, last, count) = emit_level(objs, id, page_ids, &spec.children);
                    total_count += count;
                    format!(" /First {first} 0 R /Last {last} 0 R /Count {count}")
                };

                // Intentionally emit a dangling /Dest page index if beyond total_pages.
                let dest = if spec.page >= 1 && spec.page <= page_ids.len() {
                    format!("[{} 0 R /XYZ 0 842 0]", page_ids[spec.page - 1])
                } else {
                    // Point to a non-existent object reference so PDFium fails to resolve it.
                    "[99999 0 R /Fit]".to_string()
                };

                objs[id - 1] = format!(
                    "<< /Title ({}) /Parent {parent_id} 0 R{prev}{next}{child_part} /Dest {dest} >>",
                    pdf_escape(&spec.title)
                );
            }
            (ids[0], ids[ids.len() - 1], total_count)
        }

        let (first, last, count) = emit_level(&mut objs, root_id, &page_ids, outlines);
        objs[root_id - 1] =
            format!("<< /Type /Outlines /First {first} 0 R /Last {last} 0 R /Count {count} >>");
        format!(" /Outlines {root_id} 0 R")
    };

    objs[catalog_id - 1] = format!("<< /Type /Catalog /Pages {pages_id} 0 R{outlines_ref} >>");

    let mut pdf = String::from("%PDF-1.4\n");
    let mut offsets = Vec::with_capacity(objs.len() + 1);
    offsets.push(0usize);
    for (idx, body) in objs.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.push_str(&format!("{} 0 obj\n{body}\nendobj\n", idx + 1));
    }

    let xref_pos = pdf.len();
    pdf.push_str(&format!("xref\n0 {}\n", objs.len() + 1));
    pdf.push_str("0000000000 65535 f \n");
    for off in offsets.iter().skip(1) {
        pdf.push_str(&format!("{off:010} 00000 n \n"));
    }
    pdf.push_str(&format!(
        "trailer\n<< /Size {} /Root {catalog_id} 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
        objs.len() + 1
    ));

    fs::write(path, pdf.as_bytes()).expect("write synthetic PDF");
}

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
        let bindings = Pdfium::bind_to_library(&lib_path).expect("bind pdfium for test assert");
        Mutex::new(Pdfium::new(bindings))
    });
    let guard = mu.lock().expect("lock pdfium");
    f(&guard)
}

fn run_cli(args: &[&str]) -> Output {
    let bin = bin_path();
    ensure_pdfium_next_to_bin(&bin);
    Command::new(bin)
        .args(args)
        .output()
        .expect("execute split-pdf")
}

fn sorted_files(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .expect("read_dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some(ext))
        .collect();
    files.sort();
    files
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("split_pdf_int_{name}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn test_1_nested_bookmarks() {
    let dir = temp_dir("nested");
    let pdf_path = dir.join("nested_bookmarks.pdf");
    let texts: Vec<String> = (1..=15)
        .map(|i| format!("Nested Bookmarks Document - Page {i}"))
        .collect();
    let text_refs: Vec<Option<&str>> = texts.iter().map(|s| Some(s.as_str())).collect();
    let outlines = vec![
        OutlineSpec {
            title: "Chapter 1: Foundations".into(),
            page: 1,
            children: vec![
                OutlineSpec {
                    title: "Section 1.1: Background".into(),
                    page: 3,
                    children: vec![OutlineSpec {
                        title: "Subsection 1.1.1: Deep Dive".into(),
                        page: 4,
                        children: vec![],
                    }],
                },
                OutlineSpec {
                    title: "Section 1.2: Architecture".into(),
                    page: 6,
                    children: vec![],
                },
            ],
        },
        OutlineSpec {
            title: "Chapter 2: Methodology".into(),
            page: 9,
            children: vec![OutlineSpec {
                title: "Section 2.1: Implementation".into(),
                page: 11,
                children: vec![],
            }],
        },
        OutlineSpec {
            title: "Chapter 3: Results".into(),
            page: 13,
            children: vec![OutlineSpec {
                title: "Section 3.1: Discussion".into(),
                page: 14,
                children: vec![],
            }],
        },
    ];
    write_synthetic_pdf(&pdf_path, &text_refs, &outlines);

    // Level 1: 3 chapters (8, 4, 3 pages)
    let out_l1 = dir.join("out_l1");
    let res1 = run_cli(&[
        pdf_path.to_str().unwrap(),
        "--level",
        "1",
        "--out",
        out_l1.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        res1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res1.stderr)
    );
    let pdfs_l1 = sorted_files(&out_l1.join("pdf"), "pdf");
    let txts_l1 = sorted_files(&out_l1.join("txt"), "txt");
    assert_eq!(pdfs_l1.len(), 3);
    assert_eq!(txts_l1.len(), 3);
    let counts_l1: Vec<usize> = with_pdfium(|pdfium| {
        pdfs_l1
            .iter()
            .map(|p| pdfium.load_pdf_from_file(p, None).unwrap().pages().len() as usize)
            .collect()
    });
    assert_eq!(counts_l1, vec![8, 4, 3]);

    // Level 2: 7 chapters; Section 1.1 keeps level-3 deep dive inside (p3-5 = 3 pages)
    let out_l2 = dir.join("out_l2");
    let res2 = run_cli(&[
        pdf_path.to_str().unwrap(),
        "--level",
        "2",
        "--out",
        out_l2.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        res2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res2.stderr)
    );
    let pdfs_l2 = sorted_files(&out_l2.join("pdf"), "pdf");
    let txts_l2 = sorted_files(&out_l2.join("txt"), "txt");
    assert_eq!(pdfs_l2.len(), 7);
    assert_eq!(txts_l2.len(), 7);
    let sec_1_1_pages = with_pdfium(|pdfium| {
        pdfium
            .load_pdf_from_file(&pdfs_l2[1], None)
            .unwrap()
            .pages()
            .len()
    });
    assert_eq!(sec_1_1_pages, 3);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_2_no_bookmarks_ranges() {
    let dir = temp_dir("ranges");
    let pdf_path = dir.join("no_bookmarks.pdf");
    let texts: Vec<String> = (1..=25)
        .map(|i| format!("No Bookmarks Document - Page {i}"))
        .collect();
    let text_refs: Vec<Option<&str>> = texts.iter().map(|s| Some(s.as_str())).collect();
    write_synthetic_pdf(&pdf_path, &text_refs, &[]);

    // 1-5,6-end
    let out_r = dir.join("out_ranges");
    let res1 = run_cli(&[
        pdf_path.to_str().unwrap(),
        "--ranges",
        "1-5,6-end",
        "--out",
        out_r.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        res1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res1.stderr)
    );
    let pdfs_r = sorted_files(&out_r.join("pdf"), "pdf");
    assert_eq!(pdfs_r.len(), 2);
    let counts_r: Vec<usize> = with_pdfium(|pdfium| {
        pdfs_r
            .iter()
            .map(|p| pdfium.load_pdf_from_file(p, None).unwrap().pages().len() as usize)
            .collect()
    });
    assert_eq!(counts_r, vec![5, 20]);

    // every 10
    let out_e = dir.join("out_every");
    let res2 = run_cli(&[
        pdf_path.to_str().unwrap(),
        "--ranges",
        "every 10",
        "--out",
        out_e.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        res2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res2.stderr)
    );
    let pdfs_e = sorted_files(&out_e.join("pdf"), "pdf");
    assert_eq!(pdfs_e.len(), 3);
    let counts_e: Vec<usize> = with_pdfium(|pdfium| {
        pdfs_e
            .iter()
            .map(|p| pdfium.load_pdf_from_file(p, None).unwrap().pages().len() as usize)
            .collect()
    });
    assert_eq!(counts_e, vec![10, 10, 5]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_3_invalid_and_shared_bookmarks() {
    let dir = temp_dir("invalid_shared");
    let pdf_path = dir.join("invalid_and_shared.pdf");
    let texts: Vec<String> = (1..=9).map(|i| format!("Page {i} text content")).collect();
    let text_refs: Vec<Option<&str>> = texts.iter().map(|s| Some(s.as_str())).collect();
    let outlines = vec![
        OutlineSpec {
            title: "Chapter 1: Start".into(),
            page: 1,
            children: vec![],
        },
        OutlineSpec {
            title: "Shared Chapter 2A".into(),
            page: 5,
            children: vec![],
        },
        OutlineSpec {
            title: "Shared Chapter 2B".into(),
            page: 5,
            children: vec![],
        },
        OutlineSpec {
            title: "Chapter 3: Middle".into(),
            page: 8,
            children: vec![],
        },
        OutlineSpec {
            title: "Beyond Range 1".into(),
            page: 12,
            children: vec![],
        },
        OutlineSpec {
            title: "Beyond Range 2".into(),
            page: 15,
            children: vec![],
        },
    ];
    write_synthetic_pdf(&pdf_path, &text_refs, &outlines);

    let out = dir.join("out");
    let res = run_cli(&[
        pdf_path.to_str().unwrap(),
        "--level",
        "1",
        "--ocr",
        "off",
        "--out",
        out.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        res.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(
        stdout.contains("Dropped 2 invalid bookmark(s)"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("both start on page 5"), "stdout: {stdout}");

    let pdfs = sorted_files(&out.join("pdf"), "pdf");
    assert_eq!(pdfs.len(), 4);
    let shared_pages = with_pdfium(|pdfium| {
        pdfium
            .load_pdf_from_file(&pdfs[1], None)
            .unwrap()
            .pages()
            .len()
    });
    assert_eq!(shared_pages, 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_4_illegal_titles() {
    let dir = temp_dir("illegal_titles");
    let pdf_path = dir.join("illegal_titles.pdf");
    let texts: Vec<String> = (1..=8).map(|i| format!("Illegal title page {i}")).collect();
    let text_refs: Vec<Option<&str>> = texts.iter().map(|s| Some(s.as_str())).collect();
    let long_title = format!(
        "Chapter 3 - Very Long Title {} Details",
        "ExtremelyDescriptiveAnalysisAndFindings".repeat(4)
    );
    let outlines = vec![
        OutlineSpec {
            title: r#"What is <Python>? / Why "PyMuPDF": Part *1* | Version: 2.0?"#.into(),
            page: 1,
            children: vec![],
        },
        OutlineSpec {
            title: "CON".into(),
            page: 3,
            children: vec![],
        },
        OutlineSpec {
            title: long_title,
            page: 5,
            children: vec![],
        },
        OutlineSpec {
            title: "Chapter 4: Trailing Dots and Spaces...   ".into(),
            page: 7,
            children: vec![],
        },
    ];
    write_synthetic_pdf(&pdf_path, &text_refs, &outlines);

    let out = dir.join("out");
    let res = run_cli(&[
        pdf_path.to_str().unwrap(),
        "--level",
        "1",
        "--ocr",
        "off",
        "--out",
        out.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        res.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let pdfs = sorted_files(&out.join("pdf"), "pdf");
    let txts = sorted_files(&out.join("txt"), "txt");
    assert_eq!(pdfs.len(), 4);
    assert_eq!(txts.len(), 4);

    let con_name = pdfs[1].file_name().unwrap().to_string_lossy();
    assert!(con_name.contains("CON_"), "got: {con_name}");
    let long_name = pdfs[2].file_name().unwrap().to_string_lossy();
    assert!(
        long_name.chars().count() < 120,
        "got len: {}",
        long_name.chars().count()
    );
    let illegal = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
    for p in pdfs.iter().chain(txts.iter()) {
        let name = p.file_name().unwrap().to_string_lossy();
        assert!(
            !name.chars().any(|c| illegal.contains(&c)),
            "illegal char in {name}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_5_scanned_pdf_warning() {
    let dir = temp_dir("scanned");
    let pdf_path = dir.join("scanned_pdf.pdf");
    let text_refs = vec![None, None, None];
    let outlines = vec![
        OutlineSpec {
            title: "Scanned Section 1".into(),
            page: 1,
            children: vec![],
        },
        OutlineSpec {
            title: "Scanned Section 2".into(),
            page: 2,
            children: vec![],
        },
        OutlineSpec {
            title: "Scanned Section 3".into(),
            page: 3,
            children: vec![],
        },
    ];
    write_synthetic_pdf(&pdf_path, &text_refs, &outlines);

    let out = dir.join("out");
    let res = run_cli(&[
        pdf_path.to_str().unwrap(),
        "--level",
        "1",
        "--ocr",
        "off",
        "--out",
        out.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        res.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(
        stdout.contains("no text layer, OCR needed"),
        "stdout: {stdout}"
    );
    assert_eq!(sorted_files(&out.join("txt"), "txt").len(), 3);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_6_txt_only() {
    let dir = temp_dir("txt_only");
    let pdf_path = dir.join("nested_bookmarks.pdf");
    let texts: Vec<String> = (1..=6)
        .map(|i| format!("Page {i} content text here."))
        .collect();
    let text_refs: Vec<Option<&str>> = texts.iter().map(|s| Some(s.as_str())).collect();
    let outlines = vec![
        OutlineSpec {
            title: "Ch 1".into(),
            page: 1,
            children: vec![],
        },
        OutlineSpec {
            title: "Ch 2".into(),
            page: 4,
            children: vec![],
        },
    ];
    write_synthetic_pdf(&pdf_path, &text_refs, &outlines);

    let out = dir.join("out");
    let res = run_cli(&[
        pdf_path.to_str().unwrap(),
        "--level",
        "1",
        "--txt-only",
        "--out",
        out.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        res.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(!out.join("pdf").exists());
    assert_eq!(sorted_files(&out.join("txt"), "txt").len(), 2);

    let _ = fs::remove_dir_all(&dir);
}
