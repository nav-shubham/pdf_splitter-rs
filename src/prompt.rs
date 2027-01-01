use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverwriteAction {
    Overwrite,
    NewFolder,
    Abort,
}

pub fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}: ");
    io::stdout().flush().context("Failed to flush stdout")?;
    let mut buf = String::new();
    io::stdin()
        .read_line(&mut buf)
        .context("Failed to read from stdin")?;
    Ok(buf.trim().to_string())
}

pub fn prompt_path(prompt: &str) -> Result<String> {
    let raw = prompt_line(prompt)?;
    Ok(raw
        .trim_matches(|c| c == '"' || c == '\'')
        .trim()
        .to_string())
}

pub fn prompt_password(prompt: &str) -> Result<String> {
    let pw = rpassword::prompt_password(format!("{prompt}: "))
        .context("Failed to read password from terminal")?;
    Ok(pw)
}

pub fn prompt_confirm(prompt: &str, default: bool) -> Result<bool> {
    let hint = if default { "[Y/n]" } else { "[y/N]" };
    loop {
        print!("{prompt} {hint}: ");
        io::stdout().flush().context("Failed to flush stdout")?;
        let mut buf = String::new();
        let bytes = io::stdin()
            .read_line(&mut buf)
            .context("Failed to read from stdin")?;
        if bytes == 0 {
            return Ok(default);
        }
        match buf.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(default),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => println!("Please answer 'y' or 'n'."),
        }
    }
}

pub fn prompt_level(available_levels: &[usize]) -> Result<usize> {
    let default = available_levels[0];
    let choices_str = available_levels
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("/");
    loop {
        print!("Split by which level? [{choices_str}] (default {default}): ");
        io::stdout().flush().context("Failed to flush stdout")?;
        let mut buf = String::new();
        let bytes = io::stdin()
            .read_line(&mut buf)
            .context("Failed to read from stdin")?;
        if bytes == 0 || buf.trim().is_empty() {
            return Ok(default);
        }
        if let Ok(lvl) = buf.trim().parse::<usize>() {
            if available_levels.contains(&lvl) {
                return Ok(lvl);
            }
        }
        println!("Invalid choice. Available levels: {choices_str}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OcrProceedChoice {
    Yes,
    No,
    DisableOcr,
}

pub fn prompt_ocr_proceed() -> Result<OcrProceedChoice> {
    loop {
        print!("Proceed with split? (Yes / no / off to disable OCR) [Y]: ");
        io::stdout().flush().context("Failed to flush stdout")?;
        let mut buf = String::new();
        let bytes = io::stdin()
            .read_line(&mut buf)
            .context("Failed to read from stdin")?;
        if bytes == 0 {
            return Ok(OcrProceedChoice::Yes);
        }
        match buf.trim().to_ascii_lowercase().as_str() {
            "" | "y" | "yes" => return Ok(OcrProceedChoice::Yes),
            "n" | "no" => return Ok(OcrProceedChoice::No),
            "off" => return Ok(OcrProceedChoice::DisableOcr),
            _ => println!("Please enter Y, n, or off."),
        }
    }
}

pub fn prompt_overwrite_action(base_dir: &Path) -> Result<OverwriteAction> {
    println!("Output folder '{}' already exists.", base_dir.display());
    loop {
        print!("Choose an action: [O]verwrite / create [N]ew folder (_2) / [A]bort (default O): ");
        io::stdout().flush().context("Failed to flush stdout")?;
        let mut buf = String::new();
        let bytes = io::stdin()
            .read_line(&mut buf)
            .context("Failed to read from stdin")?;
        if bytes == 0 || buf.trim().is_empty() {
            return Ok(OverwriteAction::Overwrite);
        }
        match buf.trim().to_ascii_lowercase().as_str() {
            "o" | "overwrite" => return Ok(OverwriteAction::Overwrite),
            "n" | "new" => return Ok(OverwriteAction::NewFolder),
            "a" | "abort" => return Ok(OverwriteAction::Abort),
            _ => println!("Please enter O, N, or A."),
        }
    }
}

pub fn next_unique_dir(base_dir: &Path) -> PathBuf {
    let base_str = base_dir.to_string_lossy();
    let mut counter = 2usize;
    loop {
        let candidate = PathBuf::from(format!("{base_str}_{counter}"));
        if !candidate.exists() {
            return candidate;
        }
        counter += 1;
    }
}

pub fn resolve_output_dir(base_dir: &Path, assume_yes: bool) -> Result<Option<PathBuf>> {
    if !base_dir.exists() || assume_yes {
        return Ok(Some(base_dir.to_path_buf()));
    }
    match prompt_overwrite_action(base_dir)? {
        OverwriteAction::Overwrite => Ok(Some(base_dir.to_path_buf())),
        OverwriteAction::NewFolder => Ok(Some(next_unique_dir(base_dir))),
        OverwriteAction::Abort => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_first_available_numbered_suffix() {
        let unique = std::env::temp_dir().join(format!("split_pdf_test_{}", std::process::id()));
        let base = unique.join("book_split");
        let base_2 = unique.join("book_split_2");
        let _ = std::fs::remove_dir_all(&unique);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&base_2).unwrap();

        let next = next_unique_dir(&base);
        assert_eq!(next, unique.join("book_split_3"));

        let _ = std::fs::remove_dir_all(&unique);
    }
}
