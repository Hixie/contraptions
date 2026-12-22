use crate::display::{DisplayMode, searchable_text};
use crate::model::{Document, StructureNode};

/// One search match on a logical line, in 0-based `char` columns `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Match {
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

/// Clamp `n` into `[lo, hi]`, returning `lo` when `hi < lo`.
pub fn clamp<T: Ord>(n: T, lo: T, hi: T) -> T {
    n.min(hi).max(lo)
}

/// Largest `top` line index where the final content row shows the last line.
pub fn max_top(line_count: usize, height: usize) -> usize {
    let content_rows = height.saturating_sub(1).max(1);
    line_count.saturating_sub(content_rows)
}

/// Largest pager `top` line index, keeping the last line at the end of the top quarter.
pub fn max_pager_top(line_count: usize, height: usize) -> usize {
    let content_rows = height.saturating_sub(1).max(1);
    let visible_document_rows = content_rows.div_ceil(4).max(1);
    line_count.saturating_sub(visible_document_rows)
}

/// Number of rows occupied by diff content, excluding the trailing empty line after a final newline.
pub fn diff_content_row_count(row_count: usize, has_trailing_empty_line: bool) -> usize {
    row_count.saturating_sub(usize::from(has_trailing_empty_line))
}

fn prepare_needle(query: &str) -> Option<(String, bool)> {
    if query.is_empty() {
        return None;
    }
    let case_sensitive = query.chars().any(|c| c.is_ascii_uppercase());
    let needle = if case_sensitive {
        query.to_owned()
    } else {
        query.to_lowercase()
    };
    (!needle.is_empty()).then_some((needle, case_sensitive))
}

/// All occurrences of `query` in `doc` in document order, using smartcase.
///
/// The search skips escape sequences that `mode` hides, and matches overstrikes that it
/// draws as one character as that character. Each match spans the source columns that
/// draw its characters.
pub fn find_matches(doc: &Document, query: &str, mode: DisplayMode) -> Vec<Match> {
    let Some((needle, case_sensitive)) = prepare_needle(query) else {
        return Vec::new();
    };
    let needle_chars = needle.chars().count();
    // Across all Unicode scalar values, only U+0130 ('İ', UTF-8 [0xC4, 0xB0], which
    // lowercases to "i\u{307}") and U+212A ('K', UTF-8 [0xE2, 0x84, 0xAA], which
    // lowercases to "k") produce an ASCII byte when lowercased.
    let may_fold_from_unicode = needle.bytes().any(|b| b == b'i' || b == b'k');
    let mut ascii_lower = Vec::new();
    let mut folded = String::new();
    let mut orig_col_at = Vec::new();
    let mut matches = Vec::new();
    for (line, doc_line) in doc.lines.iter().enumerate() {
        let shown = searchable_text(&doc_line.text, mode);
        let text = shown.as_ref().map_or(doc_line.text.as_str(), |(s, _)| s.as_str());
        let first = matches.len();
        if case_sensitive {
            find_plain_matches(line, text, &needle, needle_chars, &mut matches);
        } else if needle.is_ascii() {
            find_ascii_needle_on_line(
                line,
                text,
                &needle,
                may_fold_from_unicode,
                &mut ascii_lower,
                &mut folded,
                &mut orig_col_at,
                &mut matches,
            );
        } else {
            find_folded_matches(line, text, &needle, &mut folded, &mut orig_col_at, &mut matches);
        }
        if let Some((_, sources)) = shown {
            for m in &mut matches[first..] {
                m.start = sources[m.start].start;
                m.end = sources[m.end - 1].end;
            }
        }
    }
    matches
}

#[allow(clippy::too_many_arguments)]
fn find_ascii_needle_on_line(
    line: usize,
    original: &str,
    needle: &str,
    may_fold_from_unicode: bool,
    ascii_lower: &mut Vec<u8>,
    folded: &mut String,
    orig_col_at: &mut Vec<usize>,
    out: &mut Vec<Match>,
) {
    const LINEAR_FALLBACK_MISMATCHES: usize = 8;

    let hay = original.as_bytes();
    let pat = needle.as_bytes();
    let pat_len = pat.len();
    if !may_fold_from_unicode && hay.len() < pat_len {
        return;
    }
    let b0_lower = pat[0];
    let b0_upper = b0_lower.to_ascii_uppercase();
    let rest_pat = &pat[1..];
    let search_end = if may_fold_from_unicode {
        hay.len()
    } else {
        hay.len() - pat_len + 1
    };

    let start_out_len = out.len();
    let mut counted_byte = 0usize;
    let mut counted_col = 0usize;
    let mut mismatches = 0usize;
    let mut i = 0usize;

    while i < search_end {
        let Some(rel) = hay[i..search_end].iter().position(|&b| {
            b == b0_lower
                || b == b0_upper
                || (may_fold_from_unicode && (b == 0xC4 || b == 0xE2))
        }) else {
            return;
        };
        let pos = i + rel;
        let b = hay[pos];
        if may_fold_from_unicode
            && ((b == 0xC4 && hay.get(pos + 1) == Some(&0xB0))
                || (b == 0xE2 && hay.get(pos + 1..pos + 3) == Some(&[0x84, 0xAA])))
        {
            out.truncate(start_out_len);
            find_folded_matches(line, original, needle, folded, orig_col_at, out);
            return;
        }
        if b != b0_lower && b != b0_upper {
            i = pos + 1;
            continue;
        }
        if pos + pat_len <= hay.len()
            && hay[pos + 1..pos + pat_len].eq_ignore_ascii_case(rest_pat)
        {
            let start = counted_col + original[counted_byte..pos].chars().count();
            let end = start + pat_len;
            out.push(Match { line, start, end });
            counted_byte = pos + pat_len;
            counted_col = end;
            i = counted_byte;
        } else {
            mismatches += 1;
            if mismatches >= LINEAR_FALLBACK_MISMATCHES {
                if original[pos..].is_ascii() {
                    let base_col = counted_col + original[counted_byte..pos].chars().count();
                    ascii_lower.clear();
                    ascii_lower.extend(hay[pos..].iter().map(u8::to_ascii_lowercase));
                    let lower_tail = std::str::from_utf8(ascii_lower).expect("ASCII bytes");
                    let mut from = 0usize;
                    while let Some(rel) = lower_tail[from..].find(needle) {
                        let idx = from + rel;
                        let end = idx + pat_len;
                        out.push(Match {
                            line,
                            start: base_col + idx,
                            end: base_col + end,
                        });
                        from = end;
                    }
                } else {
                    out.truncate(start_out_len);
                    find_folded_matches(line, original, needle, folded, orig_col_at, out);
                }
                return;
            }
            i = pos + 1;
        }
    }
}

fn find_plain_matches(
    line: usize,
    original: &str,
    needle: &str,
    needle_chars: usize,
    out: &mut Vec<Match>,
) {
    let mut counted_byte = 0usize;
    let mut counted_col = 0usize;
    while let Some(rel) = original[counted_byte..].find(needle) {
        let idx = counted_byte + rel;
        let start = counted_col + original[counted_byte..idx].chars().count();
        let end = start + needle_chars;
        out.push(Match { line, start, end });
        counted_byte = idx + needle.len();
        counted_col = end;
    }
}

fn find_folded_matches(
    line: usize,
    original: &str,
    needle: &str,
    folded: &mut String,
    orig_col_at: &mut Vec<usize>,
    out: &mut Vec<Match>,
) {
    folded.clear();
    orig_col_at.clear();
    folded.reserve(original.len());
    orig_col_at.reserve(original.len() + 1);
    let mut col = 0usize;
    for ch in original.chars() {
        for lower_ch in ch.to_lowercase() {
            folded.push(lower_ch);
            for _ in 0..lower_ch.len_utf8() {
                orig_col_at.push(col);
            }
        }
        col += 1;
    }
    orig_col_at.push(col);

    let mut from = 0usize;
    while let Some(rel) = folded[from..].find(needle) {
        let idx = from + rel;
        let start = orig_col_at[idx];
        let end = orig_col_at[idx + needle.len() - 1] + 1;
        out.push(Match { line, start, end });
        from = idx + needle.len();
    }
}

/// Index of the next match strictly after or before `(line, col)`, wrapping around.
pub fn next_match_index(
    matches: &[Match],
    line: usize,
    col: usize,
    forward: bool,
) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    if forward {
        for (i, m) in matches.iter().enumerate() {
            if m.line > line || (m.line == line && m.start > col) {
                return Some(i);
            }
        }
        return Some(0);
    }
    for (i, m) in matches.iter().enumerate().rev() {
        if m.line < line || (m.line == line && m.start < col) {
            return Some(i);
        }
    }
    Some(matches.len() - 1)
}

/// Next sibling at the same depth, climbing to ancestors' next siblings at subtree ends.
pub fn tree_next_sibling(flat: &[StructureNode], idx: usize) -> usize {
    let mut cur = idx;
    while cur < flat.len() {
        let depth = flat[cur].depth;
        for (i, node) in flat.iter().enumerate().skip(cur + 1) {
            if node.depth < depth {
                break;
            }
            if node.depth == depth {
                return i;
            }
        }
        let parent = tree_parent(flat, cur);
        if parent == cur {
            return idx;
        }
        cur = parent;
    }
    idx
}

/// Previous sibling at the same depth, stepping up to the parent at a first child.
pub fn tree_prev_sibling(flat: &[StructureNode], idx: usize) -> usize {
    let Some(node) = flat.get(idx) else {
        return idx;
    };
    for i in (0..idx).rev() {
        if flat[i].depth < node.depth {
            break;
        }
        if flat[i].depth == node.depth {
            return i;
        }
    }
    tree_parent(flat, idx)
}

/// Next node in pre-order traversal, clamped to the final node.
pub fn tree_pre_order_next(flat: &[StructureNode], idx: usize) -> usize {
    if flat.is_empty() {
        return 0;
    }
    (idx + 1).min(flat.len() - 1)
}

/// Previous node in pre-order traversal, clamped to `0`.
pub fn tree_pre_order_prev(flat: &[StructureNode], idx: usize) -> usize {
    if flat.is_empty() {
        return 0;
    }
    idx.saturating_sub(1).min(flat.len() - 1)
}

/// Nearest enclosing ancestor node with smaller depth, or `idx` for a root node.
pub fn tree_parent(flat: &[StructureNode], idx: usize) -> usize {
    let depth = flat.get(idx).map_or(0, |n| n.depth);
    for i in (0..idx.min(flat.len())).rev() {
        if flat[i].depth < depth {
            return i;
        }
    }
    idx
}

/// First child of `idx` when the next pre-order node is one level deeper, else `idx`.
pub fn tree_child(flat: &[StructureNode], idx: usize) -> usize {
    let Some(node) = flat.get(idx) else {
        return idx;
    };
    if let Some(next) = flat.get(idx + 1)
        && next.depth == node.depth + 1
    {
        return idx + 1;
    }
    idx
}

/// Index of the innermost node whose line range contains `line`.
pub fn node_at_line(flat: &[StructureNode], line: usize) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for (i, n) in flat.iter().enumerate() {
        if line >= n.start_line && line <= n.end_line {
            let span = n.end_line - n.start_line;
            if best.is_none_or(|(_, best_span)| span <= best_span) {
                best = Some((i, span));
            }
        }
    }
    best.map(|(i, _)| i)
}

/// Vertical scroll position framing `[start_line, end_line]`.
pub fn frame_top(start_line: usize, end_line: usize, height: usize, line_count: usize) -> usize {
    let rows = height.saturating_sub(1).max(1);
    let node_height = end_line.saturating_sub(start_line) + 1;
    let lead = if node_height <= rows {
        (rows - node_height) / 2
    } else {
        rows / 10
    };
    start_line
        .saturating_sub(lead)
        .min(max_pager_top(line_count, height))
}

/// Minimal vertical scroll adjustment keeping `anchor_line` inside the viewport.
pub fn scroll_to_anchor(
    anchor_line: usize,
    top: usize,
    height: usize,
    line_count: usize,
) -> usize {
    let rows = height.saturating_sub(1).max(1);
    let bottom = top + rows - 1;
    if anchor_line >= top && anchor_line <= bottom {
        return top;
    }
    let margin = (rows / 4).min(3);
    let target = if anchor_line < top {
        anchor_line.saturating_sub(margin)
    } else {
        (anchor_line + 1 + margin).saturating_sub(rows)
    };
    target.min(max_pager_top(line_count, height))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::model::StructureKind;

    fn node(depth: usize, label: &str, start_line: usize, end_line: usize) -> StructureNode {
        StructureNode {
            kind: StructureKind::Variable,
            label: label.to_owned(),
            name: None,
            name_offset: None,
            start_line,
            end_line,
            start_col: 0,
            end_col: 0,
            start_offset: 0,
            end_offset: 0,
            depth,
            children: Vec::new(),
            meta: None,
            ast_kinds: Vec::new(),
        }
    }

    fn nav_tree() -> Vec<StructureNode> {
        vec![
            node(0, "Z", 0, 1),
            node(0, "A", 2, 10),
            node(1, "A1", 3, 7),
            node(2, "A1a", 4, 4),
            node(2, "A1b", 5, 6),
            node(1, "A2", 8, 9),
            node(0, "B", 11, 15),
            node(1, "B1", 12, 14),
        ]
    }

    #[test]
    fn clamp_and_max_tops() {
        assert_eq!(clamp(5, 0, 3), 3);
        assert_eq!(clamp(-1, 0, 3), 0);
        assert_eq!(clamp(2, 0, 3), 2);
        assert_eq!(max_top(100, 24), 77);
        assert_eq!(max_top(5, 24), 0);
        assert_eq!(max_pager_top(100, 21), 95);
        assert_eq!(max_pager_top(5, 21), 0);
        assert_eq!(max_pager_top(100, 2), 99);
        assert_eq!(diff_content_row_count(10, true), 9);
        assert_eq!(diff_content_row_count(10, false), 10);
        assert_eq!(diff_content_row_count(0, true), 0);
    }

    #[test]
    fn smartcase_and_unicode_fold_columns() {
        let doc = Document::plain("token Token TOKEN\nother");
        assert_eq!(find_matches(&doc, "", DisplayMode::Ansi).len(), 0);
        assert_eq!(find_matches(&doc, "token", DisplayMode::Ansi).len(), 3);
        assert_eq!(
            find_matches(&doc, "Token", DisplayMode::Ansi),
            vec![Match {
                line: 0,
                start: 6,
                end: 11
            }]
        );

        assert_eq!(
            find_matches(&Document::plain("İx foo"), "foo", DisplayMode::Ansi),
            vec![Match {
                line: 0,
                start: 3,
                end: 6
            }]
        );
        assert_eq!(
            find_matches(&Document::plain("İİ foo"), "foo", DisplayMode::Ansi),
            vec![Match {
                line: 0,
                start: 3,
                end: 6
            }]
        );
        assert_eq!(
            find_matches(&Document::plain("𝑻x bar"), "bar", DisplayMode::Ansi),
            vec![Match {
                line: 0,
                start: 3,
                end: 6
            }]
        );
        assert_eq!(
            find_matches(&Document::plain("İx"), "i", DisplayMode::Ansi),
            vec![Match {
                line: 0,
                start: 0,
                end: 1
            }]
        );
        assert_eq!(
            find_matches(&Document::plain("xA𝑻y"), "A𝑻", DisplayMode::Ansi),
            vec![Match {
                line: 0,
                start: 1,
                end: 3
            }]
        );

        // Multi-line ASCII case-sensitive and case-insensitive matching, non-alphabetic prefixes,
        // non-overlapping repeats, and multi-byte case folding where byte or character lengths change.
        let multi = Document::plain(
            "--foo--FOO--\naAaAa\nGROẞE straße\nKelvin İSTANBUL\nCaféA𝑻1A𝑻2",
        );
        assert_eq!(
            find_matches(&multi, "--foo", DisplayMode::Ansi),
            vec![
                Match {
                    line: 0,
                    start: 0,
                    end: 5,
                },
                Match {
                    line: 0,
                    start: 5,
                    end: 10,
                },
            ]
        );
        assert_eq!(
            find_matches(&multi, "aa", DisplayMode::Ansi),
            vec![
                Match {
                    line: 1,
                    start: 0,
                    end: 2,
                },
                Match {
                    line: 1,
                    start: 2,
                    end: 4,
                },
            ]
        );
        assert_eq!(
            find_matches(&multi, "große", DisplayMode::Ansi),
            vec![Match {
                line: 2,
                start: 0,
                end: 5,
            }]
        );
        assert_eq!(
            find_matches(&multi, "ß", DisplayMode::Ansi),
            vec![
                Match {
                    line: 2,
                    start: 3,
                    end: 4,
                },
                Match {
                    line: 2,
                    start: 10,
                    end: 11,
                },
            ]
        );
        assert_eq!(
            find_matches(&multi, "kelvin", DisplayMode::Ansi),
            vec![Match {
                line: 3,
                start: 0,
                end: 6,
            }]
        );
        assert_eq!(
            find_matches(&multi, "İ", DisplayMode::Ansi),
            vec![Match {
                line: 3,
                start: 7,
                end: 8,
            }]
        );
        assert_eq!(
            find_matches(&multi, "A𝑻", DisplayMode::Ansi),
            vec![
                Match {
                    line: 4,
                    start: 4,
                    end: 6,
                },
                Match {
                    line: 4,
                    start: 7,
                    end: 9,
                },
            ]
        );

        // Unmatched queries, case-sensitive mismatches, and search strings longer than a line return no matches.
        assert!(find_matches(&multi, "absent", DisplayMode::Ansi).is_empty());
        assert!(find_matches(&multi, "Foo", DisplayMode::Ansi).is_empty());
        assert!(find_matches(&multi, "A𝑻3", DisplayMode::Ansi).is_empty());
        assert!(find_matches(&multi, "\n", DisplayMode::Ansi).is_empty());
        assert!(find_matches(&multi, "--foo\naa", DisplayMode::Ansi).is_empty());
        assert!(find_matches(&Document::plain("ab"), "abcd", DisplayMode::Ansi).is_empty());

        // Unicode scalars whose lowercase form contains ASCII characters ('İ' and 'K'), plus carriage-return line endings.
        assert_eq!(
            find_matches(&Document::plain("abcdK\nabcdİ\nfoo\r\nFOO\r\n"), "abcdk", DisplayMode::Ansi),
            vec![Match {
                line: 0,
                start: 0,
                end: 5,
            }]
        );
        assert_eq!(
            find_matches(&Document::plain("abcdİ"), "abcdi", DisplayMode::Ansi),
            vec![Match {
                line: 0,
                start: 0,
                end: 5,
            }]
        );
        assert!(find_matches(&Document::plain("abcdİx"), "abcdix", DisplayMode::Ansi).is_empty());
        assert_eq!(
            find_matches(&Document::plain("abK\nCafé"), "café", DisplayMode::Ansi),
            vec![Match {
                line: 1,
                start: 0,
                end: 4,
            }]
        );
        assert_eq!(
            find_matches(&Document::plain("foo\r\nFOO\r\nbar\r\n"), "foo\r", DisplayMode::Ansi),
            vec![
                Match {
                    line: 0,
                    start: 0,
                    end: 4,
                },
                Match {
                    line: 1,
                    start: 0,
                    end: 4,
                },
            ]
        );
    }

    #[test]
    fn find_matches_searches_the_characters_each_display_mode_draws() {
        let m = |line, start, end| Match { line, start, end };
        let doc = Document::plain(concat!(
            "\x1b[1mNAME\x1b[0m\n",
            "N\x08NA\x08AM\x08ME\x08E\n",
            "_\x08l_\x08s \x1b[4m-\x1b[24ma\n",
            "_\x08é\x1b[1mt\x1b[0mé\n",
            "a\x1b[2Kb\x01\x02c",
        ));

        // ANSI color mode matches across SGR sequences and overstrikes, spanning their source.
        assert_eq!(
            find_matches(&doc, "name", DisplayMode::Ansi),
            vec![m(0, 4, 8), m(1, 0, 12)]
        );
        assert_eq!(
            find_matches(&doc, "NAME", DisplayMode::Ansi),
            vec![m(0, 4, 8), m(1, 0, 12)]
        );
        assert_eq!(find_matches(&doc, "ls -a", DisplayMode::Ansi), vec![m(2, 0, 18)]);
        assert_eq!(find_matches(&doc, "s -", DisplayMode::Ansi), vec![m(2, 3, 12)]);
        assert_eq!(find_matches(&doc, "été", DisplayMode::Ansi), vec![m(3, 0, 13)]);
        assert_eq!(find_matches(&doc, "c", DisplayMode::Ansi), vec![m(4, 8, 9)]);
        assert!(find_matches(&doc, "Name", DisplayMode::Ansi).is_empty());
        assert!(find_matches(&doc, "1mname", DisplayMode::Ansi).is_empty());
        assert!(find_matches(&doc, "N\x08N", DisplayMode::Ansi).is_empty());
        assert!(find_matches(&doc, "ab", DisplayMode::Ansi).is_empty());

        // Hidden mode hides every CSI sequence but draws overstrikes as their characters.
        assert_eq!(find_matches(&doc, "ab", DisplayMode::Hidden), vec![m(4, 0, 6)]);
        assert_eq!(find_matches(&doc, "\x01\x02c", DisplayMode::Hidden), vec![m(4, 6, 9)]);
        assert_eq!(find_matches(&doc, "name", DisplayMode::Hidden), vec![m(0, 4, 8)]);
        assert_eq!(find_matches(&doc, "N\x08N", DisplayMode::Hidden), vec![m(1, 0, 3)]);

        // Control pictures mode shows every source character, so it searches the source.
        assert_eq!(find_matches(&doc, "name", DisplayMode::Pictures), vec![m(0, 4, 8)]);
        assert_eq!(find_matches(&doc, "1mname", DisplayMode::Pictures), vec![m(0, 2, 8)]);
        assert!(find_matches(&doc, "ab", DisplayMode::Pictures).is_empty());
        assert!(find_matches(&doc, "ls -a", DisplayMode::Pictures).is_empty());
    }

    #[test]
    fn find_matches_scans_document_lines_and_runs_in_linear_time_on_repetitive_ascii() {
        let mut diverged = Document::plain("rendered_only\nsecond rendered_only");
        diverged.text = Arc::from("raw_source_only");
        assert_eq!(
            find_matches(&diverged, "rendered_only", DisplayMode::Ansi),
            vec![
                Match {
                    line: 0,
                    start: 0,
                    end: 13,
                },
                Match {
                    line: 1,
                    start: 7,
                    end: 20,
                },
            ]
        );
        assert!(find_matches(&diverged, "raw_source_only", DisplayMode::Ansi).is_empty());

        let mut empty_text_doc = Document::plain("from_lines");
        empty_text_doc.text = Arc::from("");
        assert_eq!(
            find_matches(&empty_text_doc, "from_lines", DisplayMode::Ansi),
            vec![Match {
                line: 0,
                start: 0,
                end: 10,
            }]
        );

        let mut empty_lines_doc = Document::plain("needle\nsecond needle");
        empty_lines_doc.lines.clear();
        assert!(find_matches(&empty_lines_doc, "needle", DisplayMode::Ansi).is_empty());
        assert!(find_matches(&empty_lines_doc, "NEEDLE", DisplayMode::Ansi).is_empty());

        let needle = format!("{}b", "a".repeat(1_000));
        let miss_doc = Document::plain("a".repeat(50_000));
        assert!(find_matches(&miss_doc, &needle, DisplayMode::Ansi).is_empty());

        let hit_doc = Document::plain(format!("{}B", "A".repeat(50_000)));
        assert_eq!(
            find_matches(&hit_doc, &needle, DisplayMode::Ansi),
            vec![Match {
                line: 0,
                start: 49_000,
                end: 50_001,
            }]
        );

        // Non-folding 0xE2/0xC4 UTF-8 lead bytes (such as >10 em-dashes U+2014 [0xE2, 0x80, 0x94])
        // do not increment the ASCII prefix mismatch counter or fall back to Unicode case-folding.
        let em_dash_line = format!("{} Item — ITEM", "— ".repeat(12));
        let mut ascii_lower = Vec::new();
        let mut folded = String::new();
        let mut orig_col_at = Vec::new();
        let mut fast_matches = Vec::new();
        find_ascii_needle_on_line(
            0,
            &em_dash_line,
            "item",
            true,
            &mut ascii_lower,
            &mut folded,
            &mut orig_col_at,
            &mut fast_matches,
        );
        assert!(folded.is_empty(), "em-dashes must not trigger folded fallback");
        let expected_em_matches = vec![
            Match {
                line: 0,
                start: 25,
                end: 29,
            },
            Match {
                line: 0,
                start: 32,
                end: 36,
            },
        ];
        assert_eq!(fast_matches, expected_em_matches);
        let em_dash_doc = Document::plain(em_dash_line);
        assert_eq!(find_matches(&em_dash_doc, "item", DisplayMode::Ansi), expected_em_matches);
        assert!(find_matches(&em_dash_doc, "absent_key", DisplayMode::Ansi).is_empty());
    }

    #[test]
    fn next_match_index_forward_backward_and_wrap() {
        let matches = vec![
            Match {
                line: 2,
                start: 4,
                end: 8,
            },
            Match {
                line: 5,
                start: 0,
                end: 4,
            },
            Match {
                line: 9,
                start: 2,
                end: 6,
            },
        ];
        assert_eq!(next_match_index(&matches, 0, 0, true), Some(0));
        assert_eq!(next_match_index(&matches, 2, 4, true), Some(1));
        assert_eq!(next_match_index(&matches, 9, 2, true), Some(0));
        assert_eq!(next_match_index(&matches, 9, 2, false), Some(1));
        assert_eq!(next_match_index(&matches, 0, 0, false), Some(2));
        assert_eq!(next_match_index(&[], 0, 0, true), None);
    }

    #[test]
    fn tree_navigation_and_viewport_framing() {
        let flat = nav_tree();
        assert_eq!(tree_parent(&flat, 3), 2);
        assert_eq!(tree_parent(&flat, 2), 1);
        assert_eq!(tree_parent(&flat, 1), 1);
        assert_eq!(tree_child(&flat, 1), 2);
        assert_eq!(tree_child(&flat, 3), 3);

        assert_eq!(tree_next_sibling(&flat, 3), 4);
        assert_eq!(tree_prev_sibling(&flat, 4), 3);
        assert_eq!(tree_next_sibling(&flat, 4), 5);
        assert_eq!(tree_next_sibling(&flat, 5), 6);
        assert_eq!(tree_prev_sibling(&flat, 3), 2);
        assert_eq!(tree_next_sibling(&flat, 7), 7);
        assert_eq!(tree_prev_sibling(&flat, 0), 0);

        assert_eq!(tree_pre_order_next(&flat, 1), 2);
        assert_eq!(tree_pre_order_next(&flat, 7), 7);
        assert_eq!(tree_pre_order_prev(&flat, 2), 1);
        assert_eq!(tree_pre_order_prev(&flat, 0), 0);

        assert_eq!(node_at_line(&flat, 5), Some(4));
        assert_eq!(node_at_line(&flat, 99), None);

        assert_eq!(frame_top(20, 29, 40, 1000), 6);
        assert_eq!(frame_top(100, 200, 40, 1000), 97);
        assert_eq!(frame_top(0, 2, 40, 1000), 0);
        assert_eq!(frame_top(999, 999, 40, 1000), 980);

        assert_eq!(scroll_to_anchor(15, 10, 12, 1000), 10);
        assert_eq!(scroll_to_anchor(0, 50, 12, 1000), 0);
        assert_eq!(scroll_to_anchor(999, 0, 12, 1000), 991);

        assert_eq!(tree_pre_order_next(&[], 0), 0);
        assert_eq!(tree_pre_order_prev(&[], 0), 0);
        assert_eq!(tree_prev_sibling(&[], 0), 0);
        assert_eq!(tree_child(&[], 0), 0);
        assert_eq!(tree_next_sibling(&[], 0), 0);
    }
}
