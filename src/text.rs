use anyhow::{Context, Result};
use pdfium_render::prelude::*;

#[derive(Debug, Clone)]
struct Glyph {
    ch: char,
    x0: f32,
    x1: f32,
    y_top: f32,
    y_bottom: f32,
    y_mid: f32,
    font_size: f32,
    stream_idx: usize,
    had_space_before: bool,
    soft_hyphen_after: bool,
}

#[derive(Debug)]
struct Line {
    y_mid: f32,
    y_top: f32,
    height: f32,
    glyphs: Vec<Glyph>,
}

/// Extract text from a PDF page in top-to-bottom, left-to-right reading order,
/// aiming to match PyMuPDF's `page.get_text("text", sort=True)`.
pub fn extract_page_text_sorted(page: &PdfPage<'_>) -> Result<String> {
    let text_obj = page
        .text()
        .context("Failed to create PDFium text page object")?;
    let page_height = page.height().value;

    let mut glyphs: Vec<Glyph> = Vec::new();
    let mut pending_space = false;

    for (stream_idx, pdf_char) in text_obj.chars().iter().enumerate() {
        let Some(ch) = pdf_char.unicode_char() else {
            continue;
        };

        // PDFium encodes generated line-end hyphens as U+FFFE.
        if ch == '\u{FFFE}' {
            if let Some(last) = glyphs.last_mut() {
                last.soft_hyphen_after = true;
            }
            pending_space = true;
            continue;
        }

        // Ignore NUL and line-control characters; line breaks are reconstructed from coordinates.
        if ch == '\0' || ch == '\r' || ch == '\n' {
            pending_space = true;
            continue;
        }

        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }

        let bounds = match pdf_char.loose_bounds().or_else(|_| pdf_char.tight_bounds()) {
            Ok(b) => b,
            Err(_) => {
                pending_space = false;
                continue;
            }
        };

        let x0 = bounds.left().value;
        let x1 = bounds.right().value;
        let top_pdf = bounds.top().value;
        let bottom_pdf = bounds.bottom().value;

        // Convert PDF user space (y increases upward) to screen space (y increases downward).
        let y_top = page_height - top_pdf;
        let y_bottom = page_height - bottom_pdf;
        let (y_top, y_bottom) = if y_top <= y_bottom {
            (y_top, y_bottom)
        } else {
            (y_bottom, y_top)
        };
        let y_mid = (y_top + y_bottom) * 0.5;

        let font_size = pdf_char.scaled_font_size().value;
        let effective_fs = if font_size > 0.5 {
            font_size
        } else {
            (y_bottom - y_top).abs().max(1.0)
        };

        glyphs.push(Glyph {
            ch,
            x0: x0.min(x1),
            x1: x0.max(x1),
            y_top,
            y_bottom,
            y_mid,
            font_size: effective_fs,
            stream_idx,
            had_space_before: pending_space,
            soft_hyphen_after: false,
        });
        pending_space = false;
    }

    if glyphs.is_empty() {
        return Ok(String::new());
    }

    Ok(assemble_sorted_text(glyphs))
}

fn assemble_sorted_text(mut glyphs: Vec<Glyph>) -> String {
    // Primary sort top-to-bottom by vertical midpoint, then left-to-right by x0,
    // preserving original stream order for overlapping glyphs (e.g., combining marks).
    glyphs.sort_by(|a, b| {
        a.y_mid
            .total_cmp(&b.y_mid)
            .then_with(|| a.x0.total_cmp(&b.x0))
            .then_with(|| a.stream_idx.cmp(&b.stream_idx))
    });

    let mut lines: Vec<Line> = Vec::new();

    for glyph in glyphs {
        let g_height = (glyph.y_bottom - glyph.y_top)
            .abs()
            .max(glyph.font_size * 0.5);
        let g_mid = glyph.y_mid;
        let g_top = glyph.y_top;

        if let Some(last) = lines.last_mut() {
            let tol = (last.height.min(g_height) * 0.55).max(2.0);
            if (g_mid - last.y_mid).abs() <= tol {
                let n = last.glyphs.len() as f32;
                last.y_mid = (last.y_mid * n + g_mid) / (n + 1.0);
                last.y_top = last.y_top.min(g_top);
                last.height = last.height.max(g_height);
                last.glyphs.push(glyph);
                continue;
            }
        }

        lines.push(Line {
            y_mid: g_mid,
            y_top: g_top,
            height: g_height,
            glyphs: vec![glyph],
        });
    }

    // Sort lines top-to-bottom by top edge, then leftmost x.
    lines.sort_by(|a, b| {
        let a_x = a.glyphs.iter().map(|g| g.x0).fold(f32::INFINITY, f32::min);
        let b_x = b.glyphs.iter().map(|g| g.x0).fold(f32::INFINITY, f32::min);
        a.y_top
            .total_cmp(&b.y_top)
            .then_with(|| a_x.total_cmp(&b_x))
    });

    let mut out = String::new();
    for mut line in lines {
        line.glyphs.sort_by(|a, b| {
            a.x0.total_cmp(&b.x0)
                .then_with(|| a.stream_idx.cmp(&b.stream_idx))
        });

        let mut prev: Option<&Glyph> = None;
        for g in &line.glyphs {
            if let Some(p) = prev {
                let fs = p.font_size.min(g.font_size).max(1.0);
                let gap = g.x0 - p.x1;
                let adjacent_in_stream = g.stream_idx == p.stream_idx.saturating_add(1)
                    || (g.had_space_before && g.stream_idx == p.stream_idx.saturating_add(2));

                let need_space = gap > fs * 0.20
                    || (g.had_space_before && adjacent_in_stream && gap > -fs * 0.10);

                if need_space {
                    out.push(' ');
                }
            }
            out.push(g.ch);
            if g.soft_hyphen_after {
                out.push('-');
            }
            prev = Some(g);
        }
        out.push('\n');
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glyph(ch: char, x0: f32, x1: f32, y_top: f32, fs: f32, idx: usize, space: bool) -> Glyph {
        let y_bottom = y_top + fs;
        Glyph {
            ch,
            x0,
            x1,
            y_top,
            y_bottom,
            y_mid: y_top + fs * 0.5,
            font_size: fs,
            stream_idx: idx,
            had_space_before: space,
            soft_hyphen_after: false,
        }
    }

    #[test]
    fn preserves_soft_hyphen_at_line_end() {
        let mut g_d = glyph('d', 40.0, 46.0, 10.0, 10.0, 4, false);
        g_d.soft_hyphen_after = true;
        let glyphs = vec![
            glyph('s', 10.0, 15.0, 10.0, 10.0, 0, false),
            glyph('w', 15.0, 23.0, 10.0, 10.0, 1, false),
            glyph('o', 23.0, 30.0, 10.0, 10.0, 2, false),
            glyph('r', 30.0, 35.0, 10.0, 10.0, 3, false),
            g_d,
            glyph('f', 10.0, 14.0, 25.0, 10.0, 6, true),
            glyph('o', 14.0, 20.0, 25.0, 10.0, 7, false),
        ];
        assert_eq!(assemble_sorted_text(glyphs), "sword-\nfo\n");
    }

    #[test]
    fn sorts_out_of_order_lines_and_columns() {
        let glyphs = vec![
            // Bottom line emitted first in stream
            glyph('B', 10.0, 18.0, 40.0, 10.0, 0, false),
            glyph('2', 18.0, 26.0, 40.0, 10.0, 1, false),
            // Top line right word emitted before left word
            glyph('R', 50.0, 58.0, 10.0, 10.0, 2, false),
            glyph('L', 10.0, 18.0, 10.0, 10.0, 3, false),
        ];
        assert_eq!(assemble_sorted_text(glyphs), "L R\nB2\n");
    }

    #[test]
    fn preserves_tight_word_and_explicit_space() {
        let glyphs = vec![
            glyph('H', 10.0, 16.0, 10.0, 10.0, 0, false),
            glyph('i', 16.0, 19.0, 10.0, 10.0, 1, false),
            glyph('!', 20.5, 23.0, 10.0, 10.0, 3, true),
        ];
        assert_eq!(assemble_sorted_text(glyphs), "Hi !\n");
    }
}
