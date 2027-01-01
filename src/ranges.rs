use anyhow::{bail, Result};

use crate::bookmarks::Chapter;

/// Parse a page range specification into chapters/chunks and warnings.
///
/// Accepts:
/// - `every N` (case-insensitive, `N > 0`)
/// - Comma-separated ranges: `1-10, 11-25, 26-end` or single pages `5`
///
/// Validates `1 <= start <= end <= total_pages`, and detects gaps and overlaps.
pub fn parse_page_ranges(
    range_str: &str,
    total_pages: usize,
) -> Result<(Vec<Chapter>, Vec<String>)> {
    let range_clean = range_str.trim();
    if range_clean.is_empty() {
        bail!("Range string is empty.");
    }

    // Case 1: 'every N'
    if let Some(step) = parse_every_n(range_clean)? {
        let mut chunks = Vec::new();
        let mut curr = 1usize;
        let mut part_idx = 1usize;
        while curr <= total_pages {
            let end = (curr + step - 1).min(total_pages);
            chunks.push(Chapter {
                title: format!("Part {part_idx:02} (p{curr}-{end})"),
                start: curr,
                end,
                level: 1,
                warning: None,
            });
            curr = end + 1;
            part_idx += 1;
        }
        return Ok((chunks, Vec::new()));
    }

    // Case 2: Comma-separated ranges
    let parts: Vec<&str> = range_clean
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        bail!("No valid range segments found.");
    }

    let mut chunks = Vec::with_capacity(parts.len());
    for (idx, part) in parts.iter().enumerate() {
        let part_num = idx + 1;
        let (start, end) = if let Some((s_raw, e_raw)) = part.split_once('-') {
            let s_str = s_raw.trim();
            let e_str = e_raw.trim().to_ascii_lowercase();

            if s_str.is_empty() || !s_str.chars().all(|c| c.is_ascii_digit()) {
                bail!("Invalid start page in '{part}': '{s_str}' is not a positive integer.");
            }
            let start: usize = s_str
                .parse()
                .map_err(|_| anyhow::anyhow!("Invalid start page in '{part}': '{s_str}'."))?;

            let end: usize = if e_str == "end" {
                total_pages
            } else if !e_str.is_empty() && e_str.chars().all(|c| c.is_ascii_digit()) {
                e_str
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Invalid end page in '{part}': '{e_str}'."))?
            } else {
                bail!("Invalid end page in '{part}': '{e_str}' must be a number or 'end'.");
            };
            (start, end)
        } else {
            if !part.chars().all(|c| c.is_ascii_digit()) {
                bail!("Invalid page token: '{part}' is not an integer or range.");
            }
            let p: usize = part
                .parse()
                .map_err(|_| anyhow::anyhow!("Invalid page token: '{part}'."))?;
            (p, p)
        };

        if start < 1 {
            bail!("Start page {start} in '{part}' is out of bounds (minimum is 1).");
        }
        if end > total_pages {
            bail!("End page {end} in '{part}' exceeds total pages ({total_pages}).");
        }
        if start > end {
            bail!("Invalid range in '{part}': start page {start} is greater than end page {end}.");
        }

        let title = if start != end {
            format!("Part {part_num:02} (p{start}-{end})")
        } else {
            format!("Part {part_num:02} (p{start})")
        };

        chunks.push(Chapter {
            title,
            start,
            end,
            level: 1,
            warning: None,
        });
    }

    // Check for gaps and overlaps on sorted view.
    let mut sorted: Vec<&Chapter> = chunks.iter().collect();
    sorted.sort_by_key(|c| (c.start, c.end));

    let mut warnings = Vec::new();
    if sorted[0].start > 1 {
        warnings.push(format!(
            "Gap detected: Pages 1 to {} are omitted before the first range.",
            sorted[0].start - 1
        ));
    }

    for i in 1..sorted.len() {
        let prev = sorted[i - 1];
        let curr = sorted[i];
        if curr.start <= prev.end {
            warnings.push(format!(
                "Overlap detected: '{}' (p.{}-{}) overlaps with '{}' (p.{}-{}).",
                prev.title, prev.start, prev.end, curr.title, curr.start, curr.end
            ));
        } else if curr.start > prev.end + 1 {
            warnings.push(format!(
                "Gap detected: Pages {} to {} are omitted between '{}' and '{}'.",
                prev.end + 1,
                curr.start - 1,
                prev.title,
                curr.title
            ));
        }
    }

    if sorted[sorted.len() - 1].end < total_pages {
        warnings.push(format!(
            "Gap detected: Pages {} to {} are omitted after the last range.",
            sorted[sorted.len() - 1].end + 1,
            total_pages
        ));
    }

    Ok((chunks, warnings))
}

fn parse_every_n(input: &str) -> Result<Option<usize>> {
    let mut parts = input.split_whitespace();
    let Some(first) = parts.next() else {
        return Ok(None);
    };
    if !first.eq_ignore_ascii_case("every") {
        return Ok(None);
    }
    let Some(num_str) = parts.next() else {
        return Ok(None);
    };
    if parts.next().is_some() || !num_str.chars().all(|c| c.is_ascii_digit()) {
        return Ok(None);
    }
    let step: usize = num_str
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid step size in 'every {num_str}'."))?;
    if step == 0 {
        bail!("Step size in 'every 0' must be greater than 0.");
    }
    Ok(Some(step))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_n() {
        let (chunks, warnings) = parse_page_ranges("every 10", 25).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(chunks.len(), 3);
        assert_eq!((chunks[0].start, chunks[0].end), (1, 10));
        assert_eq!((chunks[1].start, chunks[1].end), (11, 20));
        assert_eq!((chunks[2].start, chunks[2].end), (21, 25));
        assert_eq!(chunks[0].title, "Part 01 (p1-10)");
        assert_eq!(chunks[2].title, "Part 03 (p21-25)");
    }

    #[test]
    fn parses_every_n_case_insensitive_and_single_last_page() {
        let (chunks, warnings) = parse_page_ranges("EVERY   2", 5).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[2].title, "Part 03 (p5-5)");
    }

    #[test]
    fn parses_comma_ranges_with_end_and_single_page() {
        let (chunks, warnings) = parse_page_ranges("1-5, 6, 7-end", 10).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].title, "Part 01 (p1-5)");
        assert_eq!(chunks[1].title, "Part 02 (p6)");
        assert_eq!(chunks[2].title, "Part 03 (p7-10)");
    }

    #[test]
    fn detects_gaps_and_overlaps() {
        let (_, warnings) = parse_page_ranges("2-4, 4-6, 8-9", 10).unwrap();
        assert_eq!(warnings.len(), 4);
        assert!(warnings[0].contains("Pages 1 to 1"));
        assert!(warnings[1].contains("Overlap detected"));
        assert!(warnings[2].contains("Pages 7 to 7"));
        assert!(warnings[3].contains("Pages 10 to 10"));
    }

    #[test]
    fn rejects_invalid_ranges() {
        assert!(parse_page_ranges("", 10).is_err());
        assert!(parse_page_ranges("every 0", 10).is_err());
        assert!(parse_page_ranges("0-5", 10).is_err());
        assert!(parse_page_ranges("1-11", 10).is_err());
        assert!(parse_page_ranges("6-3", 10).is_err());
        assert!(parse_page_ranges("abc", 10).is_err());
    }
}
