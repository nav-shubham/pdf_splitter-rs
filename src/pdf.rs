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
