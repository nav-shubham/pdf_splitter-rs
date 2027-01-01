use std::fs;
use std::io::IsTerminal;
use std::path::Path;

use anyhow::{bail, Context, Result};
use pdfium_render::prelude::*;

use crate::bookmarks::Chapter;
use crate::naming;
use crate::prompt;

pub fn init_pdfium() -> Result<Pdfium> {
    let exe_path = std::env::current_exe().context("Failed to locate current executable path")?;
    let exe_dir = exe_path
        .parent()
        .context("Executable path has no parent directory")?;
    init_pdfium_from_dir(exe_dir)
}

pub fn init_pdfium_from_dir(dir: &Path) -> Result<Pdfium> {
    let lib_path = Pdfium::pdfium_platform_library_name_at_path(dir);
    let bindings = Pdfium::bind_to_library(&lib_path).with_context(|| {
        format!(
            "Failed to load PDFium library from '{}'. Place {} alongside the executable.",
            dir.display(),
            Pdfium::pdfium_platform_library_name().to_string_lossy()
        )
    })?;
    Ok(Pdfium::new(bindings))
}

pub fn open_document<'a>(
    pdfium: &'a Pdfium,
    path: &Path,
    assume_yes: bool,
) -> Result<PdfDocument<'a>> {
    match pdfium.load_pdf_from_file(path, None) {
        Ok(doc) => return Ok(doc),
        Err(PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError)) => {}
        Err(err) => {
            return Err(err).with_context(|| format!("Not a valid PDF file '{}'", path.display()));
        }
    }

    println!("PDF is encrypted.");
    if let Ok(doc) = pdfium.load_pdf_from_file(path, Some("")) {
        return Ok(doc);
    }

    if assume_yes || !std::io::stdin().is_terminal() {
        bail!(
            "Password is required to open encrypted PDF '{}'.",
            path.display()
        );
    }

    loop {
        let password = prompt::prompt_password("Enter PDF password")?;
        if password.is_empty() {
            bail!("Password is required to open this encrypted PDF.");
        }
        match pdfium.load_pdf_from_file(path, Some(&password)) {
            Ok(doc) => {
                println!("PDF successfully unlocked.");
                return Ok(doc);
            }
            Err(PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError)) => {
                println!("Incorrect password. Please try again.");
            }
            Err(err) => {
                return Err(err).with_context(|| format!("Error opening PDF '{}'", path.display()));
            }
        }
    }
}

/// Split `doc` into individual chapter PDFs under `<out_dir>/pdf/`.
pub fn split_pdf_chapters(
    pdfium: &Pdfium,
    doc: &PdfDocument<'_>,
    chapters: &[Chapter],
    out_dir: &Path,
) -> Result<()> {
    let pdf_dir = out_dir.join("pdf");
    fs::create_dir_all(&pdf_dir)
        .with_context(|| format!("Failed to create output directory '{}'", pdf_dir.display()))?;

    let total_chapters = chapters.len();
    for (idx, chap) in chapters.iter().enumerate() {
        let stem = naming::format_chapter_stem(idx + 1, total_chapters, &chap.title);
        let pdf_path = pdf_dir.join(format!("{stem}.pdf"));

        let mut new_doc = pdfium
            .create_new_pdf()
            .context("Failed to create output PDF document")?;
        let start_idx = (chap.start - 1) as PdfPageIndex;
        let end_idx = (chap.end - 1) as PdfPageIndex;
        new_doc
            .pages_mut()
            .copy_page_range_from_document(doc, start_idx..=end_idx, 0)
            .with_context(|| {
                format!(
                    "Failed to copy pages {}-{} for '{}'",
                    chap.start, chap.end, stem
                )
            })?;
        new_doc
            .save_to_file(&pdf_path)
            .with_context(|| format!("Failed to save split PDF '{}'", pdf_path.display()))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::extract_page_text_sorted;

    #[test]
    fn pdfium_initializes_loads_and_extracts_text() {
        let exe_dir = std::env::current_exe()
            .expect("current_exe")
            .parent()
            .expect("parent")
            .to_path_buf();
        let lib_name = Pdfium::pdfium_platform_library_name();
        let lib_dir = if exe_dir.join(&lib_name).is_file() {
            exe_dir
        } else {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("debug")
        };
        let pdfium = init_pdfium_from_dir(&lib_dir).expect("init_pdfium_from_dir failed");
        let mut doc = pdfium.create_new_pdf().expect("create_new_pdf failed");
        let mut page = doc
            .pages_mut()
            .create_page_at_end(PdfPagePaperSize::a4())
            .expect("create_page_at_end failed");
        let font = doc.fonts_mut().helvetica();
        let mut obj =
            PdfPageTextObject::new(&doc, "Hello PDFium 12345", font, PdfPoints::new(14.0))
                .expect("create text object failed");
        obj.translate(PdfPoints::new(50.0), PdfPoints::new(700.0))
            .expect("translate failed");
        page.objects_mut()
            .add_text_object(obj)
            .expect("add_text_object failed");

        let bytes = doc.save_to_bytes().expect("save_to_bytes failed");
        let loaded = pdfium
            .load_pdf_from_byte_slice(&bytes, None)
            .expect("reload failed");
        let loaded_page = loaded.pages().get(0).expect("load page 0 failed");
        let extracted = extract_page_text_sorted(&loaded_page).expect("extract failed");
        assert!(
            extracted.contains("Hello PDFium 12345"),
            "unexpected extracted text: {extracted:?}"
        );
    }
}
