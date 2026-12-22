use std::collections::HashMap;
use std::sync::Arc;

pub use crate::actions::Match;
use crate::actions::{clamp, diff_content_row_count, max_pager_top, max_top};
use crate::ansi::{RESET, Style, cp_len, paint, sgr_into, split_ansi, strip_ansi, term};
use crate::blame::{BLAME_WIDTH, blame_label};
use crate::display::{
    DisplayCell, DisplayMode, display_column_of, display_line, display_line_with, display_width,
    drawn_characters, show_controls, shown_cells, truncate,
};
use crate::fold::FoldPlan;
use crate::highlight::{overlay_span_style, span_style};
use crate::lineedit::first_shown;
use crate::model::{
    BlameLine, Document, Line, StructureKind, StructureNode, TokenClass, ViewMode,
};
use crate::tasklog::SPINNER;
pub use crate::tasklog::{
    DialogSpan, DialogTone, KEY_PLUG_MS, SecurityKey, SecurityKeyLight, web_addresses,
};
use crate::theme::{line_bg, style_for, ui};
use crate::width::{char_columns, columns, graphemes, visible_width};
use crate::wrap::{
    WrapDecoration, WrapMode, WrapPlan, WrappedRow, build_wrap_plan_from, fit_view_layout,
    wrapped_row_at, wrapped_row_for_position,
};

pub const DIFF_MARGIN_WIDTH: usize = 3;
pub const KEY_ROWS: usize = KEY_FACE.len() + 2;
pub const KEY_REACH: usize = KEY_FACE[0].len() + 1;

const END_MARK_WIDE: [&str; 3] = ["☙   ❦   ❧", "☙   ❧", "❦"];
const END_MARK_COMPACT: [&str; 3] = ["☙ ❦ ❧", "☙ ❧", "❦"];
const END_MARK_NARROW: [&str; 1] = ["❦"];

const MATCH_BLOCK_SIZE: usize = 64;
const HIGHLIGHT_GAUGE_WIDTH: usize = 10;
const HIGHLIGHT_LABEL: &str = "Highlighting ";
const BUTTON_GAP: usize = 3;
const DIALOG_HMARGIN: usize = 2;

const KEY_FACE: [[char; 6]; 5] = [
    ['╭', '─', '*', '*', '─', '╮'],
    ['┤', ' ', ' ', ' ', ' ', '│'],
    ['│', ' ', ' ', ' ', '|', '│'],
    ['┤', ' ', ' ', ' ', ' ', '│'],
    ['╰', '─', '*', '*', '─', '╯'],
];
const KEY_JOINS: [char; 5] = ['╟', '║', '║', '║', '╟'];
const KEY_PLUG: [[char; 5]; 3] = [
    ['╭', '─', '─', '─', '─'],
    ['│', ' ', '*', '*', ' '],
    ['╰', '─', '─', '─', '─'],
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffAnnotationKind {
    ExpandUp,
    ExpandDown,
    DiffMetadata,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffAnnotation {
    pub line: usize,
    pub kind: DiffAnnotationKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiffTotals {
    pub adds: usize,
    pub dels: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyHint {
    pub key: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlameView {
    pub lines: Vec<Option<BlameLine>>,
    pub offset: usize,
    pub now: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPos {
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenPos {
    pub row: usize,
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HighlightProgress {
    pub fraction: f64,
    pub frame: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OverlayState {
    pub title: String,
    pub lines: Vec<Line>,
    pub lines_offset: usize,
    pub scroll: usize,
    pub footer: String,
    pub selected_line: Option<usize>,
    pub source_view: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DialogButtonKind {
    Default,
    Cancel,
    #[default]
    Normal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogButton {
    pub label: String,
    pub hotkey: String,
    pub kind: DialogButtonKind,
}

impl DialogButton {
    pub fn new(label: impl Into<String>, hotkey: impl Into<String>, kind: DialogButtonKind) -> Self {
        Self {
            label: label.into(),
            hotkey: hotkey.into(),
            kind,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogCheckBox {
    pub label: String,
    pub hotkey: String,
    pub checked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogInputLine {
    pub label: String,
    pub hotkey: String,
    pub value: String,
    pub cursor: usize,
    pub scroll: usize,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogRadioButton {
    pub label: String,
    pub hotkey: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogRadioButtons {
    pub label: String,
    pub hotkey: String,
    pub buttons: Vec<DialogRadioButton>,
    pub selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogSlider {
    pub label: String,
    pub hotkey: String,
    pub stop_count: usize,
    pub stop: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogField {
    CheckBox(DialogCheckBox),
    InputLine(DialogInputLine),
    RadioButtons(DialogRadioButtons),
    Slider(DialogSlider),
}

impl DialogField {
    pub fn hotkey(&self) -> &str {
        match self {
            Self::CheckBox(f) => &f.hotkey,
            Self::InputLine(f) => &f.hotkey,
            Self::RadioButtons(f) => &f.hotkey,
            Self::Slider(f) => &f.hotkey,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DialogState {
    pub title: String,
    pub body: Vec<String>,
    pub buttons: Vec<DialogButton>,
    pub output: bool,
    pub spans: Option<Vec<Vec<DialogSpan>>>,
    pub width: Option<usize>,
    pub focus: Option<usize>,
    pub pushed: Option<usize>,
    pub fields: Vec<DialogField>,
    pub field_focus: Option<usize>,
    pub security_key: Option<SecurityKey>,
}

#[derive(Debug, Clone, Default)]
pub struct ViewState {
    pub top: usize,
    pub left: usize,
    pub width: usize,
    pub height: usize,
    pub color: bool,
    pub is_diff: bool,
    pub show_line_numbers: bool,
    pub fold_plan: Option<Arc<FoldPlan>>,
    pub wrap_mode: WrapMode,
    pub wrap_plan: Option<Arc<WrapPlan>>,
    pub line_numbers: Option<Vec<Option<usize>>>,
    pub line_numbers_offset: usize,
    pub gutter_max_line: Option<usize>,
    pub blame: Option<BlameView>,
    pub display_mode: DisplayMode,
    pub selected: Option<StructureNode>,
    pub matches: Option<Arc<Vec<Match>>>,
    pub current_match: usize,
    pub message: String,
    pub input_line: Option<String>,
    pub overlay: Option<OverlayState>,
    pub dialog: Option<DialogState>,
    pub cursor: Option<CursorPos>,
    pub edit_hint: Option<Vec<KeyHint>>,
    pub can_expand: bool,
    pub expand_margin: bool,
    pub diff_annotations: Vec<DiffAnnotation>,
    pub diff_totals: Option<DiffTotals>,
    pub expand_row: Option<usize>,
    pub expand_up: Option<bool>,
    pub diff_metadata_rows: Vec<usize>,
    pub can_edit: bool,
    pub can_render: bool,
    pub view_mode: ViewMode,
    pub has_non_printables: bool,
    pub notice: Option<Vec<String>>,
    pub current_file: Option<String>,
    pub highlighting: Option<HighlightProgress>,
}

impl ViewState {
    pub fn display_line_count(&self, doc: &Document) -> usize {
        self.fold_plan
            .as_ref()
            .map_or(doc.lines.len(), |plan| plan.len())
    }

    pub fn display_line<'a>(&'a self, doc: &'a Document, idx: usize) -> Option<&'a Line> {
        match self.fold_plan.as_ref() {
            Some(plan) => plan.line(&doc.lines, idx),
            None => doc.lines.get(idx),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayBox {
    pub x: usize,
    pub y: usize,
    pub box_w: usize,
    pub box_h: usize,
    pub inner_w: usize,
    pub inner_h: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialogBox {
    pub x: usize,
    pub y: usize,
    pub box_w: usize,
    pub box_h: usize,
    pub inner_w: usize,
    pub inner_h: usize,
}

#[derive(Debug, Clone, Copy)]
struct SuffixCell {
    ch: char,
    style: Option<Style>,
}

#[derive(Debug, Clone)]
struct Cell {
    ch: String,
    style: Style,
    link: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct LayoutWidths {
    gutter_width: usize,
    guide_width: usize,
    content_width: usize,
    blame_width: usize,
}

struct LineMatches<'a> {
    matches: &'a [Match],
    from: usize,
    to: usize,
    current_index: Option<usize>,
    block_prefix_max_end: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarginMarker {
    ExpandUp,
    ExpandDown,
    DiffMetadata,
    DiffEnd,
}

#[derive(Debug, Clone, Copy)]
struct SelectionSpan {
    lo: usize,
    hi: usize,
    bg: Style,
}

struct ButtonPos<'a> {
    button: &'a DialogButton,
    start: usize,
    face_w: usize,
}

struct HighlightGauge {
    spinner: &'static str,
    label: &'static str,
    filled: String,
    empty: String,
}

fn end_mark_rows(width: usize, available_rows: isize) -> &'static [&'static str] {
    if available_rows >= 3 && width >= 9 {
        &END_MARK_WIDE
    } else if available_rows >= 3 && width >= 5 {
        &END_MARK_COMPACT
    } else if available_rows >= 2 && width >= 9 {
        &END_MARK_WIDE[1..]
    } else if available_rows >= 2 && width >= 5 {
        &END_MARK_COMPACT[1..]
    } else if width >= 9 {
        &END_MARK_WIDE[..1]
    } else if width >= 5 {
        &END_MARK_COMPACT[..1]
    } else {
        &END_MARK_NARROW
    }
}

pub fn diff_annotation_decoration(
    kind: DiffAnnotationKind,
    width: usize,
    label_metadata: bool,
) -> WrapDecoration {
    let available = width.saturating_sub(1);
    let first = if kind == DiffAnnotationKind::DiffMetadata && label_metadata {
        3
    } else {
        1
    };
    let first_cont = match kind {
        DiffAnnotationKind::ExpandDown => 3,
        DiffAnnotationKind::ExpandUp => 0,
        DiffAnnotationKind::DiffMetadata => 1,
    };
    let cont = match kind {
        DiffAnnotationKind::ExpandUp => 0,
        DiffAnnotationKind::ExpandDown | DiffAnnotationKind::DiffMetadata => 1,
    };
    WrapDecoration {
        first_width: first.min(available),
        first_continuation_width: Some(first_cont.min(available)),
        continuation_width: cont.min(available),
    }
}

fn plain_suffix(text: &str) -> Vec<SuffixCell> {
    text.chars()
        .map(|ch| SuffixCell { ch, style: None })
        .collect()
}

fn diff_totals_segments(totals: DiffTotals) -> (String, String) {
    (format!("+{} ", totals.adds), format!("−{}", totals.dels))
}

fn diff_totals_cells(totals: DiffTotals) -> Vec<SuffixCell> {
    let (add, del) = diff_totals_segments(totals);
    let add_style = Some(style_for(TokenClass::DiffAdd));
    let del_style = Some(style_for(TokenClass::DiffDel));
    let mut out = Vec::with_capacity(add.len() + del.len());
    for ch in add.chars() {
        out.push(SuffixCell {
            ch,
            style: add_style,
        });
    }
    for ch in del.chars() {
        out.push(SuffixCell {
            ch,
            style: del_style,
        });
    }
    out
}

pub fn diff_totals_width(totals: DiffTotals) -> usize {
    let (add, del) = diff_totals_segments(totals);
    cp_len(&add) + cp_len(&del)
}

pub fn diff_totals_decoration(
    label_width: usize,
    width: usize,
    annotation: Option<WrapDecoration>,
) -> WrapDecoration {
    let available = width.saturating_sub(1);
    let ann_first = annotation.map_or(0, |a| a.first_width);
    let ann_cont = annotation.map_or(0, |a| a.continuation_width);
    let ann_first_cont = annotation
        .and_then(|a| a.first_continuation_width)
        .unwrap_or(ann_cont);
    WrapDecoration {
        first_width: (ann_first + label_width).min(available),
        first_continuation_width: Some(ann_first_cont),
        continuation_width: ann_cont,
    }
}

pub fn labeled_diff_metadata_line_with<'a>(
    line_at: impl FnOnce(usize) -> Option<&'a Line>,
    mode: DisplayMode,
    width: usize,
    annotations: &[DiffAnnotation],
    totals_width: usize,
) -> Option<usize> {
    let metadata = annotations
        .iter()
        .find(|a| a.kind == DiffAnnotationKind::DiffMetadata)?;
    let Some(downward) = annotations
        .iter()
        .find(|a| a.kind == DiffAnnotationKind::ExpandDown)
    else {
        return Some(metadata.line);
    };
    if metadata.line != downward.line + 1 {
        return Some(metadata.line);
    }
    let Some(line) = line_at(downward.line) else {
        return Some(metadata.line);
    };
    let decoration = diff_annotation_decoration(DiffAnnotationKind::ExpandDown, width, true);
    let first_width = if downward.line == 0 && totals_width > 0 {
        diff_totals_decoration(totals_width, width, Some(decoration)).first_width
    } else {
        decoration.first_width
    };
    if display_width(line, mode) > width.max(1).saturating_sub(first_width) {
        None
    } else {
        Some(metadata.line)
    }
}

pub fn labeled_diff_metadata_line(
    lines: &[Line],
    mode: DisplayMode,
    width: usize,
    annotations: &[DiffAnnotation],
    totals_width: usize,
) -> Option<usize> {
    labeled_diff_metadata_line_with(
        |idx| lines.get(idx),
        mode,
        width,
        annotations,
        totals_width,
    )
}

fn gutter_width(doc: &Document, view: &ViewState) -> usize {
    if !view.show_line_numbers {
        return 0;
    }
    let max = if let Some(max_line) = view.gutter_max_line {
        max_line
    } else {
        match view.line_numbers.as_ref() {
            Some(nums) => nums.iter().flatten().copied().max().unwrap_or(0),
            None => view.display_line_count(doc),
        }
    };
    4.max(max.max(1).to_string().len() + 1)
}

pub fn blame_column_width(width: usize, shown: bool) -> usize {
    if shown && width >= 2 * BLAME_WIDTH {
        BLAME_WIDTH
    } else {
        0
    }
}

fn layout(doc: &Document, view: &ViewState) -> LayoutWidths {
    let blame_width = blame_column_width(view.width, view.blame.is_some());
    let fitted = fit_view_layout(
        view.width.saturating_sub(blame_width),
        gutter_width(doc, view),
        usize::from(view.selected.is_some()),
        if view.expand_margin {
            DIFF_MARGIN_WIDTH
        } else {
            0
        },
        view.wrap_mode.is_active(),
    );
    LayoutWidths {
        gutter_width: fitted.gutter_width,
        guide_width: fitted.guide_width,
        content_width: fitted.content_width + fitted.margin_width,
        blame_width,
    }
}

pub fn cursor_screen_pos(doc: &Document, view: &ViewState) -> Option<ScreenPos> {
    if let Some(ref dialog) = view.dialog {
        return dialog_cursor_pos(view.width, view.height, dialog);
    }
    let cursor = view.cursor?;
    if view.overlay.is_some() || view.height == 0 {
        return None;
    }
    let line_count = view.display_line_count(doc);
    let cursor_line = view.display_line(doc, cursor.line)?;
    let widths = layout(doc, view);
    let display_col = display_column_of(cursor_line, view.display_mode, cursor.col);
    let mut screen_line = cursor.line;
    let mut content_col = display_col as isize - view.left as isize;
    if let Some(active_mode) = view.wrap_mode.active() {
        let owned_plan;
        let plan = if let Some(ref existing) = view.wrap_plan {
            existing.as_ref()
        } else {
            owned_plan = build_wrap_plan_from(
                line_count,
                |idx| view.display_line(doc, idx).expect("display line in bounds"),
                view.display_mode,
                widths.content_width,
                &HashMap::new(),
                active_mode,
            );
            &owned_plan
        };
        let row = wrapped_row_for_position(plan, cursor.line, display_col);
        screen_line = row
            .map(|r| r.row)
            .or_else(|| plan.first_row.get(cursor.line).copied())
            .unwrap_or(cursor.line);
        let indent = row.map_or(0, |r| r.indent_width) as isize;
        let row_offset = row.map_or(0, |r| r.offset) as isize;
        content_col = indent + display_col as isize - row_offset;
    }
    let content_height = view.height - 1;
    let r = screen_line.checked_sub(view.top)?;
    if r >= content_height || content_col < 0 || (content_col as usize) >= widths.content_width {
        return None;
    }
    Some(ScreenPos {
        row: r + 1,
        col: widths.gutter_width + widths.guide_width + (content_col as usize) + 1,
    })
}

fn margin_annotation(marker: Option<MarginMarker>, width: usize) -> String {
    let Some(m) = marker else {
        return String::new();
    };
    let text = match m {
        MarginMarker::ExpandUp => "◥",
        MarginMarker::ExpandDown => "◢",
        MarginMarker::DiffMetadata | MarginMarker::DiffEnd => "█",
    };
    clip_annotation(text, width)
}

fn clip_annotation(text: &str, width: usize) -> String {
    let capacity = width.saturating_sub(1);
    if capacity == 0 {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    chars[chars.len().saturating_sub(capacity)..].iter().collect()
}

fn clip_connector_annotation(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    chars[chars.len().saturating_sub(width)..].iter().collect()
}

fn clip_suffix_cells(cells: &[SuffixCell], width: usize) -> Vec<SuffixCell> {
    let capacity = width.saturating_sub(1);
    if capacity == 0 {
        Vec::new()
    } else {
        cells[cells.len().saturating_sub(capacity)..].to_vec()
    }
}

fn matches_on_line<'a>(view: &'a ViewState, line: usize) -> Option<LineMatches<'a>> {
    let matches = view.matches.as_ref().map(|m| m.as_slice())?;
    if matches.is_empty() {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = matches.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if matches[mid].line < line {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let from = lo;
    if matches.get(from).map(|m| m.line) != Some(line) {
        return None;
    }
    hi = matches.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if matches[mid].line <= line {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let to = lo;
    let current_index =
        (view.current_match >= from && view.current_match < to).then_some(view.current_match);
    let block_prefix_max_end = if to - from > MATCH_BLOCK_SIZE {
        match_block_prefix(matches, from, to)
    } else {
        Vec::new()
    };
    Some(LineMatches {
        matches,
        from,
        to,
        current_index,
        block_prefix_max_end,
    })
}

fn match_block_prefix(matches: &[Match], from: usize, to: usize) -> Vec<usize> {
    let slice = &matches[from..to];
    let blocks = slice.len().div_ceil(MATCH_BLOCK_SIZE);
    let mut prefix = vec![0usize; blocks];
    let mut max_end = 0usize;
    for (relative, m) in slice.iter().enumerate() {
        max_end = max_end.max(m.end);
        if relative % MATCH_BLOCK_SIZE == MATCH_BLOCK_SIZE - 1 || relative + 1 == slice.len() {
            prefix[relative / MATCH_BLOCK_SIZE] = max_end;
        }
    }
    prefix
}

pub fn render_frame(doc: &Document, view: &ViewState) -> Vec<String> {
    if view.height == 0 {
        return Vec::new();
    }
    let mut rows = Vec::with_capacity(view.height);
    let content_height = view.height - 1;
    let LayoutWidths {
        gutter_width: gw,
        guide_width,
        content_width,
        blame_width,
    } = layout(doc, view);

    let line_count = view.display_line_count(doc);
    let annotations: HashMap<usize, DiffAnnotationKind> = view
        .diff_annotations
        .iter()
        .map(|a| (a.line, a.kind))
        .collect();
    let totals_cells = view
        .diff_totals
        .map(diff_totals_cells)
        .unwrap_or_default();
    let metadata_label_line = if view.wrap_mode.is_active() {
        labeled_diff_metadata_line_with(
            |idx| view.display_line(doc, idx),
            view.display_mode,
            content_width,
            &view.diff_annotations,
            totals_cells.len(),
        )
    } else {
        view.diff_annotations
            .iter()
            .find(|a| a.kind == DiffAnnotationKind::DiffMetadata)
            .map(|a| a.line)
    };

    let mut decorations: HashMap<usize, WrapDecoration> = HashMap::new();
    for (&line, &kind) in &annotations {
        decorations.insert(
            line,
            diff_annotation_decoration(
                kind,
                content_width,
                kind != DiffAnnotationKind::DiffMetadata || Some(line) == metadata_label_line,
            ),
        );
    }
    if !totals_cells.is_empty() {
        let existing = decorations.get(&0).copied();
        decorations.insert(
            0,
            diff_totals_decoration(totals_cells.len(), content_width, existing),
        );
    }

    let owned_plan: Option<WrapPlan>;
    let wrap_plan: Option<&WrapPlan> = if let Some(active_mode) = view.wrap_mode.active() {
        if let Some(ref existing) = view.wrap_plan {
            Some(existing.as_ref())
        } else {
            owned_plan = Some(build_wrap_plan_from(
                line_count,
                |idx| view.display_line(doc, idx).expect("display line in bounds"),
                view.display_mode,
                content_width,
                &decorations,
                active_mode,
            ));
            owned_plan.as_ref()
        }
    } else {
        None
    };

    let document_row_count = wrap_plan.map_or(line_count, |p| p.row_count);
    let has_trailing_empty_line = view.is_diff
        && line_count > 0
        && view
            .display_line(doc, line_count - 1)
            .is_some_and(|l| l.text.is_empty());
    let diff_end_row = diff_content_row_count(document_row_count, has_trailing_empty_line);
    let drop_lines = if has_trailing_empty_line { 2 } else { 1 };
    let last_diff_line = line_count.checked_sub(drop_lines);
    let final_triangle_row = last_diff_line.and_then(|line| {
        (annotations.get(&line) == Some(&DiffAnnotationKind::ExpandDown)).then(|| {
            wrap_plan
                .and_then(|p| p.first_row.get(line).copied())
                .unwrap_or(line)
        })
    });
    let has_diff_end_connector = view.is_diff && view.expand_margin && final_triangle_row.is_some();
    let label_diff_end = final_triangle_row.is_some_and(|row| row + 1 == diff_end_row);
    let diff_end_suffix = |w: usize| {
        clip_connector_annotation(if label_diff_end { "^L█" } else { "█" }, w)
    };

    let mut end_mark_start = diff_end_row + usize::from(has_diff_end_connector);
    let available_end_rows =
        content_height as isize - end_mark_start.saturating_sub(view.top) as isize;
    let show_end_mark = view.is_diff && view.cursor.is_none();
    let end_width = view.width.saturating_sub(blame_width).max(1);
    let mut end_rows: &[&str] = if show_end_mark {
        end_mark_rows(end_width, available_end_rows)
    } else {
        &[]
    };
    if show_end_mark
        && has_diff_end_connector
        && available_end_rows <= 0
        && diff_end_row >= view.top
        && diff_end_row < view.top + content_height
    {
        end_mark_start = diff_end_row;
        end_rows = &END_MARK_NARROW;
    }

    let mut displayed_line: Option<usize> = None;
    let mut displayed_cells: Option<Vec<DisplayCell>> = None;
    let mut displayed_selection: Option<SelectionSpan> = None;
    let mut displayed_matches: Option<LineMatches<'_>> = None;
    let mut blame_start_line: Option<usize> = None;

    for r in 0..content_height {
        let row_idx = view.top + r;
        let end_mark = row_idx
            .checked_sub(end_mark_start)
            .and_then(|idx| end_rows.get(idx).copied());
        if let Some(mark) = end_mark {
            let suffix_str = if has_diff_end_connector && row_idx == diff_end_row {
                diff_end_suffix(end_width)
            } else {
                String::new()
            };
            let suffix = plain_suffix(&suffix_str);
            let mut row = compose_content(
                None,
                view,
                0,
                end_width,
                end_width,
                end_width,
                0,
                false,
                None,
                None,
                None,
                Some(mark),
                &suffix,
            );
            row.push_str(&blame_cell(None, 0, false, blame_width, view.color));
            rows.push(row);
            continue;
        }

        let wrapped_row: Option<WrappedRow> = wrap_plan.and_then(|p| wrapped_row_at(p, row_idx));
        let line_idx = wrapped_row.map_or(row_idx, |wr| wr.line);
        let first_of_line = match (wrap_plan, wrapped_row) {
            (Some(plan), Some(wr)) => plan.first_row.get(wr.line).copied() == Some(row_idx),
            _ => true,
        };

        if line_idx < line_count && displayed_line != Some(line_idx) {
            displayed_line = Some(line_idx);
            let line = view.display_line(doc, line_idx);
            displayed_cells = line.map(|l| display_line(l, view.display_mode));
            displayed_selection = selection_span(view, line_idx, line);
            displayed_matches = if view.color {
                matches_on_line(view, line_idx)
            } else {
                None
            };
        } else if line_idx >= line_count {
            displayed_cells = None;
            displayed_selection = None;
            displayed_matches = None;
        }

        let starts_on_screen = first_of_line || r == 0;
        let same_commit_as_prev = line_idx > 0
            && blame_start_line == Some(line_idx - 1)
            && blame_commit_at(view.blame.as_ref(), line_idx - 1)
                == blame_commit_at(view.blame.as_ref(), line_idx);
        let labels_blame = starts_on_screen && !same_commit_as_prev;
        if starts_on_screen {
            blame_start_line = Some(line_idx);
        }

        let annotation = annotations.get(&line_idx).copied();
        let labels_wrapped_expansion = annotation == Some(DiffAnnotationKind::ExpandDown)
            && wrapped_row.is_some()
            && wrap_plan
                .and_then(|p| p.first_row.get(line_idx).copied())
                .is_some_and(|fr| row_idx == fr + 1);
        let reserved_totals = if row_idx == 0 { totals_cells.len() } else { 0 };
        let margin_marker: Option<MarginMarker> = if first_of_line && let Some(ann) = annotation {
            Some(match ann {
                DiffAnnotationKind::ExpandUp => MarginMarker::ExpandUp,
                DiffAnnotationKind::ExpandDown => MarginMarker::ExpandDown,
                DiffAnnotationKind::DiffMetadata => MarginMarker::DiffMetadata,
            })
        } else if wrapped_row.is_some_and(|wr| wr.suffix_width > reserved_totals) {
            Some(MarginMarker::DiffMetadata)
        } else if has_diff_end_connector && row_idx == diff_end_row {
            Some(MarginMarker::DiffEnd)
        } else {
            None
        };

        let shows_expand_label = (first_of_line
            && annotation == Some(DiffAnnotationKind::DiffMetadata)
            && Some(line_idx) == metadata_label_line)
            || labels_wrapped_expansion;
        let annotation_suffix = if shows_expand_label {
            clip_annotation("^L█", content_width)
        } else if has_diff_end_connector && row_idx == diff_end_row {
            diff_end_suffix(content_width)
        } else {
            margin_annotation(margin_marker, content_width)
        };

        let suffix = if reserved_totals > 0 {
            let mut combined = Vec::with_capacity(totals_cells.len() + annotation_suffix.len());
            combined.extend_from_slice(&totals_cells);
            combined.extend(plain_suffix(&annotation_suffix));
            clip_suffix_cells(&combined, content_width)
        } else {
            plain_suffix(&annotation_suffix)
        };

        let source_width = wrapped_row
            .map(|wr| wr.source_width)
            .unwrap_or_else(|| content_width.saturating_sub(suffix.len()).max(1));

        let mut row = render_content_row(
            doc,
            view,
            line_idx,
            wrapped_row.map_or(view.left, |wr| wr.offset),
            source_width,
            wrapped_row.map_or(usize::MAX, |wr| wr.source_end),
            wrapped_row.map_or(0, |wr| wr.indent_width),
            wrapped_row.is_some_and(|wr| wr.wrap_marker),
            displayed_cells.as_deref(),
            displayed_selection,
            displayed_matches.as_ref(),
            first_of_line,
            gw,
            guide_width,
            content_width,
            wrap_plan,
            &suffix,
        );
        row.push_str(&blame_cell(
            view.blame.as_ref(),
            line_idx,
            labels_blame,
            blame_width,
            view.color,
        ));
        rows.push(row);
    }

    rows.push(render_status(doc, view, wrap_plan));

    if let Some(ref notice) = view.notice
        && !notice.is_empty()
    {
        let start = content_height.saturating_sub(notice.len());
        let mut i = 0usize;
        while start + i < content_height {
            let text = notice.get(i).map_or("", String::as_str);
            rows[start + i] = paint_if(&pad_to(text, view.width), ui::NOTICE_BAR, view.color);
            i += 1;
        }
    }

    if let Some(ref overlay) = view.overlay {
        apply_overlay(&mut rows, view, overlay);
    }
    if let Some(ref dialog) = view.dialog {
        apply_dialog(&mut rows, view, dialog);
    }
    rows
}

fn blame_commit_at(blame: Option<&BlameView>, line_idx: usize) -> Option<&str> {
    let b = blame?;
    let idx = line_idx.checked_sub(b.offset)?;
    b.lines
        .get(idx)?
        .as_ref()
        .map(|l| l.commit.as_str())
}

#[allow(clippy::too_many_arguments)]
fn render_content_row(
    doc: &Document,
    view: &ViewState,
    line_idx: usize,
    offset: usize,
    source_width: usize,
    source_end: usize,
    indent_width: usize,
    wrap_marker: bool,
    display: Option<&[DisplayCell]>,
    selection: Option<SelectionSpan>,
    matches: Option<&LineMatches<'_>>,
    first_of_line: bool,
    gutter_width: usize,
    guide_width: usize,
    content_width: usize,
    wrap_plan: Option<&WrapPlan>,
    suffix: &[SuffixCell],
) -> String {
    let line = view.display_line(doc, line_idx);
    let in_sel_range = view
        .selected
        .as_ref()
        .is_some_and(|sel| line_idx >= sel.start_line && line_idx <= sel.end_line);

    let gutter = if gutter_width > 0 {
        let num = if !first_of_line {
            None
        } else if let Some(ref nums) = view.line_numbers {
            line_idx
                .checked_sub(view.line_numbers_offset)
                .and_then(|k| nums.get(k))
                .copied()
                .flatten()
        } else if line.is_some() {
            Some(line_idx + 1)
        } else {
            None
        };
        let label = num.map_or_else(String::new, |n| n.to_string());
        let style = if in_sel_range {
            ui::LINE_NUMBER_CURRENT
        } else {
            ui::LINE_NUMBER
        };
        let padded = format!("{:>width$} ", label, width = gutter_width - 1);
        paint_if(&padded, style, view.color)
    } else {
        String::new()
    };

    let guide = if guide_width > 0
        && let Some(ref selected) = view.selected
    {
        let ch = if let Some(plan) = wrap_plan {
            wrapped_guide_char(selected, line_idx, line, offset, plan, selection, display)
        } else {
            guide_char(selected, line_idx)
        };
        paint_if(ch, ui::GUIDE, view.color)
    } else {
        String::new()
    };

    let content = compose_content(
        line,
        view,
        offset,
        content_width,
        source_width,
        source_end,
        indent_width,
        wrap_marker,
        selection,
        display,
        matches,
        None,
        suffix,
    );
    let mut out = String::with_capacity(gutter.len() + guide.len() + content.len());
    out.push_str(&gutter);
    out.push_str(&guide);
    out.push_str(&content);
    out
}

fn blame_cell(
    blame: Option<&BlameView>,
    line_idx: usize,
    labeled: bool,
    width: usize,
    color: bool,
) -> String {
    if width == 0 {
        return String::new();
    }
    let line = blame
        .and_then(|b| line_idx.checked_sub(b.offset).and_then(|k| b.lines.get(k)))
        .and_then(Option::as_ref);
    let label = match (blame, line) {
        (Some(b), Some(l)) if labeled => {
            truncate(&show_controls(&blame_label(l, b.now)), width - 1, true)
        }
        _ => String::new(),
    };
    let text = label.trim_start();
    let linked = if color
        && !text.is_empty()
        && let Some(url) = line.and_then(|l| l.url.as_deref())
    {
        let pad_len = label.chars().count() - text.chars().count();
        format!("{}{}", " ".repeat(pad_len), term::hyperlink(url, text))
    } else {
        label
    };
    let cell_text = format!(" {}", pad_to(&linked, width - 1));
    paint_if(&cell_text, ui::LINE_NUMBER, color)
}

fn guide_char(selected: &StructureNode, line_idx: usize) -> &'static str {
    if line_idx < selected.start_line || line_idx > selected.end_line {
        " "
    } else if selected.start_line == selected.end_line {
        "▶"
    } else if line_idx == selected.start_line {
        "╭"
    } else if line_idx == selected.end_line {
        "╰"
    } else {
        "│"
    }
}

fn wrapped_guide_char(
    selected: &StructureNode,
    line_idx: usize,
    line: Option<&Line>,
    offset: usize,
    plan: &WrapPlan,
    span: Option<SelectionSpan>,
    display: Option<&[DisplayCell]>,
) -> &'static str {
    if line_idx < selected.start_line || line_idx > selected.end_line || line.is_none() {
        return " ";
    }
    let (first_bound, last_bound) =
        selection_row_bounds(span, display.unwrap_or(&[]), plan, line_idx);
    if offset < first_bound || offset > last_bound {
        return " ";
    }
    let first = line_idx == selected.start_line && offset == first_bound;
    let last = line_idx == selected.end_line && offset == last_bound;
    if first && last {
        "▶"
    } else if first {
        "╭"
    } else if last {
        "╰"
    } else {
        "│"
    }
}

fn selection_row_bounds(
    span: Option<SelectionSpan>,
    display: &[DisplayCell],
    plan: &WrapPlan,
    line: usize,
) -> (usize, usize) {
    if display.is_empty() {
        return (0, 0);
    }
    let lo = span.map_or(0, |s| display_index_at_or_after(display, s.lo));
    let hi = span.map_or(display.len(), |s| display_index_at_or_after(display, s.hi));
    let first_cell = lo.min(display.len() - 1);
    let last_cell = first_cell.max(hi.saturating_sub(1));
    (
        wrapped_row_for_position(plan, line, first_cell).map_or(0, |r| r.offset),
        wrapped_row_for_position(plan, line, last_cell).map_or(0, |r| r.offset),
    )
}

fn display_index_at_or_after(display: &[DisplayCell], source_col: usize) -> usize {
    let mut lo = 0usize;
    let mut hi = display.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if display[mid].col < source_col {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn selection_span(
    view: &ViewState,
    line_idx: usize,
    line: Option<&Line>,
) -> Option<SelectionSpan> {
    let sel = view.selected.as_ref()?;
    if line_idx < sel.start_line || line_idx > sel.end_line {
        return None;
    }
    let text = line.map_or("", |l| l.text.as_str());
    let line_len = cp_len(text);
    let mut lo = if line_idx == sel.start_line {
        sel.start_col
    } else {
        0
    }
    .min(line_len);
    let mut hi = if line_idx == sel.end_line {
        sel.end_col
    } else {
        line_len
    }
    .min(line_len);
    if lo > 0 && code_point_range_is_whitespace(text, 0, lo) {
        lo = 0;
    }
    if hi < line_len && code_point_range_is_whitespace(text, hi, line_len) {
        hi = line_len;
    }
    if hi <= lo {
        return None;
    }
    let bg_rgb = match sel.kind {
        StructureKind::Schema => ui::SCHEMA_REGION_BG,
        StructureKind::Closure => ui::CLOSURE_REGION_BG,
        _ => ui::SELECTION_BG,
    };
    Some(SelectionSpan {
        lo,
        hi,
        bg: Style {
            bg: Some(bg_rgb),
            ..Style::default()
        },
    })
}

fn code_point_range_is_whitespace(text: &str, from: usize, to: usize) -> bool {
    for (col, cp) in text.chars().enumerate() {
        if col >= to {
            break;
        }
        if col >= from && !(cp.is_whitespace() || cp == '\u{feff}') {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn compose_content(
    line: Option<&Line>,
    view: &ViewState,
    offset: usize,
    width: usize,
    source_width: usize,
    source_end: usize,
    indent_width: usize,
    show_wrap_marker: bool,
    sel: Option<SelectionSpan>,
    display: Option<&[DisplayCell]>,
    line_matches: Option<&LineMatches<'_>>,
    end_mark: Option<&str>,
    suffix: &[SuffixCell],
) -> String {
    let color = view.color;
    let row_bg = if color {
        let bg_rgb = line
            .and_then(|l| l.bg)
            .map_or(ui::EDITOR_BG, line_bg);
        Style {
            bg: Some(bg_rgb),
            ..Style::default()
        }
    } else {
        Style::default()
    };

    let mut cells = vec![
        Cell {
            ch: " ".to_owned(),
            style: row_bg,
            link: None,
        };
        width
    ];

    let over_marker = show_wrap_marker
        && display.is_some_and(|d| d.len().min(source_end) > offset + source_width);

    if let (Some(_), Some(disp)) = (line, display) {
        let style_cell = |dc: &DisplayCell| -> Style {
            if !color {
                return Style::default();
            }
            if let Some(lm) = line_matches {
                for col in dc.col..dc.source_end {
                    if let Some(hit) = match_style(lm, col) {
                        return hit;
                    }
                }
            }
            let base = merge_bg(dc.ansi.unwrap_or(dc.syntax), row_bg);
            match sel {
                Some(s) if dc.source_end > s.lo && dc.col < s.hi => merge_bg(base, s.bg),
                _ => base,
            }
        };
        let end = disp
            .len()
            .min(source_end)
            .min(offset + source_width + usize::from(over_marker));
        place_display_cells(&mut cells, indent_width, disp, offset, end, style_cell);
    }

    if show_wrap_marker && !over_marker && indent_width + source_width < cells.len() {
        cells[indent_width + source_width] = Cell {
            ch: "\\".to_owned(),
            style: if color {
                merge_bg(ui::WRAP_MARKER, row_bg)
            } else {
                Style::default()
            },
            link: None,
        };
    }

    if let Some(mark) = end_mark {
        let ornament: Vec<char> = mark.chars().collect();
        let ornament_len = ornament.len() as isize;
        let centered_start = (width as isize - ornament_len).div_euclid(2);
        let suffix_start = cells.len() as isize - suffix.len() as isize;
        let start = if centered_start + ornament_len <= suffix_start {
            centered_start
        } else {
            (suffix_start - ornament_len).div_euclid(2)
        };
        if start >= 0 {
            let mark_style = if color {
                merge_bg(ui::END_MARK, row_bg)
            } else {
                Style::default()
            };
            for (i, ch) in ornament.into_iter().enumerate() {
                let idx = start as usize + i;
                if idx < cells.len() {
                    cells[idx] = Cell {
                        ch: ch.to_string(),
                        style: mark_style,
                        link: None,
                    };
                }
            }
        }
    }

    if !suffix.is_empty() {
        let start = cells.len().saturating_sub(suffix.len());
        for (i, s) in suffix.iter().enumerate() {
            if start + i < cells.len() {
                cells[start + i] = Cell {
                    ch: s.ch.to_string(),
                    style: if color {
                        merge_bg(s.style.unwrap_or(ui::WRAP_MARKER), row_bg)
                    } else {
                        Style::default()
                    },
                    link: None,
                };
            }
        }
    }

    cells_to_ansi(&cells, color)
}

fn place_display_cells(
    cells: &mut [Cell],
    at: usize,
    display: &[DisplayCell],
    from: usize,
    to: usize,
    style: impl Fn(&DisplayCell) -> Style,
) {
    let end_limit = to.min(display.len());
    for d in from..end_limit {
        let mut first = d;
        while first > from && display[first].ch.is_empty() {
            first -= 1;
        }
        let mut end = d + 1;
        while display.get(end).is_some_and(|c| c.ch.is_empty()) {
            end += 1;
        }
        let cut = display[first].ch.is_empty() || end > end_limit;
        let dst = at + d - from;
        if dst < cells.len() {
            cells[dst] = Cell {
                ch: if cut {
                    " ".to_owned()
                } else {
                    display[d].ch.clone()
                },
                style: style(&display[d]),
                link: None,
            };
        }
    }
}

fn match_style(line: &LineMatches<'_>, col: usize) -> Option<Style> {
    if let Some(curr_idx) = line.current_index {
        let current = &line.matches[curr_idx];
        if col >= current.start && col < current.end {
            return Some(ui::SEARCH_CURRENT);
        }
    }
    let mut lo = line.from;
    let mut hi = line.to;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if line.matches[mid].start <= col {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo <= line.from {
        return None;
    }
    let candidate = lo - 1;
    let relative = candidate - line.from;
    let block = relative / MATCH_BLOCK_SIZE;
    let block_start = line.from + block * MATCH_BLOCK_SIZE;
    for i in (block_start..=candidate).rev() {
        if col < line.matches[i].end {
            return Some(ui::SEARCH_MATCH);
        }
    }
    if block == 0 {
        return None;
    }
    (line.block_prefix_max_end[block - 1] > col).then_some(ui::SEARCH_MATCH)
}

fn render_status(doc: &Document, view: &ViewState, wrap_plan: Option<&WrapPlan>) -> String {
    if let Some(ref input_line) = view.input_line {
        let padded = pad_to(input_line, view.width);
        return if view.color {
            paint(&padded, ui::STATUS_BAR)
        } else {
            padded
        };
    }

    let line_count = view.display_line_count(doc);
    let has_trailing_empty_diff_row = view.is_diff
        && view.cursor.is_none()
        && line_count > 0
        && view
            .display_line(doc, line_count - 1)
            .is_some_and(|l| l.text.is_empty());
    let total = diff_content_row_count(line_count, has_trailing_empty_diff_row);
    let row_count = diff_content_row_count(
        wrap_plan.map_or(line_count, |p| p.row_count),
        has_trailing_empty_diff_row,
    );
    let last_row = row_count
        .saturating_sub(1)
        .min(view.top + view.height.saturating_sub(2));
    let first = if total == 0 {
        0
    } else if let Some(plan) = wrap_plan {
        wrapped_row_at(plan, view.top).map_or(0, |r| r.line) + 1
    } else {
        total.min(view.top + 1)
    };
    let last = if total == 0 {
        0
    } else if let Some(plan) = wrap_plan {
        wrapped_row_at(plan, last_row).map_or(0, |r| r.line) + 1
    } else {
        total.min(last_row + 1)
    };
    let pct = if row_count <= 1 {
        100
    } else {
        (((view.top as f64) / ((row_count - 1) as f64)) * 100.0).round() as usize
    };
    let end_top = if view.cursor.is_some() || !view.is_diff {
        max_top(row_count, view.height)
    } else {
        max_pager_top(row_count, view.height)
    };
    let at_end = view.top >= end_top;

    let mut owned_hints: Option<Vec<KeyHint>> = None;
    let mut text = String::new();
    if let Some(ref dialog) = view.dialog {
        owned_hints = Some(
            dialog
                .buttons
                .iter()
                .map(|b| KeyHint {
                    key: b.hotkey.to_uppercase(),
                    label: b.label.clone(),
                })
                .collect(),
        );
    } else if !view.message.is_empty() {
        text = show_controls(&view.message);
    } else if let Some(ref edit_hint) = view.edit_hint {
        owned_hints = Some(edit_hint.clone());
    } else if let Some(ref selected) = view.selected {
        text = format!(
            "{} {}",
            kind_glyph(selected.kind),
            show_controls(&selected.label)
        );
    } else {
        owned_hints = Some(browse_hints(view));
    }
    let hints = owned_hints.as_deref();

    let pos_base = line_info(first, last, total, pct, at_end);
    let pos = match view.matches.as_ref().map(|m| m.as_slice()) {
        Some(m) if !m.is_empty() => {
            format!("match {}/{}  {pos_base}", view.current_match + 1, m.len())
        }
        _ => pos_base,
    };

    let file_max = 8isize.max((view.width / 2) as isize - visible_width(&pos) as isize - 2) as usize;
    let file = match view.current_file.as_deref() {
        Some(cf) if !cf.is_empty() => truncate(&show_controls(cf), file_max, false),
        _ => String::new(),
    };
    let place_plain = if file.is_empty() {
        pos.clone()
    } else {
        format!("{file}  {pos}")
    };

    let left_budget = view.width.saturating_sub(visible_width(&place_plain) + 2);
    let first_hints = hints.map_or(0, |h| visible_width(&hints_plain(&h[..h.len().min(2)])));
    let gauge_room = HIGHLIGHT_GAUGE_WIDTH + 4;
    let hint_budget = if view.highlighting.is_none() || hints.is_none() {
        left_budget
    } else {
        [gauge_room + HIGHLIGHT_LABEL.len(), gauge_room, 0]
            .into_iter()
            .find_map(|room| {
                let budget = left_budget as isize - room as isize;
                (budget >= first_hints as isize).then_some(budget as usize)
            })
            .unwrap_or(left_budget)
    };
    let left_hints = hints.map(|h| fit_hints(h, hint_budget));
    let left_plain = match left_hints {
        Some(lh) => hints_plain(lh),
        None => truncate(&text, left_budget, true),
    };
    let left_w = visible_width(&left_plain);

    let progress_room =
        view.width as isize - left_w as isize - visible_width(&place_plain) as isize - 4;
    let progress = view
        .highlighting
        .and_then(|hl| highlighting_progress(hl, progress_room));
    let right_plain = match progress.as_ref() {
        Some(p) => format!(
            "{} {}{}{}  {place_plain}",
            p.spinner, p.label, p.filled, p.empty
        ),
        None => place_plain,
    };
    let right_w = visible_width(&right_plain);

    if !view.color {
        return pad_to(&format!("{left_plain}  {right_plain}"), view.width);
    }

    let left_ansi = match left_hints {
        Some(lh) => hints_ansi(lh),
        None => link_addresses(&text, &left_plain, |part| paint(part, ui::STATUS_BAR)),
    };
    let mut right_ansi = String::new();
    if let Some(p) = progress {
        right_ansi.push_str(&paint(&format!("{} ", p.spinner), ui::STATUS_BUSY));
        right_ansi.push_str(&paint(p.label, ui::STATUS_BAR));
        right_ansi.push_str(&paint(&p.filled, ui::STATUS_BUSY));
        right_ansi.push_str(&paint(&p.empty, ui::STATUS_DIM));
        right_ansi.push_str(&paint("  ", ui::STATUS_BAR));
    }
    if !file.is_empty() {
        right_ansi.push_str(&paint(&file, ui::STATUS_FILE));
        right_ansi.push_str(&paint("  ", ui::STATUS_BAR));
    }
    right_ansi.push_str(&paint(&pos, ui::STATUS_BAR));

    let space = 1isize.max(view.width as isize - left_w as isize - right_w as isize) as usize;
    let mut line = String::with_capacity(left_ansi.len() + space + right_ansi.len() + 32);
    line.push_str(&left_ansi);
    line.push_str(&paint(&" ".repeat(space), ui::STATUS_BAR));
    line.push_str(&right_ansi);
    let pad = view.width as isize - (left_w + space + right_w) as isize;
    if pad > 0 {
        line.push_str(&paint(&" ".repeat(pad as usize), ui::STATUS_BAR));
    }
    line
}

fn highlighting_progress(highlighting: HighlightProgress, room: isize) -> Option<HighlightGauge> {
    let width = (2 + HIGHLIGHT_GAUGE_WIDTH) as isize;
    if room < width {
        return None;
    }
    let filled = HIGHLIGHT_GAUGE_WIDTH.min(
        (highlighting.fraction * HIGHLIGHT_GAUGE_WIDTH as f64)
            .floor()
            .max(0.0) as usize,
    );
    let label = if room >= width + HIGHLIGHT_LABEL.len() as isize {
        HIGHLIGHT_LABEL
    } else {
        ""
    };
    Some(HighlightGauge {
        spinner: SPINNER[highlighting.frame % SPINNER.len()],
        label,
        filled: "█".repeat(filled),
        empty: "░".repeat(HIGHLIGHT_GAUGE_WIDTH - filled),
    })
}

fn link_addresses(text: &str, shown: &str, paint_text: impl Fn(&str) -> String) -> String {
    let kept = if shown == text {
        text.len()
    } else {
        shown.len() - '…'.len_utf8()
    };
    let mut out = String::new();
    let mut at = 0usize;
    for (start, end_match) in web_addresses(text) {
        if start >= kept {
            break;
        }
        let end = end_match.min(kept);
        let url = &text[start..end_match];
        out.push_str(&paint_text(&shown[at..start]));
        out.push_str(&term::hyperlink(url, &paint_text(&shown[start..end])));
        at = end;
    }
    out.push_str(&paint_text(&shown[at..]));
    out
}

fn fit_hints(hints: &[KeyHint], budget: usize) -> &[KeyHint] {
    let mut count = 0usize;
    while count < hints.len() {
        if visible_width(&hints_plain(&hints[..=count])) > budget {
            break;
        }
        count += 1;
    }
    &hints[..count]
}

fn browse_hints(view: &ViewState) -> Vec<KeyHint> {
    let hint = |key: &str, label: &str| KeyHint {
        key: key.to_owned(),
        label: label.to_owned(),
    };
    let mut hints = vec![
        hint("?", "Help"),
        hint("Q", "Quit"),
        hint("/", "Search"),
        hint("WASD", "Tree"),
    ];
    if view.can_expand {
        hints.push(hint("^L", "Expand"));
    }
    if view.can_render {
        let label = match view.view_mode {
            ViewMode::Rendered => "Source",
            ViewMode::Source => "Rendered",
        };
        hints.push(hint("V", label));
    }
    if view.can_edit {
        hints.push(hint("e", "Edit"));
    }
    if view.has_non_printables {
        hints.push(hint("c", "Chars"));
    }
    let wrap_label = match view.wrap_mode {
        WrapMode::Off => "Hard wrap",
        WrapMode::Hard => "Word wrap",
        WrapMode::Word => "Unwrap",
    };
    hints.push(hint("\\", wrap_label));
    hints.push(hint("#", "Lines"));
    hints
}

fn hints_plain(hints: &[KeyHint]) -> String {
    let mut out = String::new();
    for (i, h) in hints.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        out.push_str(&h.key);
        out.push(' ');
        out.push_str(&h.label);
    }
    out
}

fn hints_ansi(hints: &[KeyHint]) -> String {
    let mut out = String::new();
    for (i, h) in hints.iter().enumerate() {
        out.push_str(&paint(&h.key, ui::STATUS_KEY));
        let suffix = if i + 1 < hints.len() { "  " } else { "" };
        out.push_str(&paint(&format!(" {}{suffix}", h.label), ui::STATUS_BAR));
    }
    out
}

fn line_info(first: usize, last: usize, total: usize, pct: usize, at_end: bool) -> String {
    if at_end {
        format!("{first}-{last}/{total}  END")
    } else {
        format!("{first}-{last}/{total}  {pct}%")
    }
}

pub fn overlay_box(width: usize, height: usize) -> OverlayBox {
    let box_w = width
        .saturating_sub(4)
        .min(40.max(((width as f64) * 0.8).floor() as usize));
    let box_h = height
        .saturating_sub(4)
        .min(6.max(((height as f64) * 0.7).floor() as usize));
    OverlayBox {
        x: (width - box_w) / 2,
        y: (height - box_h) / 2,
        box_w,
        box_h,
        inner_w: box_w.saturating_sub(2),
        inner_h: box_h.saturating_sub(2),
    }
}

pub fn overlay_line_at(
    width: usize,
    height: usize,
    scroll: usize,
    x: isize,
    y: isize,
) -> Option<usize> {
    let b = overlay_box(width, height);
    let row = y - b.y as isize - 1;
    let col = x - b.x as isize - 1;
    if row < 0 || row >= b.inner_h as isize || col < 0 || col >= b.inner_w as isize {
        return None;
    }
    Some(scroll + row as usize)
}

fn apply_overlay(rows: &mut [String], view: &ViewState, overlay: &OverlayState) {
    let OverlayBox {
        x,
        y,
        box_w,
        box_h,
        inner_w,
        inner_h,
    } = overlay_box(view.width, view.height);
    if box_w < 2 || box_h < 2 {
        return;
    }

    let source = overlay.source_view;
    let panel_bg = if source {
        ui::EDITOR_BG
    } else {
        ui::OVERLAY_BG
    };
    let styler = if source {
        span_style
    } else {
        overlay_span_style
    };
    let border = if view.color {
        let base_border = if source {
            ui::OVERLAY_SOURCE_BORDER
        } else {
            ui::OVERLAY_BORDER
        };
        Style {
            bg: Some(panel_bg),
            ..base_border
        }
    } else {
        Style::default()
    };
    let bg = Style {
        bg: Some(panel_bg),
        ..Style::default()
    };
    let sel_bg = Style {
        bg: Some(ui::OVERLAY_HIGHLIGHT_BG),
        ..Style::default()
    };

    let top = format!(
        "╔{}╗",
        trunc_center(&format!(" {} ", overlay.title), box_w - 2, "═")
    );
    let bottom = format!(
        "╚{}╝",
        trunc_center(&format!(" {} ", overlay.footer), box_w - 2, "═")
    );
    rows[y] = overlay_row(&rows[y], x, &paint_if(&top, border, view.color));
    rows[y + box_h - 1] = overlay_row(
        &rows[y + box_h - 1],
        x,
        &paint_if(&bottom, border, view.color),
    );

    let side = paint_if("║", border, view.color);
    for i in 0..inner_h {
        let line_idx = overlay.scroll + i;
        let src_line = line_idx
            .checked_sub(overlay.lines_offset)
            .and_then(|k| overlay.lines.get(k));
        let row_bg = if overlay.selected_line == Some(line_idx) {
            sel_bg
        } else {
            bg
        };
        let mut cells = vec![
            Cell {
                ch: " ".to_owned(),
                style: row_bg,
                link: None,
            };
            inner_w
        ];
        if let Some(src) = src_line {
            let display = display_line_with(src, view.display_mode, styler);
            place_display_cells(
                &mut cells,
                1,
                &display,
                0,
                display.len().min(inner_w.saturating_sub(2)),
                |dc| {
                    if view.color {
                        merge_bg(dc.ansi.unwrap_or(dc.syntax), row_bg)
                    } else {
                        row_bg
                    }
                },
            );
        }
        let body = cells_to_ansi(&cells, view.color);
        let row_text = format!("{side}{body}{side}");
        rows[y + 1 + i] = overlay_row(&rows[y + 1 + i], x, &row_text);
    }

    if view.color {
        cast_shadow(rows, view.width, x, y, box_w, box_h);
    }
}

fn cast_shadow(
    rows: &mut [String],
    view_width: usize,
    x: usize,
    y: usize,
    box_w: usize,
    box_h: usize,
) {
    for r in (y + 1)..=(y + box_h) {
        darken_span(rows, view_width, r, (x + box_w) as isize, 2);
    }
    darken_span(rows, view_width, y + box_h, (x + 2) as isize, box_w as isize);
}

fn darken_span(rows: &mut [String], view_width: usize, r: usize, from: isize, count: isize) {
    if r >= rows.len() || from < 0 {
        return;
    }
    let from_u = from as usize;
    let n = count.min(view_width as isize - from);
    if n <= 0 {
        return;
    }
    let n_u = n as usize;
    let shown = strip_ansi(&slice_visible(&rows[r], from_u, from_u + n_u));
    let pad = n_u.saturating_sub(columns(&shown));
    let chars = format!("{shown}{}", " ".repeat(pad));
    rows[r] = overlay_row(&rows[r], from_u, &paint(&chars, ui::OVERLAY_SHADOW));
}

fn face_text(button: &DialogButton) -> String {
    format!(" {} ", button.label)
}

fn face_width(button: &DialogButton) -> usize {
    shown_cells(&face_text(button)).len()
}

fn slot_width(button: &DialogButton) -> usize {
    face_width(button) + 1
}

fn buttons_width(buttons: &[DialogButton]) -> usize {
    if buttons.is_empty() {
        return 0;
    }
    buttons.iter().map(slot_width).sum::<usize>() + BUTTON_GAP * (buttons.len() - 1)
}

pub fn dialog_height(screen_height: usize, content_rows: usize) -> usize {
    (content_rows + 6).min(screen_height.saturating_sub(1))
}

pub fn dialog_box(width: usize, height: usize, dialog: &DialogState) -> DialogBox {
    let title_w = shown_cells(&dialog.title).len() + 4;
    let body_w = dialog.width.unwrap_or_else(|| {
        let body_max = dialog
            .body
            .iter()
            .map(|l| shown_cells(l).len())
            .max()
            .unwrap_or(0);
        let fields_max = dialog
            .fields
            .iter()
            .flat_map(field_texts)
            .map(|l| shown_cells(&l).len())
            .max()
            .unwrap_or(0);
        body_max.max(fields_max)
    });
    let btn_w = buttons_width(&dialog.buttons);
    let content_w = title_w.max(body_w).max(btn_w);
    let box_w = (content_w + 2 * DIALOG_HMARGIN + 2).min(width.saturating_sub(2));
    let box_h = dialog_height(height, content_rows(dialog));
    let key_reach = if dialog.security_key.is_some() {
        KEY_REACH as isize
    } else {
        0
    };
    let room = width as isize - box_w as isize - key_reach;
    let centered_x = (width as isize - box_w as isize).div_euclid(2);
    let x = 0isize.max(centered_x.min(room)) as usize;
    let y = 0isize.max((height as isize - box_h as isize).div_euclid(2)) as usize;
    DialogBox {
        x,
        y,
        box_w,
        box_h,
        inner_w: box_w.saturating_sub(2),
        inner_h: box_h.saturating_sub(2),
    }
}

fn title_bar(title: &str, width: usize) -> String {
    trunc_center(&format!(" {title} "), width, "═")
}

fn clip(chars: &[String], width: usize) -> Vec<String> {
    let mut out: Vec<String> = chars[..width.min(chars.len())].to_vec();
    let mut k = out.len();
    while k > 0 && chars.get(k).is_some_and(String::is_empty) {
        k -= 1;
        out[k] = " ".to_owned();
    }
    out
}

fn input_chars(field: &DialogInputLine) -> Vec<Vec<String>> {
    drawn_characters(&field.value)
        .into_iter()
        .map(|ch| shown_cells(&ch))
        .collect()
}

fn layout_buttons(buttons: &[DialogButton], inner_w: usize) -> Vec<ButtonPos<'_>> {
    let mut cx =
        1isize.max((inner_w as isize - buttons_width(buttons) as isize).div_euclid(2)) as usize;
    let mut out = Vec::with_capacity(buttons.len());
    for button in buttons {
        let face_w = face_width(button);
        out.push(ButtonPos {
            button,
            start: cx,
            face_w,
        });
        cx += face_w + 1 + BUTTON_GAP;
    }
    out
}

fn button_row_of(dialog: &DialogState, inner_h: usize) -> Option<usize> {
    let row = inner_h.checked_sub(2)?;
    let above = if !dialog.fields.is_empty() {
        dialog.body.len()
    } else {
        content_rows(dialog)
    };
    (row > above).then_some(row)
}

fn field_texts(field: &DialogField) -> Vec<String> {
    match field {
        DialogField::CheckBox(f) => vec![format!("[X] {}", f.label)],
        DialogField::InputLine(f) => vec![f.label.clone()],
        DialogField::Slider(f) => vec![slider_label(f)],
        DialogField::RadioButtons(f) => {
            let mut out = Vec::with_capacity(1 + f.buttons.len());
            out.push(f.label.clone());
            for b in &f.buttons {
                out.push(format!("(•) {}", b.label));
            }
            out
        }
    }
}

fn slider_label(field: &DialogSlider) -> String {
    format!("{}: {}", field.label, field.text)
}

fn field_height(field: &DialogField) -> usize {
    match field {
        DialogField::CheckBox(_) => 1,
        DialogField::InputLine(_) | DialogField::Slider(_) => 2,
        DialogField::RadioButtons(f) => 1 + f.buttons.len(),
    }
}

fn field_rows(dialog: &DialogState) -> Vec<usize> {
    let mut rows = Vec::with_capacity(dialog.fields.len());
    let mut row = 1 + dialog.body.len();
    for field in &dialog.fields {
        if row > 1 {
            row += 1;
        }
        rows.push(row);
        row += field_height(field);
    }
    rows
}

fn content_rows(dialog: &DialogState) -> usize {
    let rows = field_rows(dialog);
    match (rows.last(), dialog.fields.last()) {
        (Some(&start), Some(last_field)) => start + field_height(last_field) - 1,
        _ => dialog.body.len(),
    }
}

fn input_line_start(field: &DialogInputLine, width: isize) -> usize {
    let inner_cols = (width - 2).max(1) as usize;
    let chars = drawn_characters(&field.value);
    first_shown(field.scroll, field.cursor, inner_cols, &chars)
}

fn shown_field_rows(dialog: &DialogState, inner_h: usize) -> Vec<Option<usize>> {
    let bottom = button_row_of(dialog, inner_h).unwrap_or(inner_h);
    let rows = field_rows(dialog);
    let scroll = match dialog
        .field_focus
        .and_then(|idx| dialog.fields.get(idx).map(|f| (idx, f)))
    {
        None => 0,
        Some((focus, focused)) => (rows[focus] + field_height(focused)).saturating_sub(bottom),
    };
    rows.into_iter()
        .enumerate()
        .map(|(i, row)| {
            if row > scroll + dialog.body.len()
                && (row - scroll) + field_height(&dialog.fields[i]) <= bottom
            {
                Some(row - scroll)
            } else {
                None
            }
        })
        .collect()
}

fn dialog_cursor_pos(width: usize, height: usize, dialog: &DialogState) -> Option<ScreenPos> {
    let index = dialog.field_focus?;
    let Some(DialogField::InputLine(field)) = dialog.fields.get(index) else {
        return None;
    };
    let b = dialog_box(width, height, dialog);
    let row = shown_field_rows(dialog, b.inner_h)
        .get(index)
        .copied()
        .flatten()?;
    if b.inner_w < 2 * DIALOG_HMARGIN + 3 {
        return None;
    }
    let field_width = b.inner_w - 2 * DIALOG_HMARGIN;
    let chars = input_chars(field);
    let start = input_line_start(field, field_width as isize);
    let end = field.cursor.min(chars.len());
    let start_clamped = start.min(end);
    let shown: usize = chars[start_clamped..end].iter().map(Vec::len).sum();
    let col = DIALOG_HMARGIN + 1 + shown;
    Some(ScreenPos {
        row: b.y + row + 3,
        col: b.x + col + 2,
    })
}

pub fn dialog_control_at(
    width: usize,
    height: usize,
    dialog: &DialogState,
    x: isize,
    y: isize,
) -> Option<usize> {
    let b = dialog_box(width, height, dialog);
    let row = y - b.y as isize - 1;
    let col = x - b.x as isize - 1;
    if b.box_w < 2 || col < 0 || col >= b.inner_w as isize || row < 0 {
        return None;
    }
    let row_u = row as usize;
    let col_u = col as usize;
    let starts = shown_field_rows(dialog, b.inner_h);
    if let Some(field_idx) = starts.iter().enumerate().position(|(i, start)| {
        start.is_some_and(|s| row_u >= s && row_u < s + field_height(&dialog.fields[i]))
    }) {
        return Some(field_idx);
    }
    let button_row = button_row_of(dialog, b.inner_h)?;
    if row_u != button_row {
        return None;
    }
    layout_buttons(&dialog.buttons, b.inner_w)
        .into_iter()
        .position(|pos| col_u >= pos.start && col_u <= pos.start + pos.face_w)
        .map(|btn_idx| dialog.fields.len() + btn_idx)
}

pub fn input_line_columns(width: usize, height: usize, dialog: &DialogState) -> usize {
    let inner_w = dialog_box(width, height, dialog).inner_w;
    inner_w.saturating_sub(2 * DIALOG_HMARGIN + 2).max(1)
}

pub fn input_line_index_at(
    width: usize,
    height: usize,
    dialog: &DialogState,
    index: usize,
    x: isize,
    y: isize,
) -> Option<usize> {
    let Some(DialogField::InputLine(field)) = dialog.fields.get(index) else {
        return None;
    };
    let b = dialog_box(width, height, dialog);
    let row = shown_field_rows(dialog, b.inner_h)
        .get(index)
        .copied()
        .flatten()?;
    if y != (b.y + 1 + row + 1) as isize {
        return None;
    }
    let cols = input_line_columns(width, height, dialog) as isize;
    let column = (x - b.x as isize - 1 - DIALOG_HMARGIN as isize - 1).min(cols - 1);
    let chars = input_chars(field);
    let mut at = input_line_start(field, cols + 2);
    let mut used = 0isize;
    while at < chars.len() {
        used += chars[at].len() as isize;
        if used > column {
            break;
        }
        at += 1;
    }
    Some(at)
}

pub fn radio_button_at(
    width: usize,
    height: usize,
    dialog: &DialogState,
    index: usize,
    x: isize,
    y: isize,
) -> Option<usize> {
    let Some(DialogField::RadioButtons(field)) = dialog.fields.get(index) else {
        return None;
    };
    let b = dialog_box(width, height, dialog);
    let row = shown_field_rows(dialog, b.inner_h)
        .get(index)
        .copied()
        .flatten()?;
    let button = y - b.y as isize - 1 - row as isize - 1;
    let col = x - b.x as isize - 1;
    if button >= 0
        && (button as usize) < field.buttons.len()
        && col >= 0
        && (col as usize) < b.inner_w
    {
        Some(button as usize)
    } else {
        None
    }
}

pub fn slider_stop_at(
    width: usize,
    height: usize,
    dialog: &DialogState,
    index: usize,
    x: isize,
    y: isize,
) -> Option<usize> {
    let Some(DialogField::Slider(field)) = dialog.fields.get(index) else {
        return None;
    };
    let b = dialog_box(width, height, dialog);
    let row = shown_field_rows(dialog, b.inner_h)
        .get(index)
        .copied()
        .flatten()?;
    if y != (b.y + 1 + row + 1) as isize {
        return None;
    }
    let last = b.inner_w as isize - 2 * DIALOG_HMARGIN as isize - 1;
    let column = clamp(x - b.x as isize - 1 - DIALOG_HMARGIN as isize, 0, last);
    let max_stop = field.stop_count.saturating_sub(1);
    Some(((column as f64) / (last.max(1) as f64) * (max_stop as f64)).round() as usize)
}

fn hotkey_index(chars: &[String], hotkey: &str) -> Option<usize> {
    let hk = hotkey.to_lowercase();
    if hk.is_empty() {
        return None;
    }
    chars.iter().position(|c| c.to_lowercase() == hk)
}

fn hotkey_face_index(button: &DialogButton) -> Option<usize> {
    hotkey_index(&shown_cells(&button.label), &button.hotkey).map(|idx| idx + 1)
}

fn dialog_tone_style(tone: DialogTone) -> Style {
    match tone {
        DialogTone::Plain => ui::DIALOG_TEXT,
        DialogTone::Bright => ui::DIALOG_EMPHASIS,
        DialogTone::Name => ui::DIALOG_NAME,
        DialogTone::Busy => ui::DIALOG_BUSY,
        DialogTone::Done => ui::DIALOG_DONE,
        DialogTone::Failed => ui::DIALOG_FAILED,
    }
}

fn apply_dialog(rows: &mut [String], view: &ViewState, dialog: &DialogState) {
    let DialogBox {
        x,
        y,
        box_w,
        box_h,
        inner_w,
        inner_h,
    } = dialog_box(view.width, view.height, dialog);
    if box_w < 2 || box_h < 2 {
        return;
    }

    let border = if view.color {
        Style {
            bg: Some(ui::OVERLAY_BG),
            ..ui::OVERLAY_BORDER
        }
    } else {
        Style::default()
    };
    let panel_bg = Style {
        bg: Some(ui::OVERLAY_BG),
        ..Style::default()
    };
    let text_style = if view.color {
        merge_bg(ui::DIALOG_TEXT, panel_bg)
    } else {
        panel_bg
    };
    let tone_style = |tone: DialogTone| -> Style {
        if view.color {
            merge_bg(dialog_tone_style(tone), panel_bg)
        } else {
            panel_bg
        }
    };

    let top = format!("╔{}╗", title_bar(&dialog.title, box_w - 2));
    let bottom = format!("╚{}╝", "═".repeat(box_w - 2));
    rows[y] = overlay_row(&rows[y], x, &paint_if(&top, border, view.color));
    rows[y + box_h - 1] = overlay_row(
        &rows[y + box_h - 1],
        x,
        &paint_if(&bottom, border, view.color),
    );

    let btn_layout = layout_buttons(&dialog.buttons, inner_w);
    let button_row = button_row_of(dialog, inner_h);
    let focus_idx = dialog.focus.or_else(|| {
        dialog
            .buttons
            .iter()
            .position(|b| b.kind == DialogButtonKind::Default)
    });
    let pushed_idx = dialog.pushed;
    let starts = shown_field_rows(dialog, inner_h);
    let side = paint_if("║", border, view.color);

    for i in 0..inner_h {
        let mut cells = vec![
            Cell {
                ch: " ".to_owned(),
                style: panel_bg,
                link: None,
            };
            inner_w
        ];
        let field_match = starts
            .iter()
            .rposition(|start| start.is_some_and(|s| s <= i))
            .and_then(|field_idx| {
                let start = starts[field_idx]?;
                let field = dialog.fields.get(field_idx)?;
                let field_row = i - start;
                (field_row < field_height(field)).then_some((field_idx, field, field_row))
            });

        if i >= 1 && i - 1 < dialog.body.len() {
            let body_idx = i - 1;
            let row_spans = dialog
                .spans
                .as_ref()
                .and_then(|s| s.get(body_idx))
                .map_or(&[][..], Vec::as_slice);
            place_text(
                &mut cells,
                &dialog.body[body_idx],
                text_style,
                dialog.output,
                row_spans,
                tone_style,
            );
        } else if let Some((field_idx, field, field_row)) = field_match {
            place_field(
                &mut cells,
                field,
                field_row,
                dialog.field_focus == Some(field_idx),
                view.color,
                text_style,
            );
        } else if Some(i) == button_row {
            place_button_faces(
                &mut cells,
                &btn_layout,
                view.color,
                panel_bg,
                focus_idx,
                pushed_idx,
            );
        } else if let Some(br) = button_row
            && i == br + 1
            && view.color
        {
            place_button_shadows(&mut cells, &btn_layout, panel_bg, pushed_idx);
        }
        let body = cells_to_ansi(&cells, view.color);
        let row_text = format!("{side}{body}{side}");
        rows[y + 1 + i] = overlay_row(&rows[y + 1 + i], x, &row_text);
    }

    if view.color {
        cast_shadow(rows, view.width, x, y, box_w, box_h);
    }
    if let Some(key) = dialog.security_key {
        draw_security_key(rows, view, (x + box_w - 1) as isize, y + 1, key, border);
    }
}

fn draw_security_key(
    rows: &mut [String],
    view: &ViewState,
    edge: isize,
    top: usize,
    key: SecurityKey,
    face: Style,
) {
    let travel = (view.width as isize + KEY_PLUG[0].len() as isize - edge).max(0) as u128;
    let time = key.time.min(KEY_PLUG_MS) as u128;
    let denom = KEY_PLUG_MS as u128 * KEY_PLUG_MS as u128;
    let covered = (travel * time * time) / denom;
    let left = edge + (travel - covered) as isize;
    let plug = left - KEY_PLUG[0].len() as isize;

    let shape = |rows: &mut [String],
                 lines: &[&[char]],
                 row: usize,
                 col: isize,
                 clip_col: isize,
                 cell_fn: &dyn Fn(char) -> Cell| {
        for (i, line) in lines.iter().enumerate() {
            let from = col.max(clip_col);
            let to = (col + line.len() as isize).min(view.width as isize);
            if row + i >= rows.len() || from >= to || from < 0 {
                continue;
            }
            let slice_start = (from - col) as usize;
            let slice_end = (to - col) as usize;
            let cells: Vec<Cell> = line[slice_start..slice_end]
                .iter()
                .copied()
                .map(cell_fn)
                .collect();
            let target = &mut rows[row + i];
            *target = overlay_row(target, from as usize, &cells_to_ansi(&cells, view.color));
        }
    };

    if view.color {
        let mut shade = |row: usize, col: isize, line_count: usize, line_len: usize| {
            let from = col.max(edge + 1);
            let count = col + line_len as isize - from;
            for i in 0..line_count {
                darken_span(rows, view.width, row + i, from, count);
            }
        };
        shade(top + 2, plug + 2, KEY_PLUG.len(), KEY_PLUG[0].len());
        shade(top + 1, left + 2, KEY_FACE.len(), KEY_FACE[0].len());
    }

    let plug_slices: [&[char]; 3] = [&KEY_PLUG[0], &KEY_PLUG[1], &KEY_PLUG[2]];
    shape(rows, &plug_slices, top + 1, plug, edge + 1, &|ch| {
        if ch == '*' {
            Cell {
                ch: "▪".to_owned(),
                style: ui::KEY_CONTACTS,
                link: None,
            }
        } else {
            Cell {
                ch: ch.to_string(),
                style: ui::KEY_PLUG,
                link: None,
            }
        }
    });

    let light = match key.light {
        SecurityKeyLight::Off => face,
        SecurityKeyLight::On => Style {
            fg: ui::KEY_LIGHT_ON.fg,
            ..face
        },
        SecurityKeyLight::Touched => Style {
            fg: ui::KEY_LIGHT_TOUCHED.fg,
            ..face
        },
    };
    let pad = Style {
        fg: ui::KEY_PAD.fg,
        ..face
    };

    let mut joined_face = KEY_FACE;
    if left == edge {
        for (i, row) in joined_face.iter_mut().enumerate() {
            row[0] = KEY_JOINS[i];
        }
    }
    let face_slices: [&[char]; 5] = [
        &joined_face[0],
        &joined_face[1],
        &joined_face[2],
        &joined_face[3],
        &joined_face[4],
    ];
    shape(rows, &face_slices, top, left, edge, &|ch| match ch {
        '*' => Cell {
            ch: if view.color || key.light == SecurityKeyLight::Off {
                "─".to_owned()
            } else {
                "━".to_owned()
            },
            style: light,
            link: None,
        },
        '|' => Cell {
            ch: "┃".to_owned(),
            style: pad,
            link: None,
        },
        _ => Cell {
            ch: ch.to_string(),
            style: face,
            link: None,
        },
    });
}

fn put_cells(
    cells: &mut [Cell],
    from: isize,
    end: isize,
    chars: &[String],
    style: impl Fn(usize) -> Style,
) {
    let limit = (end - from).max(0) as usize;
    for (j, ch) in clip(chars, limit).into_iter().enumerate() {
        let idx = from + j as isize;
        if idx >= 0 && (idx as usize) < cells.len() {
            cells[idx as usize] = Cell {
                ch,
                style: style(j),
                link: None,
            };
        }
    }
}

fn place_text(
    cells: &mut [Cell],
    text: &str,
    style: Style,
    left_aligned: bool,
    spans: &[DialogSpan],
    tone_style: impl Fn(DialogTone) -> Style,
) {
    let inner_w = cells.len() as isize;
    let chars = shown_cells(text);
    let start = if left_aligned {
        DIALOG_HMARGIN as isize
    } else {
        1 + 0isize.max((inner_w - 2 - chars.len() as isize).div_euclid(2))
    };

    let mut covering: Vec<Option<&DialogSpan>> = Vec::with_capacity(chars.len());
    let mut at = 0usize;
    for ch in drawn_characters(text) {
        let span = spans.iter().find(|s| s.from <= at && at < s.to);
        let count = shown_cells(&ch).len();
        for _ in 0..count {
            covering.push(span);
        }
        at += cp_len(&ch);
    }

    put_cells(cells, start, inner_w - 1, &chars, |j| {
        match covering.get(j).copied().flatten() {
            Some(span) => tone_style(span.tone),
            None => style,
        }
    });

    for (j, span_opt) in covering.into_iter().enumerate() {
        let cell = start + j as isize;
        if let Some(span) = span_opt
            && let Some(ref url) = span.url
            && cell >= 1
            && cell < inner_w - 1
            && (cell as usize) < cells.len()
        {
            cells[cell as usize].link = Some(url.clone());
        }
    }
}

fn place_field(
    cells: &mut [Cell],
    field: &DialogField,
    row: usize,
    focused: bool,
    color: bool,
    text_style: Style,
) {
    let width = cells.len() as isize - 2 * DIALOG_HMARGIN as isize;
    let put = |cells: &mut [Cell],
               at: isize,
               chars: &[String],
               style: &dyn Fn(usize) -> Style| {
        put_cells(
            cells,
            DIALOG_HMARGIN as isize + at,
            DIALOG_HMARGIN as isize + width,
            chars,
            |j| if color { style(j) } else { Style::default() },
        );
    };
    let draw_label =
        |cells: &mut [Cell], from: isize, text: &str, hotkey: &str, highlighted: bool| {
            let style = if highlighted {
                ui::FIELD_FOCUS
            } else {
                text_style
            };
            let key_style = Style {
                bg: style.bg.or(text_style.bg),
                ..ui::FIELD_KEY
            };
            let chars = shown_cells(text);
            let key = hotkey_index(&chars, hotkey);
            put(cells, from, &chars, &|j| {
                if Some(j) == key { key_style } else { style }
            });
        };
    let draw_mark =
        |cells: &mut [Cell], open: &str, on: &str, close: &str, highlighted: bool| {
            let mark_cells = [
                open.to_owned(),
                on.to_owned(),
                close.to_owned(),
                " ".to_owned(),
            ];
            let style = if highlighted {
                ui::FIELD_FOCUS
            } else {
                text_style
            };
            put(cells, 0, &mark_cells, &|_| style);
        };

    match field {
        DialogField::CheckBox(cb) => {
            draw_mark(cells, "[", if cb.checked { "X" } else { " " }, "]", focused);
            draw_label(cells, 4, &cb.label, &cb.hotkey, focused);
        }
        DialogField::Slider(sl) if row == 0 => {
            draw_label(cells, 0, &sl.label, &sl.hotkey, focused);
            let at = shown_cells(&sl.label).len();
            let full = shown_cells(&slider_label(sl));
            if at < full.len() {
                put(cells, at as isize, &full[at..], &|_| text_style);
            }
        }
        DialogField::InputLine(il) if row == 0 => {
            draw_label(cells, 0, &il.label, &il.hotkey, focused);
        }
        DialogField::RadioButtons(rb) if row == 0 => {
            draw_label(cells, 0, &rb.label, &rb.hotkey, focused);
        }
        DialogField::Slider(sl) => {
            let last = width - 1;
            let denom = sl.stop_count.saturating_sub(1).max(1) as f64;
            let thumb = ((sl.stop as f64) / denom * (last as f64)).round() as isize;
            let track = vec!["▒".to_owned(); width.max(0) as usize];
            put(cells, 0, &track, &|_| ui::SLIDER_TRACK);
            put(cells, thumb, &["■".to_owned()], &|_| ui::SLIDER_THUMB);
        }
        DialogField::RadioButtons(rb) => {
            let btn_idx = row - 1;
            if let Some(button) = rb.buttons.get(btn_idx) {
                let selected = btn_idx == rb.selected;
                draw_mark(
                    cells,
                    "(",
                    if selected { "•" } else { " " },
                    ")",
                    focused && selected,
                );
                draw_label(
                    cells,
                    4,
                    &button.label,
                    &button.hotkey,
                    focused && selected,
                );
            }
        }
        DialogField::InputLine(il) => {
            let start = input_line_start(il, width);
            let chars = input_chars(il);
            let shown: Vec<String> = chars
                .into_iter()
                .skip(start)
                .flatten()
                .collect();
            let blanks = vec![" ".to_owned(); width.max(0) as usize];
            put(cells, 0, &blanks, &|_| ui::INPUT_LINE);
            if start > 0 {
                put(cells, 0, &["◄".to_owned()], &|_| ui::INPUT_ARROW);
            }
            let value_style = if il.selected {
                ui::INPUT_SELECTION
            } else {
                ui::INPUT_LINE
            };
            let clipped = clip(&shown, (width - 2).max(0) as usize);
            put(cells, 1, &clipped, &|_| value_style);
            if (shown.len() as isize) > width - 2 {
                put(cells, width - 1, &["►".to_owned()], &|_| ui::INPUT_ARROW);
            }
        }
    }
}

fn place_button_faces(
    cells: &mut [Cell],
    layout: &[ButtonPos<'_>],
    color: bool,
    panel_bg: Style,
    focus: Option<usize>,
    pushed: Option<usize>,
) {
    let len = cells.len() as isize;
    for (idx, pos) in layout.iter().enumerate() {
        let chars = shown_cells(&face_text(pos.button));
        let face = if !color {
            panel_bg
        } else if focus == Some(idx) {
            ui::BUTTON_DEFAULT
        } else {
            ui::BUTTON
        };
        let key_style = if color { ui::BUTTON_KEY } else { panel_bg };
        let hk = hotkey_face_index(pos.button);
        let shift = usize::from(pushed == Some(idx));
        put_cells(
            cells,
            (pos.start + shift) as isize,
            len,
            &chars,
            |j| if Some(j) == hk { key_style } else { face },
        );
        let right_shadow = pos.start + pos.face_w;
        if color && pushed != Some(idx) && right_shadow < cells.len() {
            cells[right_shadow] = Cell {
                ch: "▄".to_owned(),
                style: merge_bg(ui::BUTTON_SHADOW, panel_bg),
                link: None,
            };
        }
    }
}

fn place_button_shadows(
    cells: &mut [Cell],
    layout: &[ButtonPos<'_>],
    panel_bg: Style,
    pushed: Option<usize>,
) {
    let style = merge_bg(ui::BUTTON_SHADOW, panel_bg);
    for (idx, pos) in layout.iter().enumerate() {
        if pushed == Some(idx) {
            continue;
        }
        for k in 0..pos.face_w {
            let col = pos.start + 1 + k;
            if col < cells.len() {
                cells[col] = Cell {
                    ch: "▀".to_owned(),
                    style,
                    link: None,
                };
            }
        }
    }
}

fn overlay_row(base: &str, x: usize, insert: &str) -> String {
    let left = slice_visible(base, 0, x);
    let insert_w = columns(&strip_ansi(insert));
    let right = slice_visible(base, x + insert_w, usize::MAX);
    format!("{left}{RESET}{insert}{RESET}{right}")
}

fn cells_to_ansi(cells: &[Cell], color: bool) -> String {
    if !color {
        let mut out = String::with_capacity(cells.len());
        for c in cells {
            out.push_str(&c.ch);
        }
        return out;
    }
    let mut out = String::with_capacity(cells.len() * 4);
    let mut cur_style: Option<Style> = None;
    let mut cur_has_sgr = false;
    let mut cur_link: Option<&str> = None;
    for cell in cells {
        let link = cell.link.as_deref();
        if link != cur_link {
            if cur_link.is_some() {
                out.push_str(term::LINK_END);
            }
            if let Some(url) = link {
                out.push_str(&term::link_start(url));
            }
            cur_link = link;
        }
        if cur_style != Some(cell.style) {
            if cur_style.is_some() {
                out.push_str(RESET);
            }
            let before = out.len();
            sgr_into(cell.style, &mut out);
            cur_has_sgr = out.len() > before;
            cur_style = Some(cell.style);
        }
        out.push_str(&cell.ch);
    }
    if cur_link.is_some() {
        out.push_str(term::LINK_END);
    }
    if cur_has_sgr {
        out.push_str(RESET);
    }
    out
}

fn merge_bg(mut style: Style, bg: Style) -> Style {
    if let Some(bg_rgb) = bg.bg {
        style.bg = Some(bg_rgb);
    }
    style
}

fn paint_if(text: &str, style: Style, color: bool) -> String {
    if color {
        paint(text, style)
    } else {
        text.to_owned()
    }
}

fn kind_glyph(kind: StructureKind) -> &'static str {
    match kind {
        StructureKind::Section => "▸",
        StructureKind::Closure => "λ",
        StructureKind::Schema => "▦",
        StructureKind::Function | StructureKind::Method => "ƒ",
        StructureKind::Interface | StructureKind::TypeAlias | StructureKind::Class => "𝑻",
        StructureKind::Return => "⏎",
        StructureKind::Control => "⎇",
        StructureKind::Hunk => "±",
        StructureKind::Comment => "#",
        StructureKind::Import
        | StructureKind::Variable
        | StructureKind::Object
        | StructureKind::Export
        | StructureKind::Statement
        | StructureKind::Node => "·",
    }
}

fn pad_to(text: &str, width: usize) -> String {
    let len = visible_width(text);
    if len >= width {
        return text.to_owned();
    }
    format!("{text}{}", " ".repeat(width - len))
}

fn slice_visible(text: &str, from: usize, to: usize) -> String {
    struct EscapeAt<'a> {
        at: usize,
        escape: &'a str,
    }

    let mut escapes = Vec::new();
    let mut plain = String::with_capacity(text.len());
    for (is_escape, part) in split_ansi(text) {
        if is_escape {
            escapes.push(EscapeAt {
                at: plain.len(),
                escape: part,
            });
        } else {
            plain.push_str(part);
        }
    }

    let mut out = String::with_capacity(text.len());
    let mut col = 0usize;
    let mut at = 0usize;
    let mut next = 0usize;

    for cluster in graphemes(&plain) {
        let start = at;
        at += cluster.len();
        while next < escapes.len() && escapes[next].at <= start {
            out.push_str(escapes[next].escape);
            next += 1;
        }
        let mut source = String::new();
        let mut inside = String::new();
        let mut copied = start;
        while next < escapes.len() && escapes[next].at < at {
            let esc = &escapes[next];
            next += 1;
            source.push_str(&plain[copied..esc.at]);
            source.push_str(esc.escape);
            inside.push_str(esc.escape);
            copied = esc.at;
        }
        source.push_str(&plain[copied..at]);
        let end = col + char_columns(cluster);
        let kept = if end > col {
            col >= from && end <= to
        } else {
            col > from && col <= to
        };
        if kept {
            out.push_str(&source);
        } else {
            out.push_str(&inside);
            let blank_cols = end.min(to).saturating_sub(col.max(from));
            for _ in 0..blank_cols {
                out.push(' ');
            }
        }
        col = end;
    }

    for esc in &escapes[next..] {
        out.push_str(esc.escape);
    }
    out
}

fn trunc_center(text: &str, width: usize, fill: &str) -> String {
    let chars = clip(&shown_cells(text), width);
    let total = width.saturating_sub(chars.len());
    let left_n = total / 2;
    let right_n = total - left_n;
    format!(
        "{}{}{}",
        fill.repeat(left_n),
        chars.concat(),
        fill.repeat(right_n)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::Rgb;
    use crate::fold::{build_fold_plan, diff_files};
    use crate::model::{LineBg, Span};
    use crate::theme::palette;
    use crate::wrap::{ActiveWrapMode, build_wrap_plan};

    fn base_view() -> ViewState {
        ViewState {
            top: 0,
            left: 0,
            width: 50,
            height: 10,
            color: true,
            display_mode: DisplayMode::Pictures,
            ..ViewState::default()
        }
    }

    fn diff_view() -> ViewState {
        ViewState {
            is_diff: true,
            ..base_view()
        }
    }

    fn make_node(
        kind: StructureKind,
        label: &str,
        start_line: usize,
        end_line: usize,
        start_col: usize,
        end_col: usize,
    ) -> StructureNode {
        StructureNode {
            kind,
            label: label.to_owned(),
            name: None,
            name_offset: None,
            start_line,
            end_line,
            start_col,
            end_col,
            start_offset: 0,
            end_offset: 0,
            depth: 0,
            children: Vec::new(),
            meta: None,
            ast_kinds: Vec::new(),
        }
    }

    fn fg_code(rgb: Rgb) -> String {
        format!("38;2;{};{};{}", rgb[0], rgb[1], rgb[2])
    }

    fn bg_code(rgb: Rgb) -> String {
        format!("48;2;{};{};{}", rgb[0], rgb[1], rgb[2])
    }

    fn bg_columns(row: &str) -> Vec<bool> {
        let editor = bg_code(ui::EDITOR_BG);
        let mut out = Vec::new();
        let mut has_non_editor_bg = false;
        for (is_esc, part) in split_ansi(row) {
            if is_esc {
                if let Some(inner) = part.strip_prefix("\x1b[").and_then(|s| s.strip_suffix('m')) {
                    has_non_editor_bg = if inner.is_empty() || inner == "0" {
                        false
                    } else {
                        inner.contains("48;2;") && !inner.contains(&editor)
                    };
                }
            } else {
                for g in graphemes(part) {
                    for _ in 0..char_columns(g) {
                        out.push(has_non_editor_bg);
                    }
                }
            }
        }
        out
    }

    fn color_at_column(row: &str, target: usize, prefix: &str) -> Option<Rgb> {
        let mut current: Option<Rgb> = None;
        let mut col = 0usize;
        for (is_esc, part) in split_ansi(row) {
            if is_esc {
                if let Some(inner) = part.strip_prefix("\x1b[").and_then(|s| s.strip_suffix('m')) {
                    if inner.is_empty() || inner == "0" {
                        current = None;
                    } else {
                        let nums: Vec<&str> = inner.split(';').collect();
                        let mut i = 0usize;
                        while i < nums.len() {
                            if i + 4 < nums.len() && nums[i] == prefix && nums[i + 1] == "2" {
                                if let (Ok(r), Ok(g), Ok(b)) = (
                                    nums[i + 2].parse::<u8>(),
                                    nums[i + 3].parse::<u8>(),
                                    nums[i + 4].parse::<u8>(),
                                ) {
                                    current = Some([r, g, b]);
                                }
                                i += 5;
                            } else {
                                i += 1;
                            }
                        }
                    }
                }
            } else {
                for g in graphemes(part) {
                    let w = char_columns(g);
                    if target >= col && target < col + w {
                        return current;
                    }
                    col += w;
                }
            }
        }
        None
    }

    fn fg_at_column(row: &str, target: usize) -> Option<Rgb> {
        color_at_column(row, target, "38")
    }

    fn bg_at_column(row: &str, target: usize) -> Option<Rgb> {
        color_at_column(row, target, "48")
    }

    fn last_column_of(row: &str, needle: &str) -> usize {
        let plain = strip_ansi(row);
        let idx = plain.rfind(needle).expect("needle present");
        columns(&plain[..idx])
    }

    fn save_dialog() -> DialogState {
        DialogState {
            title: "Save Changes".to_owned(),
            body: vec!["Save changes to schemas.tsx?".to_owned()],
            buttons: vec![
                DialogButton::new("Save", "s", DialogButtonKind::Default),
                DialogButton::new("Discard", "d", DialogButtonKind::Normal),
                DialogButton::new("Cancel", "c", DialogButtonKind::Cancel),
            ],
            ..DialogState::default()
        }
    }

    #[test]
    fn frame_height_widths_scrolling_and_style_precedence() {
        let mut line0 = Line::with_spans(
            "  const x = 1;  ",
            vec![
                Span::simple(0, "  ", TokenClass::Whitespace),
                Span::simple(2, "const", TokenClass::Keyword),
                Span::simple(7, " x = ", TokenClass::Plain),
                Span::simple(12, "1", TokenClass::Number),
                Span::simple(13, ";  ", TokenClass::Punctuation),
            ],
        );
        line0.bg = Some(LineBg::Add);
        let line1 = Line::plain("const y = 2;");
        let doc = Document {
            text: Arc::from("  const x = 1;  \nconst y = 2;\n"),
            lines: vec![line0, line1],
            structure: Vec::new(),
            flat_structure: Vec::new(),
            definitions: HashMap::new(),
        };

        assert_eq!(render_frame(&doc, &ViewState { height: 0, ..base_view() }).len(), 0);

        let sel = make_node(StructureKind::Variable, "x", 0, 0, 2, 14);
        let view = ViewState {
            width: 30,
            height: 5,
            selected: Some(sel),
            matches: Some(Arc::new(vec![
                Match {
                    line: 0,
                    start: 2,
                    end: 7,
                },
                Match {
                    line: 0,
                    start: 8,
                    end: 9,
                },
            ])),
            current_match: 1,
            ..base_view()
        };
        let rows = render_frame(&doc, &view);
        assert_eq!(rows.len(), 5);
        for row in &rows {
            assert_eq!(visible_width(row), 30);
        }

        // Column 0 is the guide `▶` on EDITOR_BG.
        assert_eq!(strip_ansi(&rows[0]).chars().next(), Some('▶'));
        assert_eq!(bg_at_column(&rows[0], 0), Some(ui::EDITOR_BG));
        // Leading and trailing whitespace extend selection_span across cols 0..16 -> screen cols 1..17.
        assert_eq!(bg_at_column(&rows[0], 1), Some(ui::SELECTION_BG));
        assert_eq!(bg_at_column(&rows[0], 16), Some(ui::SELECTION_BG));
        // Search match overrides selection and diff line bg; current match wins over ordinary match.
        assert_eq!(bg_at_column(&rows[0], 3), ui::SEARCH_MATCH.bg);
        assert_eq!(bg_at_column(&rows[0], 9), ui::SEARCH_CURRENT.bg);
        // Padding past line end uses diff line background (Add), not editor or selection bg.
        assert_eq!(bg_at_column(&rows[0], 20), Some(line_bg(LineBg::Add)));
        assert_ne!(bg_at_column(&rows[0], 20), Some(ui::SELECTION_BG));
        // Row 1 is outside selection and has no diff bg -> EDITOR_BG.
        assert_eq!(bg_at_column(&rows[1], 1), Some(ui::EDITOR_BG));

        // Schema and closure region tints differ from ordinary selection tint.
        let schema_rows = render_frame(
            &doc,
            &ViewState {
                width: 30,
                height: 3,
                selected: Some(make_node(StructureKind::Schema, "s", 0, 0, 2, 14)),
                ..base_view()
            },
        );
        let closure_rows = render_frame(
            &doc,
            &ViewState {
                width: 30,
                height: 3,
                selected: Some(make_node(StructureKind::Closure, "c", 0, 0, 2, 14)),
                ..base_view()
            },
        );
        assert_eq!(bg_at_column(&schema_rows[0], 4), Some(ui::SCHEMA_REGION_BG));
        assert_eq!(bg_at_column(&closure_rows[0], 4), Some(ui::CLOSURE_REGION_BG));
        assert_ne!(bg_at_column(&schema_rows[0], 4), bg_at_column(&closure_rows[0], 4));

        // Horizontal scroll & monochrome output.
        let scrolled = render_frame(
            &Document::plain("abcdefghij"),
            &ViewState {
                left: 3,
                width: 10,
                height: 2,
                color: false,
                ..base_view()
            },
        );
        assert_eq!(scrolled[0], "defghij   ");
        assert!(!scrolled[0].contains('\x1b'));
    }

    #[test]
    fn dense_overlapping_matches_and_display_modes() {
        // Dense overlapping matches across multiple 64-match blocks keep both earlier long match and focused match.
        let doc = Document::plain(format!("{}\nz", "x".repeat(220)));
        let mut matches = vec![Match {
            line: 0,
            start: 0,
            end: 200,
        }];
        for offset in 1..180 {
            matches.push(Match {
                line: 0,
                start: offset,
                end: offset + 1,
            });
        }
        matches.push(Match {
            line: 0,
            start: 175,
            end: 176,
        });
        let current_idx = matches.len() - 1;
        let rows = render_frame(
            &doc,
            &ViewState {
                width: 210,
                height: 3,
                matches: Some(Arc::new(matches)),
                current_match: current_idx,
                ..base_view()
            },
        );
        assert_eq!(bg_at_column(&rows[0], 175), ui::SEARCH_CURRENT.bg);
        assert_eq!(bg_at_column(&rows[0], 195), ui::SEARCH_MATCH.bg);
        assert_eq!(bg_at_column(&rows[0], 205), Some(ui::EDITOR_BG));

        // Display modes: Pictures vs Hidden vs Ansi, and match alignment after hidden ANSI sequence.
        let ansi_doc = Document::plain("a\x1b[31mbcd");
        let ansi_rows = render_frame(
            &ansi_doc,
            &ViewState {
                width: 10,
                height: 2,
                display_mode: DisplayMode::Ansi,
                matches: Some(Arc::new(vec![Match {
                    line: 0,
                    start: 6,
                    end: 9,
                }])),
                current_match: 0,
                ..base_view()
            },
        );
        assert_eq!(&strip_ansi(&ansi_rows[0])[..4], "abcd");
        assert_eq!(bg_columns(&ansi_rows[0])[..4], [false, true, true, true]);

        let ctrl_doc = Document::plain("a\x01\x02\x03b");
        let pic = render_frame(
            &ctrl_doc,
            &ViewState {
                width: 8,
                height: 2,
                color: false,
                display_mode: DisplayMode::Pictures,
                ..base_view()
            },
        );
        let hid = render_frame(
            &ctrl_doc,
            &ViewState {
                width: 8,
                height: 2,
                color: false,
                display_mode: DisplayMode::Hidden,
                ..base_view()
            },
        );
        assert_eq!(pic[0], "a␁␂␃b   ");
        assert_eq!(hid[0], "a…b     ");
    }

    #[test]
    fn wide_glyphs_wrapping_guides_and_gutters() {
        // Half-cut wide glyphs are blanked at left and right edges.
        let scrolled = render_frame(
            &Document::plain("漢字漢字"),
            &ViewState {
                left: 1,
                width: 5,
                height: 2,
                color: false,
                ..base_view()
            },
        );
        let right_cut = render_frame(
            &Document::plain("abcd漢"),
            &ViewState {
                width: 5,
                height: 2,
                color: false,
                ..base_view()
            },
        );
        assert_eq!(scrolled[0], " 字漢");
        assert_eq!(right_cut[0], "abcd ");

        // Wrapped wide characters stay whole; 2-col row draws wide char over marker column.
        let wrapped_wide = render_frame(
            &Document::plain("ab漢字cd"),
            &ViewState {
                width: 4,
                height: 4,
                color: false,
                wrap_mode: WrapMode::Hard,
                ..base_view()
            },
        );
        assert_eq!(&wrapped_wide[..3], ["ab \\", "漢 \\", "字cd"]);

        let two_col_wide = render_frame(
            &Document::plain("漢字"),
            &ViewState {
                width: 2,
                height: 3,
                color: false,
                wrap_mode: WrapMode::Hard,
                ..base_view()
            },
        );
        let two_col_ascii = render_frame(
            &Document::plain("abc"),
            &ViewState {
                width: 2,
                height: 3,
                color: false,
                wrap_mode: WrapMode::Hard,
                ..base_view()
            },
        );
        assert_eq!(&two_col_wide[..2], ["漢", "字"]);
        assert_eq!(&two_col_ascii[..2], ["a\\", "bc"]);

        // Word-wrap continuation indentation is unhighlighted by search or selection, and guide spans wrapped rows.
        let comment_doc = Document::plain("// foo bar baz qux");
        let sel = make_node(StructureKind::Comment, "// foo", 0, 0, 0, 18);
        let word_rows = render_frame(
            &comment_doc,
            &ViewState {
                width: 9,
                height: 4,
                wrap_mode: WrapMode::Word,
                selected: Some(sel),
                ..base_view()
            },
        );
        let stripped: Vec<String> = word_rows[..3].iter().map(|r| strip_ansi(r)).collect();
        assert_eq!(stripped, ["╭// foo \\", "│   bar \\", "╰baz qux "]);
        assert_eq!(bg_columns(&word_rows[1])[1..5], [false, false, false, true]);

        // Gutter repeats line number only on first wrapped row, and custom line_numbers size the gutter.
        let gutter_rows = render_frame(
            &Document::plain("abcdefgh\nnext"),
            &ViewState {
                width: 9,
                height: 5,
                color: false,
                show_line_numbers: true,
                line_numbers: Some(vec![Some(1200), None]),
                wrap_mode: WrapMode::Hard,
                ..base_view()
            },
        );
        assert_eq!(
            &gutter_rows[..4],
            ["1200 abc\\", "     def\\", "     gh  ", "     next"]
        );

        // Partial wrap_plan still draws closing guide on unmapped trailing line.
        let partial_plan = build_wrap_plan(
            &Document::plain("ab").lines,
            DisplayMode::Pictures,
            5,
            &HashMap::new(),
            ActiveWrapMode::Hard,
        );
        let partial_rows = render_frame(
            &Document::plain("ab\ncd"),
            &ViewState {
                width: 6,
                height: 3,
                color: false,
                selected: Some(make_node(StructureKind::Node, "n", 0, 1, 0, 2)),
                wrap_mode: WrapMode::Hard,
                wrap_plan: Some(Arc::new(partial_plan)),
                ..base_view()
            },
        );
        assert_eq!(partial_rows[0].chars().next(), Some('╭'));
        assert_eq!(partial_rows[1].chars().next(), Some('╰'));
    }

    #[test]
    fn diff_margins_totals_end_marks_and_blame_column() {
        // Wrapped downward edge + metadata + totals reflow: exactly one ^L label.
        let doc = Document::plain("abcdefghijklmnop\nmeta");
        let rows = render_frame(
            &doc,
            &ViewState {
                width: 20,
                height: 5,
                color: false,
                expand_margin: true,
                wrap_mode: WrapMode::Hard,
                diff_annotations: vec![
                    DiffAnnotation {
                        line: 0,
                        kind: DiffAnnotationKind::ExpandDown,
                    },
                    DiffAnnotation {
                        line: 1,
                        kind: DiffAnnotationKind::DiffMetadata,
                    },
                ],
                diff_totals: Some(DiffTotals { adds: 2, dels: 1 }),
                ..diff_view()
            },
        );
        assert_eq!(
            &rows[..4],
            [
                "abcdefghijklm\\+2 −1◢",
                "nop              ^L█",
                "meta               █",
                "     ☙   ❦   ❧      ",
            ]
        );
        assert_eq!(diff_totals_width(DiffTotals { adds: 2, dels: 1 }), 5);

        // Totals coloring uses diffAdd and diffDel.
        let colored_totals = render_frame(
            &Document::plain("meta"),
            &ViewState {
                width: 12,
                height: 2,
                diff_totals: Some(DiffTotals { adds: 2, dels: 1 }),
                ..diff_view()
            },
        );
        assert_eq!(strip_ansi(&colored_totals[0]), "meta   +2 −1");
        assert_eq!(
            fg_at_column(&colored_totals[0], 7),
            style_for(TokenClass::DiffAdd).fg
        );
        assert_eq!(
            fg_at_column(&colored_totals[0], 10),
            style_for(TokenClass::DiffDel).fg
        );

        // Narrow final connector + fleuron end marks across widths 1..=5, and empty diff safety.
        for (w, expected) in [
            (1usize, ["a", "█"]),
            (2, ["a◢", "L█"]),
            (3, ["a ◢", "^L█"]),
            (4, ["a  ◢", "❦^L█"]),
            (5, ["a   ◢", "❦ ^L█"]),
        ] {
            let narrow = render_frame(
                &Document::plain("a"),
                &ViewState {
                    width: w,
                    height: 3,
                    color: false,
                    expand_margin: true,
                    diff_annotations: vec![DiffAnnotation {
                        line: 0,
                        kind: DiffAnnotationKind::ExpandDown,
                    }],
                    ..diff_view()
                },
            );
            assert_eq!(&narrow[..2], expected);
        }

        let empty_diff = render_frame(
            &Document::plain(""),
            &ViewState {
                width: 15,
                height: 3,
                color: false,
                ..diff_view()
            },
        );
        assert!(empty_diff[2].contains("0-0/0  END"), "{}", empty_diff[2]);

        // Blame column: shown only when width >= 2 * BLAME_WIDTH, deduplicates runs of same commit, links URLs.
        assert_eq!(blame_column_width(39, true), 0);
        assert_eq!(blame_column_width(40, true), BLAME_WIDTH);
        assert_eq!(blame_column_width(80, false), 0);

        let now_ms = 1_700_000_000_000i64;
        let commit_a = BlameLine {
            commit: "a".repeat(40),
            author: "Alice".to_owned(),
            time: now_ms / 1000 - 3 * 86_400,
            text: String::new(),
            url: Some("https://github.com/o/r/commit/aaaa".to_owned()),
        };
        let commit_b = BlameLine {
            commit: "0".repeat(40),
            author: "Bob".to_owned(),
            time: now_ms / 1000,
            text: String::new(),
            url: None,
        };
        let blame_doc = Document::plain("one\ntwo\nthree");
        let blame_rows = render_frame(
            &blame_doc,
            &ViewState {
                width: 50,
                height: 4,
                blame: Some(BlameView {
                    lines: vec![Some(commit_a.clone()), Some(commit_a), Some(commit_b)],
                    offset: 0,
                    now: now_ms,
                }),
                ..base_view()
            },
        );
        for r in &blame_rows {
            assert_eq!(visible_width(r), 50);
        }
        assert!(blame_rows[0].contains("https://github.com/o/r/commit/aaaa"));
        assert!(strip_ansi(&blame_rows[0]).contains("3d Alice"));
        // Line 1 shares commit_a with line 0 on screen, so its blame label is suppressed.
        assert!(!strip_ansi(&blame_rows[1]).contains("Alice"));
        assert!(strip_ansi(&blame_rows[2]).contains("uncommitted"));
    }

    #[test]
    fn status_bar_highlighting_links_and_notices() {
        let doc = Document::plain("alpha\nbeta");

        // Input line overrides status bar.
        let input_rows = render_frame(
            &doc,
            &ViewState {
                width: 20,
                height: 3,
                color: false,
                input_line: Some("/needle".to_owned()),
                ..base_view()
            },
        );
        assert_eq!(input_rows[2], "/needle             ");

        // Status message hyperlinks web addresses even when truncated with `…`.
        let url = "https://github.com/example/repository/pull/42";
        let link_rows = render_frame(
            &doc,
            &ViewState {
                width: 42,
                height: 3,
                message: format!("Opened {url} now"),
                ..base_view()
            },
        );
        assert_eq!(visible_width(&link_rows[2]), 42);
        assert!(link_rows[2].contains(&term::link_start(url)));
        assert!(strip_ansi(&link_rows[2]).contains('…'));

        // Highlighting progress shows spinner, label + gauge when wide, gauge-only when medium, omitted when tight.
        let wide_hl = render_frame(
            &doc,
            &ViewState {
                width: 100,
                height: 3,
                color: false,
                current_file: Some("x.rs".to_owned()),
                highlighting: Some(HighlightProgress {
                    fraction: 0.35,
                    frame: 1,
                }),
                ..base_view()
            },
        );
        assert!(wide_hl[2].contains("◓ Highlighting ███░░░░░░░  x.rs"));
        assert_eq!(columns(&wide_hl[2]), 100);

        let tight_hl = render_frame(
            &doc,
            &ViewState {
                width: 30,
                height: 3,
                current_file: Some("src/very/long/path/render.rs".to_owned()),
                highlighting: Some(HighlightProgress {
                    fraction: 0.5,
                    frame: 0,
                }),
                ..base_view()
            },
        );
        assert!(!strip_ansi(&tight_hl[2]).contains('░'));
        assert_eq!(visible_width(&tight_hl[2]), 30);

        // Notice rows overwrite bottom content rows without touching status bar.
        let notice_rows = render_frame(
            &doc,
            &ViewState {
                width: 24,
                height: 4,
                color: false,
                notice: Some(vec!["save a.rs".to_owned(), "save b.rs".to_owned()]),
                ..base_view()
            },
        );
        assert_eq!(notice_rows[0], "alpha                   ");
        assert_eq!(notice_rows[1].trim_end(), "save a.rs");
        assert_eq!(notice_rows[2].trim_end(), "save b.rs");
        assert!(notice_rows[3].contains("1-2/2"));
    }

    #[test]
    fn overlays_boxes_shadows_and_hit_testing() {
        for w in 0..=50 {
            for h in 0..=20 {
                let b = overlay_box(w, h);
                assert!(b.box_w <= w);
                assert!(b.box_h <= h);
            }
        }

        let overlay = OverlayState {
            title: "𝑻 PEEK".to_owned(),
            lines: vec![
                Line::plain("first"),
                Line::plain("漢字".repeat(30)),
            ],
            lines_offset: 0,
            scroll: 5,
            footer: "esc close".to_owned(),
            selected_line: Some(5),
            source_view: false,
        };
        let view = ViewState {
            width: 50,
            height: 14,
            overlay: Some(overlay.clone()),
            ..base_view()
        };
        let rows = render_frame(&Document::plain("underneath text\n".repeat(14)), &view);
        for row in &rows {
            assert_eq!(visible_width(row), 50);
        }
        let b = overlay_box(50, 14);
        assert_eq!(
            last_column_of(&rows[b.y], "╗"),
            last_column_of(&rows[b.y + 2], "║")
        );
        assert!(rows[b.y + 1].contains(&bg_code(ui::OVERLAY_HIGHLIGHT_BG)));
        assert!(rows[b.y + 2].contains(&bg_code(ui::OVERLAY_BG)));
        // Drop shadow darkens two columns right of the box.
        assert_eq!(
            bg_at_column(&rows[b.y + 1], b.x + b.box_w),
            ui::OVERLAY_SHADOW.bg
        );

        // Source overlay uses editor background instead of dialog panel background.
        let src_rows = render_frame(
            &Document::plain("x"),
            &ViewState {
                overlay: Some(OverlayState {
                    source_view: true,
                    selected_line: None,
                    ..overlay.clone()
                }),
                ..view
            },
        );
        assert!(src_rows[b.y + 1].contains(&bg_code(ui::EDITOR_BG)));

        // Tiny terminals (including box_w == 2 / 3) never panic.
        for (w, h) in [(1, 1), (2, 2), (6, 10), (7, 10)] {
            let tiny = render_frame(
                &Document::plain("x"),
                &ViewState {
                    width: w,
                    height: h,
                    overlay: Some(overlay.clone()),
                    ..base_view()
                },
            );
            assert_eq!(tiny.len(), h);
        }

        // Hit-testing inside vs on border of overlay.
        assert_eq!(
            overlay_line_at(50, 14, 5, (b.x + 1) as isize, (b.y + 1) as isize),
            Some(5)
        );
        assert_eq!(
            overlay_line_at(50, 14, 5, b.x as isize, (b.y + 1) as isize),
            None
        );
        assert_eq!(overlay_line_at(50, 14, 5, -1, -1), None);
    }

    #[test]
    fn dialogs_fields_buttons_cursor_and_hit_testing() {
        let dlg = save_dialog();
        let rows = render_frame(
            &Document::plain("x"),
            &ViewState {
                width: 60,
                height: 18,
                dialog: Some(dlg.clone()),
                ..base_view()
            },
        );
        let raw = rows.concat();
        let plain = strip_ansi(&raw);
        assert!(plain.contains("Save Changes"));
        assert!(plain.contains("▄") && plain.contains("▀"));
        assert!(rows[17].contains("SAVE") || strip_ansi(&rows[17]).contains("S Save"));

        // Pushed button shifts right by 1 column and drops half-block shadows.
        let single_btn = DialogState {
            title: "T".to_owned(),
            body: vec!["Go?".to_owned()],
            buttons: vec![DialogButton::new("Ok", "o", DialogButtonKind::Default)],
            ..DialogState::default()
        };
        let resting: Vec<String> = render_frame(
            &Document::plain("x"),
            &ViewState {
                width: 40,
                height: 12,
                dialog: Some(single_btn.clone()),
                ..base_view()
            },
        )
        .into_iter()
        .map(|r| strip_ansi(&r))
        .collect();
        let pushed: Vec<String> = render_frame(
            &Document::plain("x"),
            &ViewState {
                width: 40,
                height: 12,
                dialog: Some(DialogState {
                    pushed: Some(0),
                    ..single_btn
                }),
                ..base_view()
            },
        )
        .into_iter()
        .map(|r| strip_ansi(&r))
        .collect();
        assert!(resting.join("\n").contains('▀') && resting.join("\n").contains('▄'));
        assert!(!pushed.join("\n").contains('▀') && !pushed.join("\n").contains('▄'));
        let rest_row = resting.iter().find(|r| r.contains("Ok")).unwrap();
        let push_row = pushed.iter().find(|r| r.contains("Ok")).unwrap();
        assert_eq!(push_row.find("Ok").unwrap(), rest_row.find("Ok").unwrap() + 1);

        // Rich body spans with OSC 8 hyperlinks.
        let linked_dlg = DialogState {
            title: "Task".to_owned(),
            body: vec!["See PR 12".to_owned()],
            output: true,
            width: Some(12),
            spans: Some(vec![vec![DialogSpan {
                from: 4,
                to: 9,
                tone: DialogTone::Name,
                url: Some("https://github.com/o/r/pull/12".to_owned()),
            }]]),
            ..DialogState::default()
        };
        let linked_rows = render_frame(
            &Document::plain("x"),
            &ViewState {
                width: 40,
                height: 12,
                dialog: Some(linked_dlg),
                ..base_view()
            },
        );
        assert!(
            linked_rows
                .iter()
                .any(|r| r.contains(&term::link_start("https://github.com/o/r/pull/12")))
        );

        // Fields: CheckBox, InputLine (wide chars + cursor + click mapping), RadioButtons, Slider.
        let settings = DialogState {
            title: "Settings".to_owned(),
            body: Vec::new(),
            buttons: vec![DialogButton::new("OK", "o", DialogButtonKind::Default)],
            fields: vec![
                DialogField::CheckBox(DialogCheckBox {
                    label: "Quit on close".to_owned(),
                    hotkey: "q".to_owned(),
                    checked: true,
                }),
                DialogField::InputLine(DialogInputLine {
                    label: "Name of the thing".to_owned(),
                    hotkey: "n".to_owned(),
                    value: "漢字e\u{0301}x".to_owned(),
                    cursor: 2,
                    scroll: 0,
                    selected: false,
                }),
                DialogField::RadioButtons(DialogRadioButtons {
                    label: "Tool".to_owned(),
                    hotkey: "t".to_owned(),
                    buttons: vec![
                        DialogRadioButton {
                            label: "Link".to_owned(),
                            hotkey: "l".to_owned(),
                        },
                        DialogRadioButton {
                            label: "Browser".to_owned(),
                            hotkey: "b".to_owned(),
                        },
                    ],
                    selected: 1,
                }),
                DialogField::Slider(DialogSlider {
                    label: "Delay".to_owned(),
                    hotkey: "d".to_owned(),
                    stop_count: 5,
                    stop: 2,
                    text: "50 ms".to_owned(),
                }),
            ],
            field_focus: Some(1),
            ..DialogState::default()
        };
        let w = 50usize;
        let h = 24usize;
        let doc = Document::plain("x");
        let sview = ViewState {
            width: w,
            height: h,
            color: false,
            dialog: Some(settings.clone()),
            ..base_view()
        };
        let srows: Vec<String> = render_frame(&doc, &sview)
            .into_iter()
            .map(|r| strip_ansi(&r))
            .collect();
        assert!(srows.iter().any(|r| r.contains("[X] Quit on close")));
        assert!(srows.iter().any(|r| r.contains("(•) Browser")));
        assert!(srows.iter().any(|r| r.contains("Delay: 50 ms")));
        assert!(srows.iter().any(|r| r.contains('■') && r.contains('▒')));
        assert_eq!(settings.fields[0].hotkey(), "q");
        assert_eq!(settings.fields[1].hotkey(), "n");
        assert_eq!(settings.fields[2].hotkey(), "t");
        assert_eq!(settings.fields[3].hotkey(), "d");

        let input_y = srows.iter().position(|r| r.contains("漢字")).unwrap();
        let from_col = columns(&srows[input_y][..srows[input_y].find("漢字").unwrap()]);
        assert_eq!(
            cursor_screen_pos(&doc, &sview),
            Some(ScreenPos {
                row: input_y + 1,
                col: from_col + 4 + 1,
            })
        );
        let mapped: Vec<Option<usize>> = [0isize, 1, 2, 3, 4, 5, 6, 20]
            .into_iter()
            .map(|dx| {
                input_line_index_at(
                    w,
                    h,
                    &settings,
                    1,
                    from_col as isize + dx,
                    input_y as isize,
                )
            })
            .collect();
        assert_eq!(
            mapped,
            vec![
                Some(0),
                Some(0),
                Some(1),
                Some(1),
                Some(2),
                Some(3),
                Some(4),
                Some(4)
            ]
        );
        // Wrong field variant or wrong row returns None.
        assert_eq!(input_line_index_at(w, h, &settings, 0, 0, 0), None);
        assert_eq!(input_line_index_at(w, h, &settings, 1, 0, 0), None);

        // Radio button and slider hit-testing (positive and negative).
        let b = dialog_box(w, h, &settings);
        let radio_y0 = srows.iter().position(|r| r.contains("( ) Link")).unwrap() as isize;
        assert_eq!(
            dialog_control_at(w, h, &settings, (b.x + 2) as isize, radio_y0),
            Some(2)
        );
        assert_eq!(
            radio_button_at(w, h, &settings, 2, (b.x + 2) as isize, radio_y0),
            Some(0)
        );
        assert_eq!(
            radio_button_at(w, h, &settings, 2, (b.x + 2) as isize, radio_y0 + 1),
            Some(1)
        );
        assert_eq!(
            radio_button_at(w, h, &settings, 2, (b.x + 2) as isize, radio_y0 - 1),
            None
        );
        assert_eq!(radio_button_at(w, h, &settings, 0, 0, 0), None);

        let track_y = srows.iter().position(|r| r.contains('▒')).unwrap() as isize;
        let track_start = (b.x + 1 + DIALOG_HMARGIN) as isize;
        let track_end = (b.x + b.inner_w - DIALOG_HMARGIN) as isize;
        assert_eq!(
            slider_stop_at(w, h, &settings, 3, track_start, track_y),
            Some(0)
        );
        assert_eq!(
            slider_stop_at(w, h, &settings, 3, track_end, track_y),
            Some(4)
        );
        assert_eq!(
            slider_stop_at(w, h, &settings, 3, track_start, track_y - 1),
            None
        );
        assert_eq!(slider_stop_at(w, h, &settings, 0, 0, 0), None);

        let btn_y = srows.iter().position(|r| r.contains(" OK ")).unwrap() as isize;
        let btn_x = columns(&srows[btn_y as usize][..srows[btn_y as usize].find(" OK ").unwrap()])
            as isize;
        assert_eq!(dialog_control_at(w, h, &settings, btn_x, btn_y), Some(4));
        assert_eq!(dialog_control_at(w, h, &settings, 0, 0), None);

        // Very narrow dialog with input line does not underflow or panic.
        for narrow_w in 3..=9 {
            let narrow_rows = render_frame(
                &doc,
                &ViewState {
                    width: narrow_w,
                    height: 12,
                    color: false,
                    dialog: Some(settings.clone()),
                    ..base_view()
                },
            );
            assert_eq!(narrow_rows.len(), 12);
        }
    }

    #[test]
    fn security_key_animation_plug_join_and_light_colors() {
        let base_dlg = DialogState {
            title: "Push".to_owned(),
            body: vec![
                "Step 1".to_owned(),
                "Step 2".to_owned(),
                "Step 3".to_owned(),
            ],
            output: true,
            width: Some(46),
            buttons: vec![DialogButton::new("Abort", "a", DialogButtonKind::Cancel)],
            ..DialogState::default()
        };

        let box_without = dialog_box(60, 14, &base_dlg);
        let dlg_at = |time: u64, light: SecurityKeyLight| DialogState {
            security_key: Some(SecurityKey { time, light }),
            ..base_dlg.clone()
        };
        let box_with = dialog_box(60, 14, &dlg_at(0, SecurityKeyLight::Off));
        assert!(box_with.x < box_without.x);
        assert_eq!(box_with.x + box_with.box_w - 1 + KEY_REACH, 59);

        let render_key =
            |width: usize, time: u64, light: SecurityKeyLight, color: bool| -> Vec<String> {
                render_frame(
                    &Document::plain("x"),
                    &ViewState {
                        width,
                        height: 14,
                        color,
                        dialog: Some(dlg_at(time, light)),
                        ..base_view()
                    },
                )
            };

        // At t = 0 the key is completely off-screen to the right.
        let frame0 = render_key(80, 0, SecurityKeyLight::Off, false);
        assert!(!frame0.concat().contains('┃'));
        assert!(!frame0.concat().contains('╟'));

        // Halfway through time on an 80-col screen, the 5-col plug with `▪▪` has entered the screen.
        let frame_mid = render_key(80, KEY_PLUG_MS / 2, SecurityKeyLight::Off, false);
        assert!(frame_mid.concat().contains("▪▪"));
        assert!(!frame_mid.concat().contains('╟'));

        // At t = KEY_PLUG_MS the key joins the dialog edge with `╟` and monochrome `━━` when lit.
        let frame_plugged_on = render_key(60, KEY_PLUG_MS, SecurityKeyLight::On, false);
        let joined_on = frame_plugged_on.join("\n");
        assert!(joined_on.contains("╟─━━─╮"));
        assert!(joined_on.contains("║   ┃│"));
        assert!(joined_on.contains("╟─━━─╯"));

        let frame_plugged_off = render_key(60, KEY_PLUG_MS, SecurityKeyLight::Off, false);
        assert!(frame_plugged_off.join("\n").contains("╟────╮"));

        // Colored light states: On uses LIGHT_ON, Touched uses BLUE, pad uses YELLOW, preserving bold & panel bg.
        let colored_on = render_key(60, KEY_PLUG_MS, SecurityKeyLight::On, true).concat();
        let colored_touched =
            render_key(60, KEY_PLUG_MS, SecurityKeyLight::Touched, true).concat();
        assert!(colored_on.contains(&fg_code(palette::LIGHT_ON)));
        assert!(!colored_on.contains(&fg_code(palette::BLUE)));
        assert!(colored_touched.contains(&fg_code(palette::BLUE)));
        assert!(!colored_touched.contains(&fg_code(palette::LIGHT_ON)));
        assert!(colored_touched.contains(&fg_code(palette::YELLOW)));
    }

    #[test]
    fn cursor_screen_pos_and_slice_visible_invariants() {
        let doc = Document::plain("漢字ab\ncd");
        let mut view = ViewState {
            cursor: Some(CursorPos { line: 0, col: 2 }),
            ..base_view()
        };
        assert_eq!(cursor_screen_pos(&doc, &view), Some(ScreenPos { row: 1, col: 5 }));
        view.cursor = Some(CursorPos { line: 0, col: 1 });
        assert_eq!(cursor_screen_pos(&doc, &view), Some(ScreenPos { row: 1, col: 3 }));

        // Gutter + guide shift cursor column; off-screen / overlay / non-input dialog return None.
        view.show_line_numbers = true;
        view.selected = Some(make_node(StructureKind::Node, "n", 0, 1, 0, 2));
        assert_eq!(cursor_screen_pos(&doc, &view), Some(ScreenPos { row: 1, col: 8 }));

        view.left = 5;
        assert_eq!(cursor_screen_pos(&doc, &view), None);
        view.left = 0;
        view.top = 1;
        assert_eq!(cursor_screen_pos(&doc, &view), None);
        view.top = 0;
        view.cursor = Some(CursorPos { line: 9, col: 0 });
        assert_eq!(cursor_screen_pos(&doc, &view), None);
        view.cursor = Some(CursorPos { line: 0, col: 0 });
        view.overlay = Some(OverlayState {
            title: "t".to_owned(),
            lines: Vec::new(),
            lines_offset: 0,
            scroll: 0,
            footer: "f".to_owned(),
            selected_line: None,
            source_view: false,
        });
        assert_eq!(cursor_screen_pos(&doc, &view), None);

        // Wrapped continuation cursor placement.
        let wrap_doc = Document::plain("abcdefghij");
        let wrap_view = ViewState {
            width: 5,
            height: 4,
            wrap_mode: WrapMode::Hard,
            cursor: Some(CursorPos { line: 0, col: 7 }),
            ..base_view()
        };
        assert_eq!(
            cursor_screen_pos(&wrap_doc, &wrap_view),
            Some(ScreenPos { row: 2, col: 4 })
        );

        // slice_visible preserves escapes around and inside wide/combining clusters.
        assert_eq!(slice_visible("a漢b", 0, 2), "a ");
        assert_eq!(slice_visible("a漢b", 2, 4), " b");
        assert_eq!(slice_visible("a漢b", 1, 3), "漢");
        assert_eq!(slice_visible("ab\x1b[1m\u{0301}cd", 0, 2), "ab\x1b[1m\u{0301}");
        assert_eq!(slice_visible("ab\x1b[1m\u{0301}cd", 2, 4), "\x1b[1mcd");
        assert_eq!(slice_visible("1\x1b[1m\u{20e3}", 0, 1), "\x1b[1m ");
    }

    #[test]
    fn status_hints_kind_glyphs_overflow_arrows_and_field_scroll() {
        let doc = Document::plain("last");

        // Compact 3-row and 2-row cul-de-lampe variants.
        let compact3 = render_frame(
            &doc,
            &ViewState {
                width: 7,
                height: 5,
                color: false,
                ..diff_view()
            },
        );
        assert_eq!(&compact3[1..4], [" ☙ ❦ ❧ ", "  ☙ ❧  ", "   ❦   "]);
        let wide2 = render_frame(
            &doc,
            &ViewState {
                width: 15,
                height: 4,
                color: false,
                ..diff_view()
            },
        );
        assert_eq!(&wide2[1..3], ["     ☙   ❧     ", "       ❦       "]);

        // Browse hints conditional flags and wrap mode labels.
        let status_for = |v: ViewState| -> String { render_frame(&doc, &v).pop().unwrap() };
        let full_hints = status_for(ViewState {
            width: 110,
            height: 3,
            color: false,
            can_expand: true,
            can_render: true,
            view_mode: ViewMode::Source,
            can_edit: true,
            has_non_printables: true,
            wrap_mode: WrapMode::Off,
            ..base_view()
        });
        for expected in [
            "? Help",
            "Q Quit",
            "/ Search",
            "WASD Tree",
            "^L Expand",
            "V Rendered",
            "e Edit",
            "c Chars",
            "\\ Hard wrap",
            "# Lines",
        ] {
            assert!(full_hints.contains(expected), "missing {expected} in {full_hints}");
        }
        let rendered_word = status_for(ViewState {
            width: 110,
            height: 3,
            color: false,
            can_render: true,
            view_mode: ViewMode::Rendered,
            wrap_mode: WrapMode::Word,
            ..base_view()
        });
        assert!(rendered_word.contains("V Source"));
        assert!(rendered_word.contains("\\ Unwrap"));
        assert!(!rendered_word.contains("^L Expand"));
        assert!(!rendered_word.contains("e Edit"));

        // Every StructureKind maps to its status glyph, and control characters in labels become pictures.
        for (kind, glyph) in [
            (StructureKind::Section, "▸"),
            (StructureKind::Closure, "λ"),
            (StructureKind::Schema, "▦"),
            (StructureKind::Function, "ƒ"),
            (StructureKind::Method, "ƒ"),
            (StructureKind::Interface, "𝑻"),
            (StructureKind::TypeAlias, "𝑻"),
            (StructureKind::Class, "𝑻"),
            (StructureKind::Return, "⏎"),
            (StructureKind::Control, "⎇"),
            (StructureKind::Hunk, "±"),
            (StructureKind::Comment, "#"),
            (StructureKind::Statement, "·"),
            (StructureKind::Import, "·"),
        ] {
            let st = status_for(ViewState {
                width: 40,
                height: 3,
                color: false,
                selected: Some(make_node(kind, "lbl\x07", 0, 0, 0, 1)),
                ..base_view()
            });
            assert!(st.contains(glyph));
            assert!(st.contains("lbl␇"));
            assert!(!st.contains('\x07'));
        }

        // InputLine overflow arrows (`◄` and `►`), selection highlight, and field scrolling on short screens.
        let han_dlg = |cursor: usize, selected: bool| DialogState {
            title: "T".to_owned(),
            body: Vec::new(),
            fields: vec![DialogField::InputLine(DialogInputLine {
                label: "Name of the thing".to_owned(),
                hotkey: "n".to_owned(),
                value: "漢".repeat(10),
                cursor,
                scroll: 0,
                selected,
            })],
            ..DialogState::default()
        };
        let at_start: Vec<String> = render_frame(
            &doc,
            &ViewState {
                width: 40,
                height: 12,
                dialog: Some(han_dlg(0, true)),
                ..base_view()
            },
        );
        let at_start_raw = at_start.concat();
        assert!(at_start_raw.contains(&bg_code(ui::INPUT_SELECTION.bg.unwrap())));
        assert!(strip_ansi(&at_start_raw).contains(&format!("║   {} ►  ║", "漢".repeat(7))));

        let at_end: Vec<String> = render_frame(
            &doc,
            &ViewState {
                width: 40,
                height: 12,
                color: false,
                dialog: Some(han_dlg(10, false)),
                ..base_view()
            },
        )
        .into_iter()
        .map(|r| strip_ansi(&r))
        .collect();
        assert!(
            at_end
                .iter()
                .any(|r| r.contains(&format!("║  ◄{}    ║", "漢".repeat(7))))
        );

        // Short screen scrolls dialog fields to keep `field_focus` visible.
        let many_fields = DialogState {
            title: "Fields".to_owned(),
            body: Vec::new(),
            buttons: vec![DialogButton::new("OK", "o", DialogButtonKind::Default)],
            fields: vec![
                DialogField::CheckBox(DialogCheckBox {
                    label: "First box".to_owned(),
                    hotkey: "f".to_owned(),
                    checked: false,
                }),
                DialogField::CheckBox(DialogCheckBox {
                    label: "Second box".to_owned(),
                    hotkey: "s".to_owned(),
                    checked: false,
                }),
                DialogField::CheckBox(DialogCheckBox {
                    label: "Third box".to_owned(),
                    hotkey: "t".to_owned(),
                    checked: true,
                }),
            ],
            field_focus: Some(2),
            ..DialogState::default()
        };
        let short_rows: Vec<String> = render_frame(
            &doc,
            &ViewState {
                width: 40,
                height: 9,
                color: false,
                dialog: Some(many_fields),
                ..base_view()
            },
        )
        .into_iter()
        .map(|r| strip_ansi(&r))
        .collect();
        assert!(short_rows.iter().any(|r| r.contains("[X] Third box")));
        assert!(!short_rows.iter().any(|r| r.contains("First box")));

        // labeled_diff_metadata_line tolerates missing expansion line.
        assert_eq!(
            labeled_diff_metadata_line(
                &Document::plain("meta").lines,
                DisplayMode::Pictures,
                7,
                &[
                    DiffAnnotation {
                        line: 1,
                        kind: DiffAnnotationKind::ExpandDown,
                    },
                    DiffAnnotation {
                        line: 2,
                        kind: DiffAnnotationKind::DiffMetadata,
                    },
                ],
                0,
            ),
            Some(2)
        );
    }

    #[test]
    fn fold_plan_and_windowed_line_numbers_blame_and_overlay_render_accurately() {
        let diff_text = concat!(
            "diff --git a/first.rs b/first.rs\n",
            "--- a/first.rs\n",
            "+++ b/first.rs\n",
            "@@ -1 +1 @@\n",
            "-old1\n",
            "+new1\n",
            "diff --git a/second.rs b/second.rs\n",
            "--- a/second.rs\n",
            "+++ b/second.rs\n",
            "@@ -1 +1 @@\n",
            "-old2\n",
            "+new2"
        );
        let doc = Document::plain(diff_text);
        let files = diff_files(diff_text, None);
        let mut collapsed = std::collections::HashSet::new();
        collapsed.insert(0usize);
        let fold = Arc::new(build_fold_plan(&doc.lines, &files, &collapsed));

        let folded_rows = render_frame(
            &doc,
            &ViewState {
                width: 40,
                height: 4,
                color: false,
                fold_plan: Some(Arc::clone(&fold)),
                show_line_numbers: true,
                gutter_max_line: Some(12345),
                line_numbers_offset: 1,
                line_numbers: Some(vec![Some(7), Some(8)]),
                ..diff_view()
            },
        );
        assert!(folded_rows[0].starts_with("      ▸ first.rs"), "{:?}", folded_rows[0]);
        assert!(folded_rows[1].starts_with("    7 diff --git a/second.rs"), "{:?}", folded_rows[1]);
        assert!(folded_rows[2].starts_with("    8 --- a/second.rs"), "{:?}", folded_rows[2]);

        let unfolded_rows = render_frame(
            &doc,
            &ViewState {
                width: 40,
                height: 4,
                color: false,
                fold_plan: None,
                ..diff_view()
            },
        );
        assert!(unfolded_rows[0].starts_with("diff --git a/first.rs"));
        assert_ne!(folded_rows[0], unfolded_rows[0]);

        // Windowed BlameView and windowed OverlayState slice at non-zero offsets.
        let now_ms = 1_700_000_000_000i64;
        let commit = BlameLine {
            commit: "b".repeat(40),
            author: "Dana".to_owned(),
            time: now_ms / 1000 - 86_400,
            text: String::new(),
            url: None,
        };
        let windowed_blame = render_frame(
            &Document::plain("l0\nl1\nl2\nl3"),
            &ViewState {
                top: 2,
                width: 50,
                height: 3,
                color: false,
                blame: Some(BlameView {
                    lines: vec![Some(commit)],
                    offset: 2,
                    now: now_ms,
                }),
                ..base_view()
            },
        );
        assert!(windowed_blame[0].contains("1d Dana"), "{:?}", windowed_blame[0]);
        assert!(!windowed_blame[1].contains("Dana"), "{:?}", windowed_blame[1]);

        let windowed_overlay = OverlayState {
            title: "FILES".to_owned(),
            lines: vec![Line::plain("entry-10"), Line::plain("entry-11")],
            lines_offset: 10,
            scroll: 10,
            footer: "esc".to_owned(),
            selected_line: Some(11),
            source_view: false,
        };
        let ov_rows = render_frame(
            &Document::plain("bg"),
            &ViewState {
                width: 40,
                height: 10,
                color: false,
                overlay: Some(windowed_overlay),
                ..base_view()
            },
        );
        let joined = ov_rows.join("\n");
        assert!(joined.contains("entry-10"));
        assert!(joined.contains("entry-11"));
    }
}
