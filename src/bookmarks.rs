use std::collections::{BTreeMap, HashSet};

use pdfium_render::prelude::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub level: usize, // 1-based
    pub title: String,
    pub page: usize, // 1-based
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LevelSummary {
    pub level: usize,
    pub count: usize,
    pub samples: Vec<String>,
    pub min_page: usize,
    pub max_page: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chapter {
    pub title: String,
    pub start: usize, // 1-based inclusive
    pub end: usize,   // 1-based inclusive
    pub level: usize,
    pub warning: Option<String>,
}

/// Extract valid bookmarks from a PDF document.
///
/// Mirrors `split_pdf.py::load_toc`:
/// - Each bookmark gets a 1-based `level` and 1-based `page`.
/// - Blank/missing titles become `"Untitled"`.
/// - Entries with no resolvable destination page, `level < 1`, `page < 1`,
///   or `page > total_pages` are dropped and counted.
pub fn load_toc(doc: &PdfDocument<'_>, total_pages: usize) -> (Vec<Bookmark>, usize) {
    let mut valid = Vec::new();
    let mut dropped = 0usize;
    let mut visited = HashSet::new();

    if let Some(root) = doc.bookmarks().root() {
        walk_bookmark_tree(
            &root,
            1,
            total_pages,
            &mut visited,
            &mut valid,
            &mut dropped,
        );
    }

    (valid, dropped)
}

fn walk_bookmark_tree<'a>(
    first: &PdfBookmark<'a>,
    level: usize,
    total_pages: usize,
    visited: &mut HashSet<PdfBookmark<'a>>,
    valid: &mut Vec<Bookmark>,
    dropped: &mut usize,
) {
    let mut current = Some(first.clone());
    while let Some(bm) = current {
        // Guard against cyclic bookmark graphs in malformed PDFs.
        if !visited.insert(bm.clone()) {
            break;
        }

        let raw_title = bm.title().unwrap_or_default();
        let trimmed = raw_title.trim();
        let title = if trimmed.is_empty() {
            "Untitled".to_string()
        } else {
            trimmed.to_string()
        };

        let page_idx = bm
            .destination()
            .and_then(|d| d.page_index().ok())
            .or_else(|| match bm.action() {
                Some(PdfAction::LocalDestination(local)) => {
                    local.destination().ok().and_then(|d| d.page_index().ok())
                }
                _ => None,
            });

        match page_idx {
            Some(idx) if idx >= 0 => {
                let page = (idx as usize).saturating_add(1);
                if level < 1 || page < 1 || page > total_pages {
                    *dropped += 1;
                } else {
                    valid.push(Bookmark { level, title, page });
                }
            }
            _ => {
                *dropped += 1;
            }
        }

        if let Some(child) = bm.first_child() {
            walk_bookmark_tree(&child, level + 1, total_pages, visited, valid, dropped);
        }

        current = bm.next_sibling();
    }
}

/// Summarize bookmark statistics grouped by level (ascending).
pub fn summarize_levels(toc: &[Bookmark]) -> Vec<LevelSummary> {
    let mut map: BTreeMap<usize, LevelSummary> = BTreeMap::new();

    for bm in toc {
        let entry = map.entry(bm.level).or_insert_with(|| LevelSummary {
            level: bm.level,
            count: 0,
            samples: Vec::new(),
            min_page: bm.page,
            max_page: bm.page,
        });
        entry.count += 1;
        if entry.samples.len() < 3 {
            entry.samples.push(bm.title.clone());
        }
        if bm.page < entry.min_page {
            entry.min_page = bm.page;
        }
        if bm.page > entry.max_page {
            entry.max_page = bm.page;
        }
    }

    map.into_values().collect()
}

/// Build chapter page ranges from bookmarks using the chosen hierarchy level.
///
/// Boundaries include all bookmarks with `level <= chosen_level`, stably sorted
/// by page number. Deeper bookmarks remain inside their parent chapter.
pub fn build_ranges_from_toc(
    toc: &[Bookmark],
    chosen_level: usize,
    total_pages: usize,
    include_front_matter: bool,
) -> (Vec<Chapter>, Vec<String>) {
    let mut boundaries: Vec<&Bookmark> = toc.iter().filter(|bm| bm.level <= chosen_level).collect();
    if boundaries.is_empty() {
        return (
            Vec::new(),
            vec!["No bookmarks found at or above the chosen level.".to_string()],
        );
    }

    // Rust's slice::sort_by_key is stable, preserving original order on ties.
    boundaries.sort_by_key(|bm| bm.page);

    let mut chapters = Vec::new();
    let mut warnings = Vec::new();

    let first_page = boundaries[0].page;
    if first_page > 1 && include_front_matter {
        chapters.push(Chapter {
            title: "Front Matter".to_string(),
            start: 1,
            end: first_page - 1,
            level: 0,
            warning: None,
        });
    }

    for i in 0..boundaries.len() {
        let curr = boundaries[i];
        let start_p = curr.page;
        let (end_p, chapter_warning) = if i + 1 < boundaries.len() {
            let next_start = boundaries[i + 1].page;
            if next_start <= start_p {
                warnings.push(format!(
                    "Bookmarks '{}' and '{}' both start on page {}. Chapter given page {}.",
                    curr.title,
                    boundaries[i + 1].title,
                    start_p,
                    start_p
                ));
                (start_p, Some(format!("Shared page {start_p}")))
            } else {
                (next_start - 1, None)
            }
        } else {
            (total_pages, None)
        };

        chapters.push(Chapter {
            title: curr.title.clone(),
            start: start_p,
            end: end_p,
            level: curr.level,
            warning: chapter_warning,
        });
    }

    (chapters, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_levels_in_order() {
        let toc = vec![
            Bookmark {
                level: 2,
                title: "S1".into(),
                page: 3,
            },
            Bookmark {
                level: 1,
                title: "C1".into(),
                page: 1,
            },
            Bookmark {
                level: 1,
                title: "C2".into(),
                page: 5,
            },
            Bookmark {
                level: 1,
                title: "C3".into(),
                page: 8,
            },
            Bookmark {
                level: 1,
                title: "C4".into(),
                page: 10,
            },
        ];
        let summary = summarize_levels(&toc);
        assert_eq!(summary.len(), 2);
        assert_eq!(summary[0].level, 1);
        assert_eq!(summary[0].count, 4);
        assert_eq!(summary[0].samples, vec!["C1", "C2", "C3"]);
        assert_eq!(summary[0].min_page, 1);
        assert_eq!(summary[0].max_page, 10);
        assert_eq!(summary[1].level, 2);
        assert_eq!(summary[1].count, 1);
    }

    #[test]
    fn builds_ranges_with_shared_page_and_front_matter() {
        let toc = vec![
            Bookmark {
                level: 1,
                title: "Ch1".into(),
                page: 3,
            },
            Bookmark {
                level: 1,
                title: "Shared A".into(),
                page: 5,
            },
            Bookmark {
                level: 1,
                title: "Shared B".into(),
                page: 5,
            },
            Bookmark {
                level: 2,
                title: "Sub".into(),
                page: 6,
            },
        ];
        let (chapters, warnings) = build_ranges_from_toc(&toc, 1, 10, true);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("both start on page 5"));
        assert_eq!(chapters.len(), 4);
        assert_eq!(
            (
                chapters[0].title.as_str(),
                chapters[0].start,
                chapters[0].end
            ),
            ("Front Matter", 1, 2)
        );
        assert_eq!(
            (
                chapters[1].title.as_str(),
                chapters[1].start,
                chapters[1].end
            ),
            ("Ch1", 3, 4)
        );
        assert_eq!(
            (
                chapters[2].title.as_str(),
                chapters[2].start,
                chapters[2].end
            ),
            ("Shared A", 5, 5)
        );
        assert_eq!(
            (
                chapters[3].title.as_str(),
                chapters[3].start,
                chapters[3].end
            ),
            ("Shared B", 5, 10)
        );
    }
}
