const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn is_trim_char(c: char) -> bool {
    matches!(c, ' ' | '.' | '_' | '-')
}

/// Sanitize a chapter or part title into a Windows-safe filename stem,
/// truncating on Unicode character boundaries (not bytes).
pub fn sanitize_filename(name: &str, max_len: usize) -> String {
    if name.is_empty() {
        return "Untitled".to_string();
    }

    let mut cleaned = String::with_capacity(name.len());
    let mut last_was_space = false;
    let mut last_was_underscore = false;

    for ch in name.chars() {
        if ('\x00'..='\x1f').contains(&ch) || ch == '\x7f' {
            continue;
        }

        let mapped = match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_whitespace() => ' ',
            c => c,
        };

        if mapped == ' ' {
            if !last_was_space {
                cleaned.push(' ');
                last_was_space = true;
            }
            last_was_underscore = false;
        } else if mapped == '_' {
            if !last_was_underscore {
                cleaned.push('_');
                last_was_underscore = true;
            }
            last_was_space = false;
        } else {
            cleaned.push(mapped);
            last_was_space = false;
            last_was_underscore = false;
        }
    }

    let mut trimmed = cleaned.trim_matches(is_trim_char).to_string();
    if trimmed.is_empty() {
        trimmed = "Untitled".to_string();
    }

    let base_stem = trimmed
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&base_stem.as_str()) {
        trimmed.push('_');
    }

    if trimmed.chars().count() > max_len {
        let truncated: String = trimmed.chars().take(max_len).collect();
        trimmed = truncated.trim_end_matches(is_trim_char).to_string();
    }

    if trimmed.is_empty() {
        "Untitled".to_string()
    } else {
        trimmed
    }
}

pub fn format_chapter_stem(index_1based: usize, total_chapters: usize, title: &str) -> String {
    let pad = 2.max(total_chapters.to_string().len());
    let safe_title = sanitize_filename(title, 80);
    format!("{index_1based:0pad$} - {safe_title}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_illegal_and_reserved_names() {
        assert_eq!(
            sanitize_filename(
                r#"What is <Python>? / Why "PyMuPDF": Part *1* | Version: 2.0?"#,
                80
            ),
            "What is _Python_ _ Why _PyMuPDF_ Part _1_ _ Version_ 2.0"
        );
        assert_eq!(sanitize_filename("CON", 80), "CON_");
        assert_eq!(sanitize_filename("com1.txt", 80), "com1.txt_");
        assert_eq!(
            sanitize_filename("Chapter 4: Trailing Dots...   ", 80),
            "Chapter 4_ Trailing Dots"
        );
        assert_eq!(sanitize_filename("", 80), "Untitled");
        assert_eq!(sanitize_filename("   ...  ", 80), "Untitled");
    }

    #[test]
    fn truncates_on_char_boundaries() {
        let devanagari = "नमस्तेभारत".repeat(20);
        let result = sanitize_filename(&devanagari, 80);
        assert!(result.chars().count() <= 80);
    }
}
