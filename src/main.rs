mod bookmarks;
mod naming;
mod pdf;
mod prompt;
mod ranges;
mod text;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::Parser;
use pdfium_render::prelude::*;

#[derive(Parser, Debug)]
#[command(
    name = "split-pdf",
    about = "Split a PDF into chapters/parts and convert each to a UTF-8 text file."
)]
struct Cli {
    /// Path to the input PDF file (prompted if missing).
    input_pdf: Option<PathBuf>,

    /// Bookmark hierarchy level to split by (e.g. 1 or 2).
    #[arg(long)]
    level: Option<usize>,

    /// Page ranges (e.g. '1-10,11-25,26-end' or 'every 20').
    #[arg(long)]
    ranges: Option<String>,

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

struct ReportRow {
    file: String,
    pages: String,
    chars: usize,
    warnings: String,
}

enum RunOutcome {
    Done,
    Aborted,
}

fn format_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn print_level_table(summaries: &[bookmarks::LevelSummary]) {
    println!("\nBookmark Levels Found:");
    println!(
        "{:>5} | {:>16} | {:<36} | Page span",
        "Level", "No. of bookmarks", "Sample titles (first 3)"
    );
    println!("{}", "-".repeat(80));
    for s in summaries {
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
            "{:>5} | {:>16} | {:<36} | {span}",
            s.level, s.count, samples
        );
    }
}

fn print_preview_table(chapters: &[bookmarks::Chapter]) {
    println!("\nSplit Plan Preview:");
    println!(
        "{:>4} | {:<40} | {:^13} | {:>10}",
        "No.", "Title", "Pages", "Page count"
    );
    println!("{}", "-".repeat(80));
    for (idx, chap) in chapters.iter().enumerate() {
        let pages_str = if chap.start == chap.end {
            chap.start.to_string()
        } else {
            format!("{} - {}", chap.start, chap.end)
        };
        let count = chap.end - chap.start + 1;
        println!(
            "{:>4} | {:<40} | {:^13} | {:>10}",
            idx + 1,
            chap.title,
            pages_str,
            count
        );
    }
}

fn print_report_table(rows: &[ReportRow], out_dir: &Path, txt_only: bool) {
    println!("\nSplit & Extraction Summary:");
    println!(
        "{:<42} | {:^12} | {:>10} | Warnings",
        "File", "Pages", "Characters"
    );
    println!("{}", "-".repeat(90));
    for r in rows {
        println!(
            "{:<42} | {:^12} | {:>10} | {}",
            r.file,
            r.pages,
            format_thousands(r.chars),
            r.warnings
        );
    }

    let mut all_warnings: Vec<String> = Vec::new();
    for r in rows {
        if r.warnings != "-" {
            for part in r.warnings.split("; ") {
                if !all_warnings.iter().any(|w| w == part) {
                    all_warnings.push(part.to_string());
                }
            }
        }
    }

    if !all_warnings.is_empty() {
        println!("\nWarnings summary:");
        for w in &all_warnings {
            println!("  • {w}");
        }
    }

    let abs_out = fs::canonicalize(out_dir).unwrap_or_else(|_| out_dir.to_path_buf());
    println!("\nProcessing complete!");
    println!("Output folder: {}", abs_out.display());
    if txt_only {
        println!("(Note: --txt-only active; PDF splits skipped.)");
    }
}

fn run() -> Result<RunOutcome> {
    let cli = Cli::parse();

    // Step 1: Resolve PDF path
    let pdf_path = match cli.input_pdf {
        Some(p) => p,
        None => PathBuf::from(prompt::prompt_path("Enter path to PDF file")?),
    };
    if !pdf_path.is_file() {
        bail!("File not found: '{}'", pdf_path.display());
    }

    let pdfium = pdf::init_pdfium()?;
    let doc = pdf::open_document(&pdfium, &pdf_path, cli.yes)?;

    let total_pages = doc.pages().len() as usize;
    if total_pages == 0 {
        bail!("PDF has 0 pages.");
    }

    let file_name = pdf_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("input.pdf");
    println!("Loaded PDF: {file_name} ({total_pages} pages)");

    // Step 2: Load bookmarks and build chapter plan
    let (toc, dropped_count) = bookmarks::load_toc(&doc, total_pages);
    if dropped_count > 0 {
        println!(
            "Dropped {dropped_count} invalid bookmark(s) (page <= 0 or beyond page count {total_pages})."
        );
    }

    let use_ranges = cli.ranges.is_some() || toc.is_empty();
    let (chapters, workflow_warnings) = if !use_ranges {
        let summaries = bookmarks::summarize_levels(&toc);
        let available_levels: Vec<usize> = summaries.iter().map(|s| s.level).collect();
        print_level_table(&summaries);

        let chosen_level = match cli.level {
            Some(lvl) if available_levels.contains(&lvl) => lvl,
            Some(lvl) => bail!(
                "Chosen level {lvl} does not exist in bookmarks. Available levels: {available_levels:?}"
            ),
            None if cli.yes => available_levels[0],
            None => prompt::prompt_level(&available_levels)?,
        };

        let mut boundaries: Vec<&bookmarks::Bookmark> =
            toc.iter().filter(|bm| bm.level <= chosen_level).collect();
        boundaries.sort_by_key(|bm| bm.page);

        let include_front_matter = if let Some(first) = boundaries.first() {
            if first.page > 1 && !cli.yes {
                prompt::prompt_confirm(
                    &format!(
                        "First bookmark starts on page {}. Include Front matter (pages 1-{})?",
                        first.page,
                        first.page - 1
                    ),
                    true,
                )?
            } else {
                true
            }
        } else {
            true
        };

        bookmarks::build_ranges_from_toc(&toc, chosen_level, total_pages, include_front_matter)
    } else {
        if toc.is_empty() && cli.ranges.is_none() {
            println!("No bookmarks found.");
        }

        let mut range_arg = cli.ranges.clone();
        loop {
            let input = match range_arg.take() {
                Some(r) => r,
                None => prompt::prompt_line(
                    "Enter page ranges (e.g. '1-10, 11-25, 26-end' or 'every 20')",
                )?,
            };

            match ranges::parse_page_ranges(&input, total_pages) {
                Ok(res) => break res,
                Err(err) => {
                    println!("Range syntax error: {err}");
                    if cli.ranges.is_some() {
                        return Err(err);
                    }
                }
            }
        }
    };

    if chapters.is_empty() {
        bail!("No chapters or ranges defined to split.");
    }

    for w in &workflow_warnings {
        println!("Warning: {w}");
    }
    if !workflow_warnings.is_empty()
        && !cli.yes
        && !prompt::prompt_confirm("Anomalies/warnings were detected. Proceed anyway?", true)?
    {
        println!("Operation aborted by user.");
        return Ok(RunOutcome::Aborted);
    }

    // Step 3: Preview and confirm
    print_preview_table(&chapters);
    if !cli.yes && !prompt::prompt_confirm("Proceed with split?", true)? {
        println!("Split cancelled by user.");
        return Ok(RunOutcome::Aborted);
    }

    // Step 4: Resolve output directory (prompted before writing / heavy work)
    let base_out_dir = match cli.out {
        Some(dir) => dir,
        None => {
            let stem = pdf_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("output");
            PathBuf::from(format!("{stem}_split"))
        }
    };
    let Some(out_dir) = prompt::resolve_output_dir(&base_out_dir, cli.yes)? else {
        println!("Operation aborted by user.");
        return Ok(RunOutcome::Aborted);
    };

    println!("Writing output to: {}", out_dir.display());

    // Step 5: Split PDF (skipped with --txt-only)
    if !cli.txt_only {
        pdf::split_pdf_chapters(&pdfium, &doc, &chapters, &out_dir)?;
    }

    // Step 6: Extract TXT
    let txt_dir = out_dir.join("txt");
    fs::create_dir_all(&txt_dir)
        .with_context(|| format!("Failed to create output directory '{}'", txt_dir.display()))?;
    let report_rows = extract_chapters_to_txt(&doc, &chapters, &txt_dir, file_name)?;

    print_report_table(&report_rows, &out_dir, cli.txt_only);
    Ok(RunOutcome::Done)
}

fn extract_chapters_to_txt(
    doc: &PdfDocument<'_>,
    chapters: &[bookmarks::Chapter],
    txt_dir: &Path,
    source_name: &str,
) -> Result<Vec<ReportRow>> {
    let total_chapters = chapters.len();
    let mut rows = Vec::with_capacity(total_chapters);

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
                .get((p_num - 1) as PdfPageIndex)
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

        let mut chapter_warnings = Vec::new();
        if let Some(w) = &chap.warning {
            chapter_warnings.push(w.clone());
        }
        if total_chars < 10 {
            println!(
                "Warning: Chapter '{stem}' has almost no extractable text (no text layer, OCR needed)."
            );
            chapter_warnings.push("no text layer, OCR needed".to_string());
        }

        rows.push(ReportRow {
            file: format!("{stem}.txt"),
            pages: format!("{pages_str} ({page_count})"),
            chars: total_chars,
            warnings: if chapter_warnings.is_empty() {
                "-".to_string()
            } else {
                chapter_warnings.join("; ")
            },
        });
    }

    Ok(rows)
}

fn main() -> ExitCode {
    match run() {
        Ok(RunOutcome::Done | RunOutcome::Aborted) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
