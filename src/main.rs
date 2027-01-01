mod bookmarks;
mod naming;
mod pdf;
mod text;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::Parser;

#[derive(Parser, Debug)]
#[command(
    name = "split-pdf",
    about = "Split PDFs by bookmarks or page ranges and extract UTF-8 text."
)]
struct Cli {
    /// Path to the input PDF file.
    input_pdf: PathBuf,

    /// Bookmark hierarchy level to split by (e.g. 1 or 2).
    #[arg(long)]
    level: Option<usize>,

    /// Custom output directory (defaults to <pdfname>_split).
    #[arg(long)]
    out: Option<PathBuf>,

    /// Skip creating split PDF files and write only .txt files.
    #[arg(long)]
    txt_only: bool,

    /// Skip confirmation prompts and accept defaults.
    #[arg(short = 'y', long)]
    yes: bool,
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    if !cli.input_pdf.is_file() {
        bail!("File not found: '{}'", cli.input_pdf.display());
    }

    let pdfium = pdf::init_pdfium()?;
    let doc = pdf::open_document(&pdfium, &cli.input_pdf, None)?;

    let total_pages = doc.pages().len() as usize;
    if total_pages == 0 {
        bail!("PDF has 0 pages.");
    }

    let file_name = cli
        .input_pdf
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("input.pdf");
    println!("Loaded PDF: {file_name} ({total_pages} pages)");

    let (toc, dropped_count) = bookmarks::load_toc(&doc, total_pages);
    if dropped_count > 0 {
        println!(
            "Dropped {dropped_count} invalid bookmark(s) (page <= 0 or beyond page count {total_pages})."
        );
    }

    if toc.is_empty() {
        bail!("No bookmarks found. (Range splitting is added in Stage 3.)");
    }

    let summaries = bookmarks::summarize_levels(&toc);
    let available_levels: Vec<usize> = summaries.iter().map(|s| s.level).collect();

    println!("\nBookmark Levels Found:");
    println!(
        "{:>5} | {:>16} | {:<32} | Page span",
        "Level", "No. of bookmarks", "Sample titles (first 3)"
    );
    println!("{}", "-".repeat(80));
    for s in &summaries {
        let samples = s
            .samples
            .iter()
            .map(|t| format!("'{t}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let span = if s.min_page == s.max_page {
            format!("p. {}", s.min_page)
        } else {
            format!("p. {} - {}", s.min_page, s.max_page)
        };
        println!(
            "{:>5} | {:>16} | {:<32} | {span}",
            s.level, s.count, samples
        );
    }

    let chosen_level = match cli.level {
        Some(lvl) if available_levels.contains(&lvl) => lvl,
        Some(lvl) => bail!(
            "Chosen level {lvl} does not exist in bookmarks. Available levels: {available_levels:?}"
        ),
        None => available_levels[0],
    };

    let (chapters, warnings) =
        bookmarks::build_ranges_from_toc(&toc, chosen_level, total_pages, true);
    if chapters.is_empty() {
        bail!("No chapters defined to split.");
    }
    for w in &warnings {
        println!("Warning: {w}");
    }

    let out_dir = match cli.out {
        Some(dir) => dir,
        None => {
            let stem = cli
                .input_pdf
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("output");
            PathBuf::from(format!("{stem}_split"))
        }
    };

    let txt_dir = out_dir.join("txt");
    fs::create_dir_all(&txt_dir)
        .with_context(|| format!("Failed to create output directory '{}'", txt_dir.display()))?;

    println!("\nWriting TXT output to: {}", out_dir.display());
    extract_chapters_to_txt(&doc, &chapters, &txt_dir, file_name)?;

    if !cli.txt_only {
        println!("(Note: Stage 2 extracts TXT only; PDF splitting is added in Stage 3.)");
    }

    Ok(())
}

fn extract_chapters_to_txt(
    doc: &pdfium_render::prelude::PdfDocument<'_>,
    chapters: &[bookmarks::Chapter],
    txt_dir: &Path,
    source_name: &str,
) -> Result<()> {
    let total_chapters = chapters.len();
    for (idx, chap) in chapters.iter().enumerate() {
        let stem = naming::format_chapter_stem(idx + 1, total_chapters, &chap.title);
        let txt_path = txt_dir.join(format!("{stem}.txt"));

        let page_count = chap.end - chap.start + 1;
        let pages_str = if chap.start == chap.end {
            chap.start.to_string()
        } else {
            format!("{}-{}", chap.start, chap.end)
        };

        let mut lines = vec![
            format!("Chapter: {}", chap.title),
            format!("Source: {source_name}"),
            format!("Pages: {pages_str} (Total: {page_count})"),
            "=".repeat(80),
            String::new(),
        ];

        let mut total_chars = 0usize;
        for p_num in chap.start..=chap.end {
            let page = doc
                .pages()
                .get((p_num - 1) as i32)
                .with_context(|| format!("Failed to load page {p_num}"))?;
            let page_text = text::extract_page_text_sorted(&page)?;
            total_chars += page_text.trim().chars().count();
            lines.push(format!("--- Page {p_num} ---"));
            lines.push(page_text);
            lines.push(String::new());
        }

        let content = lines.join("\n");
        fs::write(&txt_path, content.as_bytes())
            .with_context(|| format!("Failed to write '{}'", txt_path.display()))?;

        println!("  {stem}.txt  pages={pages_str} ({page_count})  chars={total_chars}");
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
