use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;

use crate::display::{
    DisplayMode, display_width, has_wide_character, is_non_printable_char,
    visit_display_cell_sources,
};
use crate::model::Line;

/// How the pager lays out logical lines across terminal rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WrapMode {
    #[default]
    Off,
    Hard,
    Word,
}

impl WrapMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Hard => "hard",
            Self::Word => "word",
        }
    }

    pub fn is_active(self) -> bool {
        self != Self::Off
    }

    pub fn active(self) -> Option<ActiveWrapMode> {
        match self {
            Self::Off => None,
            Self::Hard => Some(ActiveWrapMode::Hard),
            Self::Word => Some(ActiveWrapMode::Word),
        }
    }
}

/// Active wrapping strategy that produces wrapped screen rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ActiveWrapMode {
    #[default]
    Hard,
    Word,
}

impl ActiveWrapMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hard => "hard",
            Self::Word => "word",
        }
    }
}

/// Geometry of a single screen row within a wrapped document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrappedRow {
    pub row: usize,
    pub line: usize,
    pub offset: usize,
    pub last_offset: usize,
    pub source_width: usize,
    pub source_end: usize,
    pub indent_width: usize,
    pub continues: bool,
    pub wrap_marker: bool,
    pub suffix_width: usize,
}

/// Right-edge cells reserved on a logical line's first and continuation rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WrapDecoration {
    pub first_width: usize,
    pub first_continuation_width: Option<usize>,
    pub continuation_width: usize,
}

/// Variable row boundaries for word-wrapped or wide-character lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordWrapLine {
    pub offsets: Vec<usize>,
    pub prefix_width: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DecoratedLineWidths {
    first_source_width: usize,
    continuation_stride: usize,
    first_continuation_stride: usize,
    first_suffix_width: usize,
    first_continuation_suffix_width: usize,
    continuation_suffix_width: usize,
}

/// Complete row layout for a slice of logical lines at a fixed content width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrapPlan {
    pub row_count: usize,
    pub row_width: usize,
    pub row_stride: usize,
    pub first_row: Vec<usize>,
    pub last_row: Vec<usize>,
    pub line_width: Vec<usize>,
    decorated: HashMap<usize, DecoratedLineWidths>,
    pub word_rows: HashMap<usize, WordWrapLine>,
}

impl WrapPlan {
    #[inline]
    fn widths_at(&self, line: usize, single_row: bool) -> DecoratedLineWidths {
        if let Some(&dec) = self.decorated.get(&line) {
            return dec;
        }
        DecoratedLineWidths {
            first_source_width: if single_row {
                self.row_width
            } else {
                self.row_stride
            },
            continuation_stride: self.row_stride,
            first_continuation_stride: self.row_stride,
            first_suffix_width: 0,
            first_continuation_suffix_width: 0,
            continuation_suffix_width: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewLayout {
    pub gutter_width: usize,
    pub guide_width: usize,
    pub content_width: usize,
    pub margin_width: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrapChrome {
    pub gutter_width: usize,
    pub guide_width: usize,
}

/// Fit pager chrome around at least one source column, keeping a second column
/// for a continuation marker when wrapping has room.
pub fn fit_view_layout(
    total_width: usize,
    gutter_width: usize,
    guide_width: usize,
    margin_width: usize,
    wrap_lines: bool,
) -> ViewLayout {
    let width = total_width.max(1);
    let margin = margin_width.min(width - 1);
    let available_width = width - margin;
    let min_content_width = if wrap_lines && available_width > 1 {
        2
    } else {
        1
    };
    let mut gutter = gutter_width;
    let mut guide = guide_width;
    if available_width.saturating_sub(gutter + guide) < min_content_width {
        gutter = 0;
    }
    if available_width.saturating_sub(gutter + guide) < min_content_width {
        guide = 0;
    }
    ViewLayout {
        gutter_width: gutter,
        guide_width: guide,
        content_width: available_width - gutter - guide,
        margin_width: margin,
    }
}

/// Fit optional left-side chrome while keeping room for text and a wrap marker.
pub fn fit_wrap_chrome(total_width: usize, gutter_width: usize, guide_width: usize) -> WrapChrome {
    let layout = fit_view_layout(total_width, gutter_width, guide_width, 0, true);
    WrapChrome {
        gutter_width: layout.gutter_width,
        guide_width: layout.guide_width,
    }
}

/// Resolve one screen row from `plan`.
pub fn wrapped_row_at(plan: &WrapPlan, row: usize) -> Option<WrappedRow> {
    if row >= plan.row_count || plan.first_row.is_empty() {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = plan.first_row.len() - 1;
    while lo < hi {
        let mid = (lo + hi + 1) >> 1;
        if plan.first_row[mid] <= row {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let within = row - plan.first_row[lo];
    let last_within = plan.last_row[lo] - plan.first_row[lo];
    let widths = plan.widths_at(lo, last_within == 0);
    let first_source = widths.first_source_width;
    let first_cont_stride = widths.first_continuation_stride;
    let stride = widths.continuation_stride;
    let word_rows = plan.word_rows.get(&lo);

    let offset = if let Some(wr) = word_rows {
        wr.offsets[within]
    } else if within == 0 {
        0
    } else if within == 1 {
        first_source
    } else {
        first_source + first_cont_stride + (within - 2) * stride
    };

    let last_offset = if let Some(wr) = word_rows {
        wr.offsets[last_within]
    } else if last_within == 0 {
        0
    } else if last_within == 1 {
        first_source
    } else {
        first_source + first_cont_stride + (last_within - 2) * stride
    };

    let suffix_width = if within == 0 {
        widths.first_suffix_width
    } else if within == 1 {
        widths.first_continuation_suffix_width
    } else {
        widths.continuation_suffix_width
    };
    let continues = within < last_within;
    let available = plan.row_width - suffix_width;
    let wrap_marker = continues && available > 1;
    let indent_width = if let Some(wr) = word_rows {
        continuation_indent_width(
            wr.prefix_width,
            within,
            offset,
            available,
            usize::from(wrap_marker),
            if continues {
                1
            } else {
                plan.line_width[lo].saturating_sub(offset)
            },
        )
    } else {
        0
    };
    let source_width = available
        .saturating_sub(indent_width)
        .saturating_sub(usize::from(wrap_marker));
    let source_end = match word_rows {
        Some(wr) if continues => wr.offsets[within + 1],
        _ => plan.line_width[lo].min(offset + source_width),
    };
    Some(WrappedRow {
        row,
        line: lo,
        offset,
        last_offset,
        source_width,
        source_end,
        indent_width,
        continues,
        wrap_marker,
        suffix_width,
    })
}

/// Resolve the wrapped row containing `display_col` on logical line `line`.
pub fn wrapped_row_for_position(
    plan: &WrapPlan,
    line: usize,
    display_col: usize,
) -> Option<WrappedRow> {
    if line >= plan.first_row.len() {
        return None;
    }
    let first = plan.first_row[line];
    let last = plan.last_row[line];
    let col = display_col;
    if let Some(wr) = plan.word_rows.get(&line) {
        let mut lo = 0usize;
        let mut hi = wr.offsets.len() - 1;
        while lo < hi {
            let mid = (lo + hi + 1) >> 1;
            if wr.offsets[mid] <= col {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        return wrapped_row_at(plan, first + lo);
    }
    let mut row = first;
    let widths = plan.widths_at(line, first == last);
    let first_source = widths.first_source_width;
    if first < last && col >= first_source {
        let first_cont_stride = widths.first_continuation_stride;
        let after_first = col - first_source;
        row = first + 1;
        if first + 1 < last && after_first >= first_cont_stride {
            row = first + 2 + (after_first - first_cont_stride) / widths.continuation_stride;
        }
    }
    wrapped_row_at(plan, row.min(last))
}

/// Lay logical lines out into fixed-width screen rows.
pub fn build_wrap_plan(
    lines: &[Line],
    mode: DisplayMode,
    width: usize,
    decorations: &HashMap<usize, WrapDecoration>,
    wrap_mode: ActiveWrapMode,
) -> WrapPlan {
    build_wrap_plan_from(
        lines.len(),
        |i| &lines[i],
        mode,
        width,
        decorations,
        wrap_mode,
    )
}

/// Lay `line_count` logical lines fetched via `line_at` out into fixed-width screen rows.
pub fn build_wrap_plan_from<'a>(
    line_count: usize,
    line_at: impl Fn(usize) -> &'a Line,
    display_mode: DisplayMode,
    width: usize,
    decorations: &HashMap<usize, WrapDecoration>,
    mode: ActiveWrapMode,
) -> WrapPlan {
    let row_width = width.max(1);
    let row_stride = row_width.saturating_sub(1).max(1);
    let mut row_count = 0usize;
    let mut first_row = Vec::with_capacity(line_count);
    let mut last_row = Vec::with_capacity(line_count);
    let mut line_width = Vec::with_capacity(line_count);
    let mut decorated = HashMap::with_capacity(decorations.len());
    let mut word_rows = HashMap::new();
    let has_decorations = !decorations.is_empty();

    let max_suffix = row_width - 1;
    for line_idx in 0..line_count {
        let line = line_at(line_idx);
        first_row.push(row_count);
        let decoration = if has_decorations {
            decorations.get(&line_idx)
        } else {
            None
        };
        let first_suffix = decoration.map_or(0, |d| d.first_width).min(max_suffix);
        let cont_suffix = decoration
            .map_or(0, |d| d.continuation_width)
            .min(max_suffix);
        let first_cont_suffix = decoration
            .and_then(|d| d.first_continuation_width)
            .unwrap_or(cont_suffix)
            .min(max_suffix);

        let first_available = row_width - first_suffix;
        let first_cont_available = row_width - first_cont_suffix;
        let cont_available = row_width - cont_suffix;

        let first_stride = if first_available > 1 {
            first_available - 1
        } else {
            first_available
        };
        let next_stride = if first_cont_available > 1 {
            first_cont_available - 1
        } else {
            first_cont_available
        };
        let later_stride = if cont_available > 1 {
            cont_available - 1
        } else {
            cont_available
        };

        let disp_width = display_width(line, display_mode);
        line_width.push(disp_width);
        let mut count = 1usize;
        let mut wr_entry: Option<WordWrapLine> = None;

        if row_width > 1 && disp_width > first_available {
            let narrow = !has_wide_character(&line.text, display_mode);
            let words = mode == ActiveWrapMode::Word
                && needs_variable_word_layout(&line.text)
                && (!narrow
                    || word_wrap_differs_from_hard(
                        &line.text,
                        display_mode,
                        disp_width,
                        row_width,
                        first_suffix,
                        first_cont_suffix,
                        cont_suffix,
                    ));
            if words || !narrow {
                wr_entry = build_word_wrap_line(
                    line,
                    display_mode,
                    row_width,
                    first_suffix,
                    first_cont_suffix,
                    cont_suffix,
                    words,
                );
                if let Some(ref rows) = wr_entry {
                    count = rows.offsets.len();
                }
            }
        }

        if count == 1 && disp_width > first_available {
            let after_first = disp_width - first_stride;
            if after_first <= first_cont_available {
                count = 2;
            } else {
                let after_next = after_first - next_stride;
                let middle = if after_next <= cont_available {
                    0
                } else {
                    (after_next - cont_available).div_ceil(later_stride)
                };
                count = 3 + middle;
            }
        }

        row_count += count;
        last_row.push(row_count - 1);
        if decoration.is_some() {
            decorated.insert(
                line_idx,
                DecoratedLineWidths {
                    first_source_width: if count == 1 {
                        first_available
                    } else {
                        first_stride
                    },
                    first_continuation_stride: next_stride,
                    continuation_stride: later_stride,
                    first_suffix_width: first_suffix,
                    first_continuation_suffix_width: first_cont_suffix,
                    continuation_suffix_width: cont_suffix,
                },
            );
        }
        if let Some(wr) = wr_entry {
            word_rows.insert(line_idx, wr);
        }
    }

    WrapPlan {
        row_count,
        row_width,
        row_stride,
        first_row,
        last_row,
        line_width,
        decorated,
        word_rows,
    }
}

pub(crate) fn build_word_wrap_line(
    line: &Line,
    mode: DisplayMode,
    row_width: usize,
    first_suffix_width: usize,
    first_continuation_suffix_width: usize,
    continuation_suffix_width: usize,
    words: bool,
) -> Option<WordWrapLine> {
    let disp_width = display_width(line, mode);
    let character_classes = classify_display_cells(&line.text, mode, words, disp_width);
    let width = character_classes.len();
    let mut prefix_width = 0usize;
    while words
        && prefix_width < width
        && (character_classes[prefix_width] & PREFIX_CHARACTER) != 0
    {
        prefix_width += 1;
    }
    if prefix_width == width {
        prefix_width = 0;
    }

    let mut offsets: Vec<usize> = Vec::new();
    let mut offset = 0usize;
    let mut indented_any_row = false;

    loop {
        let row = offsets.len();
        let suffix_width = if row == 0 {
            first_suffix_width
        } else if row == 1 {
            first_continuation_suffix_width
        } else {
            continuation_suffix_width
        };
        let available = row_width - suffix_width;
        let remaining = width - offset;
        let mut indent = continuation_indent_width(
            prefix_width,
            row,
            offset,
            available,
            0,
            remaining,
        );
        if remaining <= available - indent {
            indented_any_row |= indent > 0;
            offsets.push(offset);
            break;
        }

        let marker_width = usize::from(available > 1);
        indent = continuation_indent_width(prefix_width, row, offset, available, marker_width, 1);
        indented_any_row |= indent > 0;
        let source_width = available
            .saturating_sub(indent)
            .saturating_sub(marker_width)
            .max(1);
        let next_offset =
            word_boundary(&character_classes, offset, source_width, prefix_width, words);
        offsets.push(offset);
        offset = next_offset;
        if offset >= width {
            break;
        }
    }

    if !indented_any_row
        && has_fixed_wrap_offsets(
            &offsets,
            width,
            row_width,
            first_suffix_width,
            first_continuation_suffix_width,
            continuation_suffix_width,
        )
    {
        return None;
    }
    Some(WordWrapLine {
        offsets,
        prefix_width,
    })
}

pub(crate) fn has_fixed_wrap_offsets(
    offsets: &[usize],
    line_width: usize,
    row_width: usize,
    first_suffix_width: usize,
    first_continuation_suffix_width: usize,
    continuation_suffix_width: usize,
) -> bool {
    let mut offset = 0usize;
    for (row, &row_offset) in offsets.iter().enumerate() {
        if row_offset != offset {
            return false;
        }
        let suffix_width = if row == 0 {
            first_suffix_width
        } else if row == 1 {
            first_continuation_suffix_width
        } else {
            continuation_suffix_width
        };
        let available = row_width - suffix_width;
        if line_width.saturating_sub(offset) <= available {
            return row + 1 == offsets.len();
        }
        offset += if available > 1 {
            available - 1
        } else {
            available
        };
    }
    false
}

fn word_boundary(
    character_classes: &[u8],
    offset: usize,
    source_width: usize,
    prefix_width: usize,
    words: bool,
) -> usize {
    let continued = |i: usize| character_classes.get(i).is_some_and(|&c| (c & CONTINUATION) != 0);
    let mut hard_end = character_classes.len().min(offset + source_width);
    let mut before = hard_end;
    while before > offset && continued(before) {
        before -= 1;
    }
    if before > offset {
        hard_end = before;
    } else {
        while continued(hard_end) {
            hard_end += 1;
        }
    }
    if !words {
        return hard_end;
    }
    let mut boundary: Option<usize> = None;
    let mut i = offset.max(prefix_width);
    while i < hard_end {
        if (character_classes[i] & BREAK_WHITESPACE) == 0 {
            i += 1;
            continue;
        }
        while i < hard_end && (character_classes[i] & BREAK_WHITESPACE) != 0 {
            i += 1;
        }
        boundary = Some(i.min(hard_end));
    }
    boundary.unwrap_or(hard_end)
}

const PREFIX_CHARACTER: u8 = 1;
const BREAK_WHITESPACE: u8 = 2;
const CONTINUATION: u8 = 4;

fn classify_display_cells(
    text: &str,
    mode: DisplayMode,
    words: bool,
    width: usize,
) -> Vec<u8> {
    let mut classes = vec![0u8; width];
    let mut cell = 0usize;
    visit_display_cell_sources(text, mode, |start, end, drawn, continued| {
        if cell < classes.len() {
            let base = if words {
                classify_source_range(text, start, end, drawn)
            } else {
                0
            };
            classes[cell] = base | if continued { CONTINUATION } else { 0 };
            cell += 1;
        }
        true
    });
    classes
}

fn needs_variable_word_layout(text: &str) -> bool {
    let mut leading_prefix = true;
    let mut has_prefix = false;
    let mut saw_break_whitespace = false;
    for ch in text.chars() {
        if ch == '\x08' {
            return true;
        }
        if is_break_whitespace_character(ch) {
            saw_break_whitespace = true;
        } else if saw_break_whitespace {
            return true;
        }
        if leading_prefix {
            if is_prefix_character(ch) {
                has_prefix = true;
                continue;
            }
            if is_non_printable_char(ch) {
                return true;
            }
            if has_prefix {
                return true;
            }
            leading_prefix = false;
        }
    }
    false
}

fn word_wrap_differs_from_hard(
    text: &str,
    mode: DisplayMode,
    line_width: usize,
    row_width: usize,
    first_suffix_width: usize,
    first_continuation_suffix_width: usize,
    continuation_suffix_width: usize,
) -> bool {
    let mut prefix_width = 0usize;
    visit_display_cell_sources(text, mode, |start, end, drawn, _continued| {
        if (classify_source_range(text, start, end, drawn) & PREFIX_CHARACTER) == 0 {
            return false;
        }
        prefix_width += 1;
        true
    });
    if prefix_width == line_width {
        prefix_width = 0;
    }

    let mut row = 0usize;
    let mut offset = 0usize;
    let mut hard_end = 0usize;
    let mut relevant_start = 0usize;
    let mut continues = false;
    let mut saw_break = false;
    let mut last_was_break = false;

    let prepare_row = |row: usize,
                       offset: usize,
                       continues: &mut bool,
                       hard_end: &mut usize,
                       relevant_start: &mut usize,
                       saw_break: &mut bool,
                       last_was_break: &mut bool|
     -> bool {
        let suffix_width = if row == 0 {
            first_suffix_width
        } else if row == 1 {
            first_continuation_suffix_width
        } else {
            continuation_suffix_width
        };
        let available = row_width - suffix_width;
        let remaining = line_width - offset;
        *continues = remaining > available;
        let marker_width = usize::from(*continues && available > 1);
        if continuation_indent_width(
            prefix_width,
            row,
            offset,
            available,
            marker_width,
            if *continues { 1 } else { remaining },
        ) > 0
        {
            return true;
        }
        *hard_end = if *continues {
            offset + available - marker_width
        } else {
            line_width
        };
        *relevant_start = offset.max(prefix_width);
        *saw_break = false;
        *last_was_break = false;
        false
    };

    let _ = prepare_row(
        row,
        offset,
        &mut continues,
        &mut hard_end,
        &mut relevant_start,
        &mut saw_break,
        &mut last_was_break,
    );
    let mut display_col = 0usize;
    let mut differs = false;
    visit_display_cell_sources(text, mode, |start, end, drawn, _continued| {
        while display_col >= hard_end {
            if continues && saw_break && !last_was_break {
                differs = true;
                return false;
            }
            offset = hard_end;
            row += 1;
            if prepare_row(
                row,
                offset,
                &mut continues,
                &mut hard_end,
                &mut relevant_start,
                &mut saw_break,
                &mut last_was_break,
            ) {
                differs = true;
                return false;
            }
            if !continues {
                return false;
            }
        }

        if display_col >= relevant_start {
            last_was_break =
                (classify_source_range(text, start, end, drawn) & BREAK_WHITESPACE) != 0;
            saw_break |= last_was_break;
        }
        display_col += 1;
        true
    });
    differs || (continues && saw_break && !last_was_break)
}

fn classify_source_range(text: &str, start: usize, end: usize, drawn: Option<&str>) -> u8 {
    if let Some(d) = drawn {
        return classify_source_range(d, 0, d.len(), None);
    }
    let mut classes = PREFIX_CHARACTER;
    for ch in text[start..end].chars() {
        if !is_prefix_character(ch) {
            classes &= !PREFIX_CHARACTER;
        }
        if is_break_whitespace_character(ch) {
            classes |= BREAK_WHITESPACE;
        }
    }
    classes
}

fn continuation_indent_width(
    prefix_width: usize,
    row: usize,
    offset: usize,
    available: usize,
    marker_width: usize,
    required_source_width: usize,
) -> usize {
    if row == 0 || prefix_width == 0 || offset < prefix_width {
        return 0;
    }
    if available.saturating_sub(prefix_width + marker_width) >= required_source_width {
        prefix_width
    } else {
        0
    }
}

fn is_break_whitespace_character(ch: char) -> bool {
    is_whitespace_character(ch)
        && !matches!(ch, '\u{00a0}' | '\u{2007}' | '\u{202f}' | '\u{feff}')
}

fn is_whitespace_character(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{feff}'
}

fn unicode_punctuation_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\p{Punctuation}$").expect("punctuation regex"))
}

fn is_prefix_character(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_whitespace() || ch.is_ascii_punctuation();
    }
    let mut buf = [0u8; 4];
    is_whitespace_character(ch) || unicode_punctuation_re().is_match(ch.encode_utf8(&mut buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Document;

    fn lines_of(text: &str) -> Vec<Line> {
        Document::plain(text).lines
    }

    #[test]
    fn wrap_layout_retains_room_for_text_and_marker() {
        assert_eq!(
            fit_wrap_chrome(8, 4, 1),
            WrapChrome {
                gutter_width: 4,
                guide_width: 1
            }
        );
        assert_eq!(
            fit_wrap_chrome(6, 4, 1),
            WrapChrome {
                gutter_width: 0,
                guide_width: 1
            }
        );
        assert_eq!(
            fit_wrap_chrome(5, 4, 0),
            WrapChrome {
                gutter_width: 0,
                guide_width: 0
            }
        );
        assert_eq!(
            fit_wrap_chrome(2, 0, 1),
            WrapChrome {
                gutter_width: 0,
                guide_width: 0
            }
        );
    }

    #[test]
    fn hard_wrap_splits_long_lines_and_keeps_empty_lines() {
        let lines = lines_of("abcdefgh\n\nij");
        let plan = build_wrap_plan(
            &lines,
            DisplayMode::Pictures,
            4,
            &HashMap::new(),
            ActiveWrapMode::Hard,
        );
        assert_eq!(plan.row_count, 5);
        assert_eq!(plan.first_row, vec![0, 3, 4]);
        assert_eq!(plan.last_row, vec![2, 3, 4]);
        assert_eq!(
            wrapped_row_at(&plan, 0),
            Some(WrappedRow {
                row: 0,
                line: 0,
                offset: 0,
                last_offset: 6,
                source_width: 3,
                source_end: 3,
                indent_width: 0,
                continues: true,
                wrap_marker: true,
                suffix_width: 0,
            })
        );
        assert_eq!(
            wrapped_row_at(&plan, 2),
            Some(WrappedRow {
                row: 2,
                line: 0,
                offset: 6,
                last_offset: 6,
                source_width: 4,
                source_end: 8,
                indent_width: 0,
                continues: false,
                wrap_marker: false,
                suffix_width: 0,
            })
        );
        assert_eq!(wrapped_row_at(&plan, 5), None);
    }

    #[test]
    fn word_wrap_breaks_at_words_and_indents_by_prefix() {
        let lines = lines_of("  #  foo bar");
        let plan = build_wrap_plan(
            &lines,
            DisplayMode::Pictures,
            11,
            &HashMap::new(),
            ActiveWrapMode::Word,
        );
        assert_eq!(plan.row_count, 2);
        assert_eq!(wrapped_row_at(&plan, 0).unwrap().source_end, 9);
        let r1 = wrapped_row_at(&plan, 1).unwrap();
        assert_eq!((r1.offset, r1.indent_width, r1.source_end), (9, 5, 12));
        assert_eq!(wrapped_row_for_position(&plan, 0, 8).unwrap().row, 0);
        assert_eq!(wrapped_row_for_position(&plan, 0, 9).unwrap().row, 1);
    }

    #[test]
    fn word_wrap_handles_tabs_overstrikes_and_non_breaking_spaces() {
        for sep in ["\u{00a0}", "\u{2007}", "\u{202f}", "\u{feff}"] {
            let text = format!("foo{sep}bar");
            let plan = build_wrap_plan(
                &lines_of(&text),
                DisplayMode::Pictures,
                4,
                &HashMap::new(),
                ActiveWrapMode::Word,
            );
            assert_eq!(plan.word_rows.get(&0), None);
        }

        let cases = [
            ("abcde\tfghij", "abcde   fghij", 7),
            ("ab\tcdefgh", "ab  cdefgh", 6),
            ("\tfoo bar baz", "    foo bar baz", 9),
            ("  -\x08--\x08- ab cd ef gh", "  -- ab cd ef gh", 12),
        ];
        for (a, b, w) in cases {
            let pa = build_wrap_plan(
                &lines_of(a),
                DisplayMode::Ansi,
                w,
                &HashMap::new(),
                ActiveWrapMode::Word,
            );
            let pb = build_wrap_plan(
                &lines_of(b),
                DisplayMode::Ansi,
                w,
                &HashMap::new(),
                ActiveWrapMode::Word,
            );
            let rows_a: Vec<_> = (0..pa.row_count)
                .map(|r| {
                    let row = wrapped_row_at(&pa, r).unwrap();
                    (row.offset, row.source_end, row.indent_width)
                })
                .collect();
            let rows_b: Vec<_> = (0..pb.row_count)
                .map(|r| {
                    let row = wrapped_row_at(&pb, r).unwrap();
                    (row.offset, row.source_end, row.indent_width)
                })
                .collect();
            assert_eq!(rows_a, rows_b, "{a:?}");
        }
    }

    #[test]
    fn decorations_and_wide_character_boundaries() {
        let mut dec = HashMap::new();
        dec.insert(
            0,
            WrapDecoration {
                first_width: 1,
                first_continuation_width: Some(3),
                continuation_width: 1,
            },
        );
        let plan = build_wrap_plan(
            &lines_of("abcdefghij"),
            DisplayMode::Pictures,
            7,
            &dec,
            ActiveWrapMode::Hard,
        );
        assert_eq!(plan.row_count, 3);
        assert_eq!(wrapped_row_for_position(&plan, 0, 4).unwrap().row, 0);
        assert_eq!(wrapped_row_for_position(&plan, 0, 5).unwrap().row, 1);
        assert_eq!(wrapped_row_for_position(&plan, 0, 8).unwrap().row, 2);

        for mode in [ActiveWrapMode::Hard, ActiveWrapMode::Word] {
            let wide_plan = build_wrap_plan(
                &lines_of("ab漢字cd"),
                DisplayMode::Pictures,
                4,
                &HashMap::new(),
                mode,
            );
            assert_eq!(
                wide_plan.word_rows.get(&0).unwrap().offsets,
                vec![0, 2, 4]
            );
        }

        let fixed_wide = build_wrap_plan(
            &lines_of("abc漢d字ef"),
            DisplayMode::Pictures,
            4,
            &HashMap::new(),
            ActiveWrapMode::Hard,
        );
        assert_eq!(fixed_wide.word_rows.get(&0), None);
        assert_eq!(fixed_wide.row_count, 3);

        let solo_wide = build_wrap_plan(
            &lines_of("漢字"),
            DisplayMode::Pictures,
            2,
            &HashMap::new(),
            ActiveWrapMode::Hard,
        );
        assert_eq!(solo_wide.word_rows.get(&0).unwrap().offsets, vec![0, 2]);
    }

    #[test]
    fn build_wrap_plan_from_matches_slice_and_skips_unselected_lines() {
        let backing = lines_of("  #  alpha beta\nSKIPPED VERY LONG LINE THAT MUST NOT BE READ\n漢字xy");
        let selected_indices = [0usize, 2usize];
        let materialized = vec![backing[0].clone(), backing[2].clone()];
        let from_accessor = build_wrap_plan_from(
            selected_indices.len(),
            |idx| &backing[selected_indices[idx]],
            DisplayMode::Pictures,
            9,
            &HashMap::new(),
            ActiveWrapMode::Word,
        );
        let from_slice = build_wrap_plan(
            &materialized,
            DisplayMode::Pictures,
            9,
            &HashMap::new(),
            ActiveWrapMode::Word,
        );
        assert_eq!(from_accessor, from_slice);

        let full_plan = build_wrap_plan(
            &backing,
            DisplayMode::Pictures,
            9,
            &HashMap::new(),
            ActiveWrapMode::Word,
        );
        assert_ne!(from_accessor.row_count, full_plan.row_count);

        let empty_plan = build_wrap_plan_from(
            0,
            |_| panic!("empty plan must not invoke line_at"),
            DisplayMode::Pictures,
            9,
            &HashMap::new(),
            ActiveWrapMode::Hard,
        );
        assert_eq!(empty_plan.row_count, 0);
        assert_eq!(wrapped_row_at(&empty_plan, 0), None);
    }
}
