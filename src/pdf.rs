use std::path::Path;

use anyhow::{Context, Result};
use pdfium_render::prelude::*;

pub fn init_pdfium() -> Result<Pdfium> {
    let exe_path = std::env::current_exe().context("Failed to locate current executable path")?;
    let exe_dir = exe_path
        .parent()
        .context("Executable path has no parent directory")?;
    let lib_path = Pdfium::pdfium_platform_library_name_at_path(exe_dir);
    let bindings = Pdfium::bind_to_library(&lib_path).with_context(|| {
        format!(
            "Failed to load PDFium library from '{}'. Place {} alongside the executable.",
            exe_dir.display(),
            Pdfium::pdfium_platform_library_name().to_string_lossy()
        )
    })?;
    Ok(Pdfium::new(bindings))
}

pub fn open_document<'a>(
    pdfium: &'a Pdfium,
    path: &Path,
    password: Option<&str>,
) -> Result<PdfDocument<'a>> {
    pdfium
        .load_pdf_from_file(path, password)
        .with_context(|| format!("Failed to open PDF '{}'", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::extract_page_text_sorted;

    #[test]
    fn pdfium_initializes_loads_and_extracts_text() {
        let pdfium = init_pdfium().expect("init_pdfium failed");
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
