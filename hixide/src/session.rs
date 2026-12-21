use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::actions::{
    Match, clamp, diff_content_row_count, find_matches, frame_top, max_pager_top, max_top,
    next_match_index, node_at_line, scroll_to_anchor, tree_child, tree_next_sibling, tree_parent,
    tree_pre_order_next, tree_pre_order_prev, tree_prev_sibling,
};
use crate::ansi::cp_len;
use crate::blame::blame_key;
use crate::card::{CardTarget, build_peek_card};
use crate::commitmsg::{
    CommitHeader, commit_subjects, find_commit_headers, find_commit_messages, without_transport_cr,
};
use crate::diff::{DiffHunk, DiffLineKind, DiffModel, parse_diff};
use crate::diffcounts::{
    DIFF_COUNT_MODES, DiffCountMode, DiffCounts, DiffLineCounts, comment_only_files,
    compare_net_change, diff_count_mode_label, diff_counts, sum_diff_line_counts,
};
use crate::diffedit::adjust_hunk_counts as adjust_hunk_header_counts;
use crate::display::{
    DISPLAY_MODES, DisplayMode, display_column_of, display_line, display_mode_label, display_width,
    draws_as_pictures, has_non_printable, source_column_of,
};
use crate::editbuffer::{CursorPoint, EditBuffer};
use crate::editsource::{
    EditRegionKind, EditableSource, ExpandResult, HunkRoom, ParsedHunk, RevertScope, SaveOptions,
};
use crate::filegateway::{DirEntry, FileGateway, OpenedFile};
use crate::fold::{
    DiffFileRange, FoldPlan, build_fold_plan, diff_file_summary, diff_files, identity_fold,
};
use crate::github::{MergeMethod, MergeRequest, pull_request_url};
use crate::keys::{Key, MouseButton};
use crate::languages::{Highlighter, RenderLineTopology, Semantics};
use crate::lineedit::LineEdit;
use crate::model::{
    BlameLine, BlameRequest, BlameTarget, Document, Line, LineEndingProvenance, Span,
    StructureKind, StructureNode, TokenClass, ViewMode,
};
use crate::render::{
    BlameView, CursorPos, DIFF_MARGIN_WIDTH, DialogButton, DialogButtonKind, DialogCheckBox,
    DialogField, DialogInputLine, DialogRadioButton, DialogRadioButtons, DialogSlider, DialogState,
    DiffAnnotation, DiffAnnotationKind, DiffTotals, HighlightProgress, KEY_REACH, KEY_ROWS,
    KeyHint, OverlayState, SecurityKey, ViewState, blame_column_width, dialog_control_at,
    dialog_height, diff_annotation_decoration, diff_totals_decoration, diff_totals_width,
    input_line_columns, input_line_index_at, labeled_diff_metadata_line, overlay_box,
    overlay_line_at, radio_button_at, slider_stop_at,
};
use crate::settings::{NO_QUIT_DELAY, PULL_REQUEST_TOOLS, QUIT_DELAYS, ViewSettings};
use crate::tasklog::{
    EndStep, StepKind, TaskLog, TaskPart, TaskRow, TaskText, link, plain_text, pull_request, say,
    words,
};
use crate::wrap::{
    ActiveWrapMode, WrapDecoration, WrapMode, WrapPlan, build_wrap_plan, fit_view_layout,
    wrapped_row_at, wrapped_row_for_position,
};

#[derive(Clone, Default)]
pub struct SessionOptions {
    pub color: bool,
    pub show_line_numbers: bool,
    pub view_mode: Option<ViewMode>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

#[derive(Debug, Clone)]
pub struct PushedFrame {
    pub doc: Document,
    pub view: ViewState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameLoad {
    pub id: u64,
    pub request: BlameRequest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingReveal {
    pub row: usize,
    pub count: usize,
    pub up: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsSaveRequest {
    pub shown: ViewSettings,
    pub settings: ViewSettings,
}

struct BlameEntry {
    load: BlameLoad,
    lines: Option<Vec<BlameLine>>,
}

#[derive(Clone)]
struct CheckBoxState {
    label: String,
    hotkey: String,
    checked: bool,
}

#[derive(Clone)]
struct InputLineState {
    label: String,
    hotkey: String,
    edit: LineEdit,
}

#[derive(Clone)]
struct RadioButtonsState {
    label: String,
    hotkey: String,
    buttons: Vec<DialogRadioButton>,
    selected: usize,
}

#[derive(Clone)]
struct SliderState {
    label: String,
    hotkey: String,
    stops: &'static [u64],
    value: u64,
}

struct SettingsDraft {
    shown: ViewSettings,
    pull_request_tool: RadioButtonsState,
    touch_gate_token: InputLineState,
    quit_on_pull_request: CheckBoxState,
    quit_delay: SliderState,
    webhook_relay: InputLineState,
}

fn delay_text(ms: u64) -> String {
    if ms <= NO_QUIT_DELAY {
        "none".to_owned()
    } else if ms < 1000 {
        format!("{ms} ms")
    } else if ms.is_multiple_of(1000) {
        format!("{} s", ms / 1000)
    } else {
        let frac = format!("{:03}", ms % 1000);
        let frac = frac.trim_end_matches('0');
        format!("{}.{frac} s", ms / 1000)
    }
}

fn nearest_stop(slider: &SliderState) -> usize {
    if slider.value == 0 || slider.stops.is_empty() {
        return 0;
    }
    let val = slider.value as f64;
    let dist = |i: usize| ((slider.stops[i] as f64) / val).ln().abs();
    let mut best = 0usize;
    let mut best_dist = dist(0);
    for i in 1..slider.stops.len() {
        let d = dist(i);
        if d < best_dist {
            best = i;
            best_dist = d;
        }
    }
    best
}

fn pull_request_tool_buttons() -> Vec<DialogRadioButton> {
    vec![
        DialogRadioButton {
            label: "Just push, and link to them".to_owned(),
            hotkey: "l".to_owned(),
        },
        DialogRadioButton {
            label: "Use the GitHub API".to_owned(),
            hotkey: "a".to_owned(),
        },
        DialogRadioButton {
            label: "Show them in the browser".to_owned(),
            hotkey: "s".to_owned(),
        },
        DialogRadioButton {
            label: "Use touch-gate and a security key".to_owned(),
            hotkey: "t".to_owned(),
        },
    ]
}

impl SettingsDraft {
    fn dialog_fields(&self) -> Vec<DialogField> {
        vec![
            DialogField::RadioButtons(DialogRadioButtons {
                label: self.pull_request_tool.label.clone(),
                hotkey: self.pull_request_tool.hotkey.clone(),
                buttons: self.pull_request_tool.buttons.clone(),
                selected: self.pull_request_tool.selected,
            }),
            DialogField::InputLine(DialogInputLine {
                label: self.touch_gate_token.label.clone(),
                hotkey: self.touch_gate_token.hotkey.clone(),
                value: self.touch_gate_token.edit.value(),
                cursor: self.touch_gate_token.edit.cursor(),
                scroll: self.touch_gate_token.edit.scroll(),
                selected: self.touch_gate_token.edit.selected(),
            }),
            DialogField::CheckBox(DialogCheckBox {
                label: self.quit_on_pull_request.label.clone(),
                hotkey: self.quit_on_pull_request.hotkey.clone(),
                checked: self.quit_on_pull_request.checked,
            }),
            DialogField::Slider(DialogSlider {
                label: self.quit_delay.label.clone(),
                hotkey: self.quit_delay.hotkey.clone(),
                stop_count: self.quit_delay.stops.len(),
                stop: nearest_stop(&self.quit_delay),
                text: delay_text(self.quit_delay.value),
            }),
            DialogField::InputLine(DialogInputLine {
                label: self.webhook_relay.label.clone(),
                hotkey: self.webhook_relay.hotkey.clone(),
                value: self.webhook_relay.edit.value(),
                cursor: self.webhook_relay.edit.cursor(),
                scroll: self.webhook_relay.edit.scroll(),
                selected: self.webhook_relay.edit.selected(),
            }),
        ]
    }

    fn field_hotkey(&self, index: usize) -> Option<&str> {
        match index {
            0 => Some(&self.pull_request_tool.hotkey),
            1 => Some(&self.touch_gate_token.hotkey),
            2 => Some(&self.quit_on_pull_request.hotkey),
            3 => Some(&self.quit_delay.hotkey),
            4 => Some(&self.webhook_relay.hotkey),
            _ => None,
        }
    }

    fn input_edit_mut(&mut self, index: usize) -> Option<&mut LineEdit> {
        match index {
            1 => Some(&mut self.touch_gate_token.edit),
            4 => Some(&mut self.webhook_relay.edit),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct HeldButton {
    mode: Mode,
    hotkey: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Search,
    DefLookup,
    SavePrompt,
    AmendPrompt,
    RevertPrompt,
    TaskPrompt,
    SettingsPrompt,
    FilePicker,
    JumpList,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeekMode {
    Info,
    Source,
}

#[derive(Clone)]
struct PeekOverlay {
    title: String,
    info: Vec<Line>,
    source: Option<Vec<Line>>,
    mode: PeekMode,
    targets: Vec<CardTarget>,
    card_sel: Option<usize>,
    node: Option<StructureNode>,
    static_footer: Option<String>,
    info_is_source: bool,
}

const HORIZONTAL_STEP: usize = 8;
const MOUSE_WHEEL_STEP: isize = 3;
const PUSH_ROWS: usize = 22;
const PUSH_COLUMNS: usize = 80;

fn merge_verb(method: MergeMethod) -> TaskText {
    match method {
        MergeMethod::Squash => words("Squash and merge"),
        MergeMethod::Merge => words("Merge"),
        MergeMethod::Rebase => words("Rebase and merge"),
    }
}

fn same_displayed_match(a: Match, b: Match) -> bool {
    a.line == b.line && a.start == b.start && a.end == b.end
}

const NOT_EDITABLE_MSG: &str = "This line isn't editable (a removed line or diff structure).";
const MARKER_MSG: &str = "The diff marker column isn't editable.";
const MULTILINE_MSG: &str = "Pasting or killing across lines isn't supported while editing a diff.";
const JOIN_MSG: &str = "To remove a line in a diff, press Backspace at the start of it.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineNumberMode {
    Off,
    Input,
    File,
}

#[derive(Debug, Clone, Copy)]
struct ViewportAnchor {
    doc_line: usize,
    folded_line: usize,
    display_col: usize,
}

struct ExpansionLayoutCache {
    decorated_plan: Arc<WrapPlan>,
    decorated_top: usize,
    base_plan: Arc<WrapPlan>,
    base_top: usize,
}

#[derive(Debug, Clone, Copy)]
struct ExpandOffer {
    row: Option<usize>,
    marker_line: Option<usize>,
    line: usize,
    up: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpandBlocked {
    Top,
    Bottom,
    Hunk,
}

#[derive(Debug, Clone, Copy)]
enum ExpandStatus {
    Offered(ExpandOffer),
    Blocked(ExpandBlocked),
    None,
}

#[derive(Debug, Clone, Copy)]
struct ExpandEdge {
    row: Option<usize>,
    marker_line: Option<usize>,
    aim_row: usize,
    line: usize,
    up: bool,
    room: HunkRoom,
}

#[derive(Debug, Clone, Copy)]
struct FoldAnchor {
    doc_line: usize,
    source_col: usize,
    synthetic_display_col: Option<usize>,
}

#[derive(Clone)]
struct JumpEntry {
    line: usize,
    end_line: usize,
    display: Line,
    filter_text: String,
    name: String,
    file_index: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edge {
    First,
    Last,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SavePromptThen {
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveTarget {
    Amend,
    Workspace,
}

enum AbortSlot {
    Active(Box<dyn FnOnce() + Send>),
    Invoked,
}

enum ConfirmationAction {
    Land(MergeRequest),
    Push,
}

struct Confirmation {
    button: DialogButton,
    action: ConfirmationAction,
}

#[derive(Clone)]
struct PullRequestQuit {
    url: String,
    delay: u64,
}

fn same_text(a: &Document, b: &Document) -> bool {
    if a.text != b.text || a.lines.len() != b.lines.len() {
        return false;
    }
    a.lines.iter().zip(&b.lines).all(|(la, lb)| la.text == lb.text)
}

fn signed_clamp(value: isize, max: usize) -> usize {
    if value <= 0 {
        0
    } else {
        (value as usize).min(max)
    }
}

fn blame_request_contents(req: &BlameRequest) -> Option<&[u8]> {
    match req {
        BlameRequest::File(f) => f.contents.as_deref(),
        BlameRequest::Commit { .. } => None,
    }
}

fn dialog_field_hotkey(field: &DialogField) -> &str {
    match field {
        DialogField::CheckBox(f) => &f.hotkey,
        DialogField::InputLine(f) => &f.hotkey,
        DialogField::RadioButtons(f) => &f.hotkey,
        DialogField::Slider(f) => &f.hotkey,
    }
}

fn first_match_at_or_after(matches: &[Match], row: usize, col: usize) -> usize {
    matches
        .iter()
        .position(|m| m.line > row || (m.line == row && m.start >= col))
        .unwrap_or(0)
}

fn drop_range<T: Clone>(xs: &[T], from: usize, to: usize) -> Vec<T> {
    let f = from.min(xs.len());
    let t = to.min(xs.len()).max(f);
    let mut out = Vec::with_capacity(xs.len() - (t - f));
    out.extend_from_slice(&xs[..f]);
    out.extend_from_slice(&xs[t..]);
    out
}

pub fn help_overlay(has_multiple_commits: bool) -> (String, Vec<Line>, String) {
    let mut rows: Vec<(&str, &str)> = vec![
        ("Scrolling", ""),
        ("  mouse wheel", "scroll up / down"),
        ("  K / J", "line up / down"),
        ("  H / L", "scroll left / right"),
        ("  ↑ ↓ ← →", "scroll / pan the view"),
        ("  ⌥↑ ⌥↓ ⌥← ⌥→", "scroll / pan while editing"),
        ("  Space / PgUp", "page down / up"),
        ("  ^D / ^U", "half page down / up"),
        ("  g / G", "top / bottom"),
        ("", ""),
        ("Search", ""),
        ("  /", "search (smartcase, incremental)"),
        ("  n / N", "next / previous match"),
        ("", ""),
        ("Diff files", ""),
        ("  f", "hide / show the current file"),
        ("  F / E", "hide all files / show all files"),
        ("  T", "hide / show test and test-support files"),
        ("  M", "hide / show Markdown files"),
        ("  C", "hide / show files with only comment changes"),
        ("  i", "list the diff's files and commits, jump to one"),
        ("  , / .", "previous / next file"),
    ];
    if has_multiple_commits {
        rows.push(("  < / >", "previous / next commit"));
    }
    rows.extend_from_slice(&[
        ("", ""),
        ("Diff index", ""),
        ("  click", "select a file or commit"),
        ("  f", "hide / show a file or commit"),
        ("  /", "filter the list"),
        ("  D", "cycle its diff counts"),
        ("  S", "order files by net line change / as in the diff"),
        ("", ""),
        ("Structure tree", ""),
        (
            "  W / S",
            "previous / next sibling (W → parent, S → out, at ends)",
        ),
        ("  A / D", "parent / first child"),
        ("  Tab / ⇧Tab", "next / previous node (depth-first)"),
        ("  Z", "center selected node"),
        ("  ^L", "diff: reveal more context at the marked edge"),
        ("  Esc", "clear selection / search"),
        ("", ""),
        ("Editing (a file or a diff)", ""),
        ("  e", "enter edit mode (reveal the text cursor)"),
        ("  ↑ ↓ ← →", "move the text cursor   ·   Esc leaves edit mode"),
        (
            "  ^A ^E  ⌥F ⌥B",
            "line start / end   ·   word forward / back",
        ),
        (
            "  ^K ^Y  ^W ^Space",
            "kill line / yank   ·   kill region / set mark",
        ),
        ("  ⌥L ⌥U ⌥C", "lower / upper / capitalise word"),
        ("  ^S", "search from the cursor (Enter lands there, ^S steps)"),
        ("  ^R", "revert: a diff's hunk / file / all, or a file's edits"),
        ("  R", "diff: resurrect the removed line under the cursor"),
        ("  ^L", "diff: reveal more of the file around the cursor's hunk"),
        ("  F3  ^X^S", "save to disk"),
        ("  ^X^F", "open another file"),
        ("", ""),
        ("Info card (Enter on a node)", ""),
        (
            "  Enter",
            "open the reference — or expand a “… N more” line",
        ),
        ("  Esc", "back to the card you came from (or close)"),
        ("  Z", "close & center the main view on the target"),
        ("  Tab", "toggle info card ⇄ source"),
        ("  t", "look up a definition by name"),
        ("", ""),
        ("Branch", ""),
        (
            "  P",
            "push the branch to origin, then create its pull request",
        ),
        ("  L", "land: link to, open, or merge the branch's pull request"),
        ("  O", "settings: how P and L handle pull requests, and more"),
        ("", ""),
        ("View", ""),
        (
            "  V",
            "toggle source / rendered view when the language supports it",
        ),
        (
            "  #",
            "line numbers: off / input position / file or message line",
        ),
        ("  B", "blame: when each line last changed, and who changed it"),
        ("  \\", "line wrapping: off / hard / word"),
        ("  c", "cycle non-printables: ANSI color / hidden / pictures"),
        ("  ?", "this help   ·   Q  quit"),
    ]);

    let info: Vec<Line> = rows
        .into_iter()
        .map(|(k, v)| {
            if !v.is_empty() {
                let padded = format!("{k:<22}");
                let rest = format!(" {v}");
                let text = format!("{padded}{rest}");
                Line::with_spans(
                    text,
                    vec![
                        Span::simple(0, padded, TokenClass::Accent),
                        Span::simple(22, rest, TokenClass::Plain),
                    ],
                )
            } else {
                Line::with_spans(
                    k,
                    vec![Span::simple(0, k, TokenClass::SectionHeader)],
                )
            }
        })
        .collect();

    (
        "hixide — keys".to_owned(),
        info,
        "↑/↓ scroll · g/G top/bottom · esc / q close".to_owned(),
    )
}

#[derive(Clone)]
struct BlameTargetCache {
    source_version: u64,
    source_doc_version: u64,
    baseline_version: u64,
    targets: Option<Arc<Vec<Option<BlameTarget>>>>,
}

#[derive(Clone)]
struct WrapPlanCache {
    text_version: u64,
    fold_version: u64,
    mode: DisplayMode,
    wrap_mode: ActiveWrapMode,
    width: usize,
    decorations: String,
    plan: Arc<WrapPlan>,
}

#[derive(Clone)]
struct BaseWrapPlanCache {
    text_version: u64,
    fold_version: u64,
    mode: DisplayMode,
    wrap_mode: ActiveWrapMode,
    width: usize,
    plan: Arc<WrapPlan>,
}

struct DisplayColumnCache {
    text_version: u64,
    mode: DisplayMode,
    columns: HashMap<usize, Vec<usize>>,
}

type FileLineMap = Arc<Vec<Option<usize>>>;
type FileLineCache = (u64, Option<FileLineMap>);
type HunkRoomMap = Arc<HashMap<usize, HunkRoom>>;
type HunkRoomCache = (u64, Option<HunkRoomMap>);

pub struct Session {
    source_doc: Document,
    current_doc: Document,
    view_mode: ViewMode,
    color: bool,
    line_number_mode: LineNumberMode,
    wrap_mode: WrapMode,
    display_mode: DisplayMode,
    blame_on: bool,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    next_blame_id: u64,
    blames: HashMap<String, BlameEntry>,
    blame_wanted: Vec<BlameLoad>,
    blame_failures: HashSet<String>,
    blame_target_cache: Option<BlameTargetCache>,
    may_pass_end: bool,
    collapsed: HashSet<usize>,
    fold_version: u64,
    text_version: u64,
    doc_version: u64,
    source_doc_version: u64,
    source_version: u64,
    baseline_version: u64,

    fold_file_cache: Option<(u64, Arc<Vec<DiffFileRange>>)>,
    fold_plan_cache: Option<(u64, u64, Arc<FoldPlan>)>,
    wrap_plan_cache: Option<WrapPlanCache>,
    base_wrap_plan_cache: Option<BaseWrapPlanCache>,
    expansion_layout_cache: Option<ExpansionLayoutCache>,
    wrap_decorations: HashMap<usize, WrapDecoration>,
    wrap_decoration_key: String,
    display_column_cache: Option<DisplayColumnCache>,
    max_display_width_cache: Option<(u64, u64, DisplayMode, usize)>,
    non_print_cache: Option<(u64, bool)>,
    file_line_cache: Option<FileLineCache>,
    diff_metadata_cache: Option<(u64, Arc<Vec<usize>>)>,
    room_cache: Option<HunkRoomCache>,
    hunk_cache: Option<(u64, Arc<Vec<StructureNode>>)>,
    commit_header_cache: Option<(u64, Arc<Vec<CommitHeader>>)>,
    jump_count_cache: Option<(u64, DiffCountMode, Arc<DiffCounts>)>,
    comment_only_cache: Option<(u64, Arc<Vec<bool>>)>,

    pub width: usize,
    pub height: usize,
    pub top: usize,
    pub left: usize,
    selected_index: Option<usize>,
    query: String,
    matches: Vec<Match>,
    current_match: usize,
    search_anchor: Option<CursorPoint>,
    pub(crate) message: String,
    mode: Mode,
    input: String,
    overlay: Option<PeekOverlay>,
    overlay_scroll: usize,
    overlay_stack: Vec<(PeekOverlay, usize)>,
    semantics: Option<Box<dyn Semantics>>,
    pub quit: bool,
    pub needs_reparse: bool,
    pub pending_reveal: Option<PendingReveal>,
    pub pending_push: Option<PushedFrame>,
    pub branch_push_requested: bool,
    pub settings_requested: bool,
    pub land_requested: bool,
    pub merge_requested: Option<MergeRequest>,
    pub push_confirmed: bool,
    pub retry_requested: bool,
    pub settings_to_save: Option<SettingsSaveRequest>,
    pub transient_message: bool,

    task_title: String,
    task_log: TaskLog,
    task_top: Option<usize>,
    abort_task: Option<AbortSlot>,
    task_summary: TaskText,
    task_retry: String,
    watch_log: TaskLog,
    spinner_frame: usize,
    key_time: u64,
    highlight_progress: Option<f64>,
    settings_draft: Option<SettingsDraft>,
    confirmation: Option<Confirmation>,
    pull_request_quit: Option<PullRequestQuit>,

    source: Option<Box<dyn EditableSource>>,
    pub(crate) buffer: Option<EditBuffer>,
    highlighter: Option<Box<dyn Highlighter>>,
    split_row: Option<usize>,
    cursor_on: bool,
    chord: bool,
    dialog_focus: isize,
    held: Option<HeldButton>,
    save_prompt_then: Option<SavePromptThen>,
    edited_files: Vec<String>,

    files: Option<Box<dyn FileGateway>>,
    picker_dir: String,
    picker_filter: String,
    picker_entries: Vec<DirEntry>,
    picker_sel: usize,

    jump_all: Vec<JumpEntry>,
    jump_entries: Vec<JumpEntry>,
    jump_filter: String,
    jump_sel: usize,
    jump_searching: bool,
    jump_count_mode: DiffCountMode,
    jump_by_net_change: bool,
}

impl Session {
    pub fn new(
        doc: Document,
        options: SessionOptions,
        width: usize,
        height: usize,
        semantics: Option<Box<dyn Semantics>>,
        source: Option<Box<dyn EditableSource>>,
        files: Option<Box<dyn FileGateway>>,
    ) -> Self {
        let now = options.now.unwrap_or_else(|| {
            Arc::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            })
        });
        let buffer = source.as_ref().map(|s| {
            let endings = s.line_ending_provenance(&doc.text).unwrap_or_default();
            EditBuffer::with_line_endings(&doc.text, &endings)
        });
        let initial_view_mode = options
            .view_mode
            .unwrap_or_else(|| source.as_ref().map_or(ViewMode::Source, |s| s.default_view_mode()));
        let mut session = Self {
            source_doc: doc.clone(),
            current_doc: doc,
            view_mode: ViewMode::Source,
            color: options.color,
            line_number_mode: if options.show_line_numbers {
                LineNumberMode::Input
            } else {
                LineNumberMode::Off
            },
            wrap_mode: WrapMode::Off,
            display_mode: DISPLAY_MODES[0],
            blame_on: false,
            now,
            next_blame_id: 1,
            blames: HashMap::new(),
            blame_wanted: Vec::new(),
            blame_failures: HashSet::new(),
            blame_target_cache: None,
            may_pass_end: false,
            collapsed: HashSet::new(),
            fold_version: 0,
            text_version: 0,
            doc_version: 0,
            source_doc_version: 0,
            source_version: 0,
            baseline_version: 0,
            fold_file_cache: None,
            fold_plan_cache: None,
            wrap_plan_cache: None,
            base_wrap_plan_cache: None,
            expansion_layout_cache: None,
            wrap_decorations: HashMap::new(),
            wrap_decoration_key: String::new(),
            display_column_cache: None,
            max_display_width_cache: None,
            non_print_cache: None,
            file_line_cache: None,
            diff_metadata_cache: None,
            room_cache: None,
            hunk_cache: None,
            commit_header_cache: None,
            jump_count_cache: None,
            comment_only_cache: None,
            width,
            height,
            top: 0,
            left: 0,
            selected_index: None,
            query: String::new(),
            matches: Vec::new(),
            current_match: 0,
            search_anchor: None,
            message: String::new(),
            mode: Mode::Normal,
            input: String::new(),
            overlay: None,
            overlay_scroll: 0,
            overlay_stack: Vec::new(),
            semantics,
            quit: false,
            needs_reparse: false,
            pending_reveal: None,
            pending_push: None,
            branch_push_requested: false,
            settings_requested: false,
            land_requested: false,
            merge_requested: None,
            push_confirmed: false,
            retry_requested: false,
            settings_to_save: None,
            transient_message: false,
            task_title: String::new(),
            task_log: TaskLog::new(),
            task_top: None,
            abort_task: None,
            task_summary: Vec::new(),
            task_retry: String::new(),
            watch_log: TaskLog::new(),
            spinner_frame: 0,
            key_time: 0,
            highlight_progress: None,
            settings_draft: None,
            confirmation: None,
            pull_request_quit: None,
            source,
            buffer,
            highlighter: None,
            split_row: None,
            cursor_on: false,
            chord: false,
            dialog_focus: 0,
            held: None,
            save_prompt_then: None,
            edited_files: Vec::new(),
            files,
            picker_dir: String::new(),
            picker_filter: String::new(),
            picker_entries: Vec::new(),
            picker_sel: 0,
            jump_all: Vec::new(),
            jump_entries: Vec::new(),
            jump_filter: String::new(),
            jump_sel: 0,
            jump_searching: false,
            jump_count_mode: DiffCountMode::Normal,
            jump_by_net_change: false,
        };
        if initial_view_mode == ViewMode::Rendered
            && session.source.as_ref().is_some_and(|s| s.has_renderer())
        {
            session.view_mode = ViewMode::Rendered;
            let initial_doc = session.source_doc.clone();
            session.set_source_document(initial_doc);
        }
        session
    }

    pub fn doc(&self) -> &Document {
        &self.current_doc
    }

    fn set_source_document(&mut self, doc: Document) {
        self.source_doc_version += 1;
        if let Some(ref sem) = self.semantics {
            sem.notify_text_changed(&doc.text);
        }
        self.source_doc = doc.clone();
        if self.view_mode == ViewMode::Rendered
            && let Some(rendered) = self
                .source
                .as_ref()
                .filter(|s| s.has_renderer())
                .and_then(|s| s.render(&doc).ok().flatten())
        {
            let mut shown = doc;
            shown.lines = rendered.lines;
            self.show_document(shown);
        } else {
            self.view_mode = ViewMode::Source;
            self.show_document(doc);
        }
    }

    fn show_document(&mut self, doc: Document) {
        if !same_text(&self.current_doc, &doc) {
            self.text_version += 1;
        }
        self.doc_version += 1;
        self.current_doc = doc;
    }

    fn set_view_mode(&mut self, mode: ViewMode, announce: bool) -> bool {
        if mode == self.view_mode {
            return false;
        }
        if mode == ViewMode::Rendered
            && !self.source.as_ref().is_some_and(|s| s.has_renderer())
        {
            return false;
        }
        let anchor = self.viewport_anchor();
        self.view_mode = mode;
        let source_doc = self.source_doc.clone();
        self.set_source_document(source_doc);
        if self.wrap_lines() {
            self.restore_wrapped_anchor(ViewportAnchor {
                display_col: 0,
                ..anchor
            });
        } else {
            self.top = anchor.folded_line;
            self.left = 0;
            self.clamp_scroll();
        }
        if !self.query.is_empty() {
            self.matches = find_matches(&self.current_doc, &self.query);
            self.current_match = clamp(
                self.current_match,
                0,
                self.matches.len().saturating_sub(1),
            );
        }
        if announce {
            let label = match self.view_mode {
                ViewMode::Source => "source",
                ViewMode::Rendered => "rendered",
            };
            self.message = format!("View: {label}");
        }
        true
    }

    fn toggle_view_mode(&mut self) {
        if self
            .source
            .as_ref()
            .is_some_and(|s| s.render_line_topology() == RenderLineTopology::Independent)
        {
            self.message = "This rendered view has no line-aligned source view.".to_owned();
            return;
        }
        let target = match self.view_mode {
            ViewMode::Source => ViewMode::Rendered,
            ViewMode::Rendered => ViewMode::Source,
        };
        let changed = self.set_view_mode(target, true);
        if !changed && self.view_mode == ViewMode::Source {
            self.message = "Rendered view isn't available here.".to_owned();
        }
    }

    fn wrap_lines(&self) -> bool {
        self.wrap_mode.is_active()
    }

    fn active_wrap_mode(&self) -> ActiveWrapMode {
        match self.wrap_mode {
            WrapMode::Word => ActiveWrapMode::Word,
            WrapMode::Off | WrapMode::Hard => ActiveWrapMode::Hard,
        }
    }

    fn fold_files(&mut self) -> Arc<Vec<DiffFileRange>> {
        let Some(ref source) = self.source else {
            return Arc::new(Vec::new());
        };
        if !source.is_diff() {
            return Arc::new(Vec::new());
        }
        if let Some((ver, ref cached)) = self.fold_file_cache
            && ver == self.text_version
        {
            return Arc::clone(cached);
        }
        let files = diff_files(
            &self.current_doc.text,
            Some(&|paths: &[String]| source.declared_tests(paths).unwrap_or_default()),
        );
        let arc = Arc::new(files);
        self.fold_file_cache = Some((self.text_version, Arc::clone(&arc)));
        arc
    }

    fn is_doc_line_collapsed(&mut self, doc_line: usize) -> bool {
        if self.collapsed.is_empty() {
            return false;
        }
        let files = self.fold_files();
        files
            .iter()
            .any(|f| self.collapsed.contains(&f.index) && doc_line >= f.header_line && doc_line <= f.end_line)
    }

    fn active_diff_totals(&mut self) -> Option<DiffTotals> {
        if self.cursor_on || !self.source.as_ref().is_some_and(|s| s.is_diff()) {
            return None;
        }
        let files = self.fold_files();
        if files.is_empty() {
            return None;
        }
        let mut adds = 0usize;
        let mut dels = 0usize;
        for f in files.iter() {
            adds += f.adds;
            dels += f.dels;
        }
        Some(DiffTotals { adds, dels })
    }

    fn corner_totals_width(&mut self) -> usize {
        self.active_diff_totals().map_or(0, diff_totals_width)
    }

    fn has_non_printables(&mut self) -> bool {
        if let Some((ver, value)) = self.non_print_cache
            && ver == self.text_version
        {
            return value;
        }
        let value = self
            .current_doc
            .lines
            .iter()
            .any(|l| has_non_printable(&l.text));
        self.non_print_cache = Some((self.text_version, value));
        value
    }

    fn fold_plan(&mut self) -> Arc<FoldPlan> {
        if let Some((doc_ver, fold_ver, ref plan)) = self.fold_plan_cache
            && doc_ver == self.doc_version
            && fold_ver == self.fold_version
        {
            return Arc::clone(plan);
        }
        let plan = if self.collapsed.is_empty() {
            identity_fold(&self.current_doc.lines)
        } else {
            let files = self.fold_files();
            build_fold_plan(&self.current_doc.lines, &files, &self.collapsed)
        };
        let arc = Arc::new(plan);
        self.fold_plan_cache = Some((self.doc_version, self.fold_version, Arc::clone(&arc)));
        arc
    }

    pub fn display_doc(&mut self) -> Document {
        if self.collapsed.is_empty() {
            return self.current_doc.clone();
        }
        let mut out = self.current_doc.clone();
        out.lines = self.fold_plan().display_lines.clone();
        out
    }

    fn wrap_plan(&mut self) -> Arc<WrapPlan> {
        let fold = self.fold_plan();
        let width = self.content_width();
        let active_mode = self.active_wrap_mode();
        if let Some(ref cache) = self.wrap_plan_cache
            && cache.text_version == self.text_version
            && cache.fold_version == self.fold_version
            && cache.mode == self.display_mode
            && cache.wrap_mode == active_mode
            && cache.width == width
            && cache.decorations == self.wrap_decoration_key
        {
            return Arc::clone(&cache.plan);
        }
        let plan = Arc::new(build_wrap_plan(
            &fold.display_lines,
            self.display_mode,
            width,
            &self.wrap_decorations,
            active_mode,
        ));
        self.wrap_plan_cache = Some(WrapPlanCache {
            text_version: self.text_version,
            fold_version: self.fold_version,
            mode: self.display_mode,
            wrap_mode: active_mode,
            width,
            decorations: self.wrap_decoration_key.clone(),
            plan: Arc::clone(&plan),
        });
        plan
    }

    fn base_wrap_plan(&mut self) -> Arc<WrapPlan> {
        let fold = self.fold_plan();
        let width = self.content_width();
        let active_mode = self.active_wrap_mode();
        if let Some(ref cache) = self.base_wrap_plan_cache
            && cache.text_version == self.text_version
            && cache.fold_version == self.fold_version
            && cache.mode == self.display_mode
            && cache.wrap_mode == active_mode
            && cache.width == width
        {
            return Arc::clone(&cache.plan);
        }
        let plan = Arc::new(build_wrap_plan(
            &fold.display_lines,
            self.display_mode,
            width,
            &HashMap::new(),
            active_mode,
        ));
        self.base_wrap_plan_cache = Some(BaseWrapPlanCache {
            text_version: self.text_version,
            fold_version: self.fold_version,
            mode: self.display_mode,
            wrap_mode: active_mode,
            width,
            plan: Arc::clone(&plan),
        });
        plan
    }

    fn display_count(&mut self) -> usize {
        if self.wrap_lines() {
            self.wrap_plan().row_count
        } else {
            self.fold_plan().display_lines.len()
        }
    }

    pub fn reveal_frame(&mut self, shown: usize) -> Option<PushedFrame> {
        let rev = self.pending_reveal?;
        if self.wrap_lines() {
            return None;
        }
        let waiting = rev.count - clamp(shown, 0, rev.count);
        let from = if rev.up {
            rev.row
        } else {
            rev.row + rev.count - waiting
        };
        let to = from + waiting;
        let back = |n: usize| if n >= to { n - waiting } else { n };

        let mut doc = self.display_doc();
        let mut view = self.view();

        let projected_annotations: Vec<DiffAnnotation> = view
            .diff_annotations
            .iter()
            .map(|a| DiffAnnotation {
                kind: a.kind,
                line: if a.line < from || a.line >= to {
                    back(a.line)
                } else if rev.up {
                    from
                } else {
                    from.saturating_sub(1)
                },
            })
            .collect();
        let projected_triangle = projected_annotations
            .iter()
            .find(|a| a.kind != DiffAnnotationKind::DiffMetadata)
            .copied();
        let frame_annotations: Vec<DiffAnnotation> = projected_annotations
            .into_iter()
            .filter(|a| {
                a.kind != DiffAnnotationKind::DiffMetadata
                    || projected_triangle.is_some_and(|tri| a.line.abs_diff(tri.line) == 1)
            })
            .collect();

        doc.lines = drop_range(&doc.lines, from, to);
        view.top = if rev.up {
            view.top
        } else {
            view.top.saturating_sub(waiting)
        };
        view.line_numbers = view
            .line_numbers
            .as_ref()
            .map(|nums| drop_range(nums, from, to));
        view.selected = view.selected.map(|mut sel| {
            sel.start_line = back(sel.start_line);
            sel.end_line = back(sel.end_line);
            sel
        });
        view.matches = view.matches.map(|ms| {
            ms.into_iter()
                .filter(|m| m.line < from || m.line >= to)
                .map(|mut m| {
                    m.line = back(m.line);
                    m
                })
                .collect()
        });
        view.expand_row = view.expand_row.map(|er| {
            if er < from {
                er
            } else if er >= to {
                er - waiting
            } else if rev.up {
                from
            } else {
                from.saturating_sub(1)
            }
        });
        view.diff_metadata_rows = frame_annotations
            .iter()
            .filter(|a| a.kind == DiffAnnotationKind::DiffMetadata)
            .map(|a| a.line)
            .collect();
        view.diff_annotations = frame_annotations;

        Some(PushedFrame { doc, view })
    }

    fn doc_to_folded(&mut self, doc_line: usize) -> usize {
        self.fold_plan().doc_to_display(doc_line)
    }

    fn doc_to_display(&mut self, doc_line: usize, display_col: usize) -> usize {
        let plan = self.wrap_lines().then(|| self.wrap_plan());
        self.doc_to_display_with_plan(doc_line, display_col, plan.as_deref())
    }

    fn doc_to_display_with_plan(
        &mut self,
        doc_line: usize,
        display_col: usize,
        plan: Option<&WrapPlan>,
    ) -> usize {
        let folded = self.fold_plan().doc_to_display(doc_line);
        let col = if self.is_doc_line_collapsed(doc_line) {
            0
        } else {
            display_col
        };
        self.folded_position_to_display_with_plan(folded, col, plan)
    }

    fn folded_position_to_display(&mut self, folded: usize, display_col: usize) -> usize {
        let plan = self.wrap_lines().then(|| self.wrap_plan());
        self.folded_position_to_display_with_plan(folded, display_col, plan.as_deref())
    }

    fn folded_position_to_display_with_plan(
        &self,
        folded: usize,
        display_col: usize,
        plan: Option<&WrapPlan>,
    ) -> usize {
        let Some(plan) = plan else {
            return folded;
        };
        wrapped_row_for_position(plan, folded, display_col)
            .map(|r| r.row)
            .or_else(|| plan.first_row.get(folded).copied())
            .unwrap_or(0)
    }

    fn doc_to_display_end(&mut self, doc_line: usize) -> usize {
        let plan = self.wrap_lines().then(|| self.wrap_plan());
        self.doc_to_display_end_with_plan(doc_line, plan.as_deref())
    }

    fn doc_to_display_end_with_plan(&mut self, doc_line: usize, plan: Option<&WrapPlan>) -> usize {
        let folded = self.doc_to_folded(doc_line);
        match plan {
            Some(p) => p.last_row.get(folded).copied().unwrap_or(0),
            None => folded,
        }
    }

    fn display_row_to_doc(&mut self, display_row: usize) -> usize {
        let folded = if self.wrap_lines() {
            let plan = self.wrap_plan();
            let clamped = clamp(display_row, 0, plan.row_count.saturating_sub(1));
            wrapped_row_at(&plan, clamped).map_or(0, |r| r.line)
        } else {
            display_row
        };
        self.fold_plan().display_to_doc(folded)
    }

    fn display_selected(&mut self) -> Option<StructureNode> {
        let selected = self.selected_node()?.clone();
        let mut node = if self.view_mode == ViewMode::Rendered {
            let start_col = if self.rendered_line_changes_columns(selected.start_line) {
                0
            } else {
                selected.start_col
            };
            let end_col = if self.rendered_line_changes_columns(selected.end_line) {
                self.current_doc
                    .lines
                    .get(selected.end_line)
                    .map_or(0, |l| cp_len(&l.text))
            } else {
                selected.end_col
            };
            let mut n = selected;
            n.start_col = start_col;
            n.end_col = end_col;
            n
        } else {
            selected
        };
        if self.collapsed.is_empty() {
            return Some(node);
        }
        let fold = self.fold_plan();
        let start_line = fold.doc_to_display(node.start_line);
        let end_line = fold.doc_to_display(node.end_line);
        let start_synthetic = self.is_doc_line_collapsed(node.start_line);
        let end_synthetic = self.is_doc_line_collapsed(node.end_line);
        node.start_col = if start_synthetic { 0 } else { node.start_col };
        node.end_col = if end_synthetic {
            fold.display_lines
                .get(end_line)
                .map_or(0, |l| cp_len(&l.text))
        } else {
            node.end_col
        };
        node.start_line = start_line;
        node.end_line = end_line;
        Some(node)
    }

    fn display_match(&mut self, m: Match, fold: &FoldPlan) -> Match {
        let line = fold.doc_to_display(m.line);
        if !self.is_doc_line_collapsed(m.line) {
            Match { line, ..m }
        } else {
            Match {
                line,
                start: 0,
                end: fold
                    .display_lines
                    .get(line)
                    .map_or(0, |l| cp_len(&l.text)),
            }
        }
    }

    fn display_search(&mut self) -> (Vec<Match>, usize) {
        if self.collapsed.is_empty() {
            return (self.matches.clone(), self.current_match);
        }
        let fold = self.fold_plan();
        let raw_matches = self.matches.clone();
        let mut matches: Vec<Match> = Vec::with_capacity(raw_matches.len());
        let mut current_match = 0usize;
        for (source_index, raw) in raw_matches.into_iter().enumerate() {
            let mapped = self.display_match(raw, &fold);
            let duplicate = matches
                .last()
                .is_some_and(|prev| same_displayed_match(*prev, mapped));
            if !duplicate {
                matches.push(mapped);
            }
            if source_index == self.current_match {
                current_match = matches.len().saturating_sub(1);
            }
        }
        (matches, current_match)
    }

    fn current_file(&mut self) -> Option<String> {
        let line = match (self.cursor_on, self.buffer.as_ref()) {
            (true, Some(b)) => b.row,
            _ => self.display_row_to_doc(self.top),
        };
        let mut section: Option<&StructureNode> = None;
        for n in &self.current_doc.flat_structure {
            if n.kind == StructureKind::Section && line >= n.start_line && line <= n.end_line {
                section = Some(n);
            }
        }
        if let Some(sec) = section {
            if let Some(ref name) = sec.name {
                return Some(name.clone());
            }
            let stripped = match sec.label.strip_prefix(['▸', '▾']) {
                Some(rest) => rest.trim_start(),
                None => sec.label.as_str(),
            };
            return Some(stripped.to_owned());
        }
        self.source
            .as_ref()
            .and_then(|s| s.label().map(str::to_owned))
    }

    fn viewport_anchor(&mut self) -> ViewportAnchor {
        let fold = self.fold_plan();
        let mut folded_line = clamp(
            self.top,
            0,
            fold.display_lines.len().saturating_sub(1),
        );
        let mut display_col = self.left;
        if self.wrap_lines() {
            let plan = self.wrap_plan();
            let clamped = clamp(self.top, 0, plan.row_count.saturating_sub(1));
            if let Some(row) = wrapped_row_at(&plan, clamped) {
                folded_line = row.line;
                display_col = row.offset;
            } else {
                folded_line = 0;
                display_col = 0;
            }
        }
        ViewportAnchor {
            doc_line: fold.display_to_doc(folded_line),
            folded_line,
            display_col,
        }
    }

    fn restore_wrapped_anchor(&mut self, anchor: ViewportAnchor) {
        let plan = self.wrap_plan();
        let line = clamp(
            anchor.folded_line,
            0,
            plan.first_row.len().saturating_sub(1),
        );
        self.top = wrapped_row_for_position(&plan, line, anchor.display_col)
            .map_or(0, |r| r.row);
        self.clamp_scroll();
    }

    fn anchor_source_col(&mut self, anchor: ViewportAnchor) -> usize {
        let fold = self.fold_plan();
        fold.display_lines
            .get(anchor.folded_line)
            .map_or(0, |line| {
                source_column_of(line, self.display_mode, anchor.display_col)
            })
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        let anchor = self.wrap_lines().then(|| self.viewport_anchor());
        self.width = width;
        self.height = height;
        if let Some(a) = anchor {
            self.restore_wrapped_anchor(a);
        } else {
            self.clamp_scroll();
        }
    }

    fn supports_expand(&mut self) -> bool {
        self.expand_room().is_some()
    }

    pub fn view(&mut self) -> ViewState {
        let search = (!self.query.is_empty()).then(|| self.display_search());
        let offered_expand = if self.mode == Mode::Normal
            && self.overlay.is_none()
            && !self.cursor_on
            && !self.chord
            && self.supports_expand()
        {
            match self.expand_offer() {
                ExpandStatus::Offered(offer) => Some(offer),
                ExpandStatus::Blocked(_) | ExpandStatus::None => None,
            }
        } else {
            None
        };
        let diff_margin = self.has_diff_margin();
        let mut diff_annotations = if diff_margin {
            self.display_diff_annotations(offered_expand.as_ref())
        } else {
            Vec::new()
        };
        diff_annotations = self.sync_wrap_decorations(&diff_annotations);
        if !self.wrap_lines() {
            let max_left = self.max_left_for(&diff_annotations);
            self.left = clamp(self.left, 0, max_left);
        }
        let expand_row = offered_expand
            .and_then(|o| o.marker_line)
            .map(|line| self.doc_to_display(line, 0));

        let ov = if self.mode == Mode::FilePicker {
            Some(self.picker_overlay())
        } else if self.mode == Mode::JumpList {
            Some(self.jump_overlay())
        } else if let Some(ref o) = self.overlay {
            let lines = Self::active_overlay_lines(o).to_vec();
            let footer = self.overlay_footer(o);
            let selected_line = if o.mode == PeekMode::Info {
                o.card_sel
                    .and_then(|sel| o.targets.get(sel).map(|t| t.card_line))
            } else {
                None
            };
            let source_view =
                o.mode == PeekMode::Source || (o.mode == PeekMode::Info && o.info_is_source);
            Some(OverlayState {
                title: o.title.clone(),
                lines,
                scroll: self.overlay_scroll,
                footer,
                selected_line,
                source_view,
            })
        } else {
            None
        };

        let wrap_plan = self.wrap_lines().then(|| (*self.wrap_plan()).clone());
        let line_numbers =
            (self.line_number_mode != LineNumberMode::Off).then(|| self.gutter_numbers());
        let blame = self.blame_column();
        let selected = self.display_selected();
        let input_line = match self.mode {
            Mode::Search => Some(format!("/{}", self.input)),
            Mode::DefLookup => Some(format!("definition: {}", self.input)),
            Mode::FilePicker => self.files.as_ref().map(|fg| {
                format!(
                    "find file: {}",
                    fg.join(&self.picker_dir, &self.picker_filter)
                )
            }),
            Mode::JumpList if self.jump_searching => {
                Some(format!("jump to: {}", self.jump_filter))
            }
            _ => None,
        };
        let dialog = self.prompt_dialog();
        let cursor = if self.cursor_on {
            if let Some((row, col)) = self.buffer.as_ref().map(|b| (b.row, b.col)) {
                Some(CursorPos {
                    line: self.doc_to_folded(row),
                    col,
                })
            } else {
                None
            }
        } else {
            None
        };
        let edit_hint = self.cursor_on.then(|| self.edit_hint());
        let diff_totals = self.active_diff_totals();
        let diff_metadata_rows = if diff_margin {
            self.display_adjacent_diff_metadata_rows(offered_expand.as_ref())
        } else {
            Vec::new()
        };
        let can_edit = !self.cursor_on && self.source.as_ref().is_some_and(|s| s.editable());
        let can_render = self.source.as_ref().is_some_and(|s| {
            s.has_renderer() && s.render_line_topology() != RenderLineTopology::Independent
        });
        let has_non_printables = self.has_non_printables();
        let current_file = self.current_file();
        let highlighting = self.highlight_progress.map(|fraction| HighlightProgress {
            fraction,
            frame: self.spinner_frame,
        });
        let (matches, current_match) = match search {
            Some((ms, cur)) => (Some(ms), cur),
            None => (None, self.current_match),
        };

        ViewState {
            top: self.top,
            left: self.left,
            width: self.width,
            height: self.height,
            color: self.color,
            is_diff: self.source.as_ref().is_some_and(|s| s.is_diff()),
            show_line_numbers: self.line_number_mode != LineNumberMode::Off,
            wrap_mode: self.wrap_mode,
            wrap_plan,
            line_numbers,
            blame,
            display_mode: self.display_mode,
            selected,
            matches,
            current_match,
            message: self.message.clone(),
            input_line,
            overlay: ov,
            dialog,
            cursor,
            edit_hint,
            can_expand: offered_expand.is_some(),
            expand_margin: diff_margin,
            diff_annotations,
            diff_totals,
            expand_row,
            expand_up: offered_expand.map(|o| o.up),
            diff_metadata_rows,
            can_edit,
            can_render,
            view_mode: self.view_mode,
            has_non_printables,
            notice: None,
            current_file,
            highlighting,
        }
    }

    fn edit_hint(&self) -> Vec<KeyHint> {
        let mut hints = vec![
            KeyHint {
                key: "Esc".to_owned(),
                label: "Done".to_owned(),
            },
            KeyHint {
                key: "^S".to_owned(),
                label: "Search".to_owned(),
            },
            KeyHint {
                key: "^R".to_owned(),
                label: "Revert".to_owned(),
            },
        ];
        if self.can_resurrect_removed_line() {
            hints.insert(
                1,
                KeyHint {
                    key: "R".to_owned(),
                    label: "Resurrect".to_owned(),
                },
            );
        }
        if self.source.as_ref().and_then(|s| s.policy()).is_some() {
            hints.push(KeyHint {
                key: "^L".to_owned(),
                label: "Expand".to_owned(),
            });
        }
        hints.push(KeyHint {
            key: "^X^S".to_owned(),
            label: "Save".to_owned(),
        });
        hints.push(KeyHint {
            key: "^X^F".to_owned(),
            label: "Open".to_owned(),
        });
        hints
    }

    fn prompt_dialog(&self) -> Option<DialogState> {
        let mut dialog = match self.mode {
            Mode::SavePrompt => Some(self.save_dialog()),
            Mode::AmendPrompt => Some(self.amend_dialog()),
            Mode::RevertPrompt => Some(self.revert_dialog()),
            Mode::TaskPrompt => Some(self.task_dialog()),
            Mode::SettingsPrompt => Some(self.settings_dialog()),
            _ => None,
        }?;
        let fields = dialog.fields.len();
        let total = fields + dialog.buttons.len();
        let ring: Option<usize> = if self.dialog_focus < 0 || total == 0 {
            None
        } else {
            Some((self.dialog_focus as usize).min(total - 1))
        };
        let on_field = ring.is_some_and(|r| r < fields);
        let focus = match ring {
            None => None,
            Some(_) if on_field => dialog
                .buttons
                .iter()
                .position(|b| b.kind == DialogButtonKind::Default),
            Some(r) => Some(r - fields),
        };
        let held = self.index_of_held(&dialog, self.held.as_ref());
        dialog.focus = focus;
        dialog.field_focus = if on_field { ring } else { None };
        dialog.pushed = held.filter(|&h| h >= fields).map(|h| h - fields);
        Some(dialog)
    }

    fn focus_default_button(&mut self) {
        let Some(dialog) = self.prompt_dialog() else {
            self.dialog_focus = -1;
            return;
        };
        match dialog
            .buttons
            .iter()
            .position(|b| b.kind == DialogButtonKind::Default)
        {
            Some(idx) => self.dialog_focus = (dialog.fields.len() + idx) as isize,
            None => self.dialog_focus = -1,
        }
    }

    fn input_columns(&self) -> usize {
        self.prompt_dialog()
            .map_or(1, |dialog| input_line_columns(self.width, self.height, &dialog))
    }

    fn move_dialog_focus(&mut self, index: isize) {
        if index == self.dialog_focus {
            return;
        }
        let cols = self.input_columns();
        let old_idx = usize::try_from(self.dialog_focus).ok();
        let new_idx = usize::try_from(index).ok();
        if self.mode == Mode::SettingsPrompt
            && let Some(ref mut draft) = self.settings_draft
        {
            if let Some(i) = old_idx
                && let Some(edit) = draft.input_edit_mut(i)
            {
                edit.deselect();
            }
            if let Some(i) = new_idx
                && let Some(edit) = draft.input_edit_mut(i)
            {
                edit.select_all(cols);
            }
        }
        self.dialog_focus = index;
    }

    fn prompting(&self) -> bool {
        matches!(
            self.mode,
            Mode::SavePrompt
                | Mode::AmendPrompt
                | Mode::RevertPrompt
                | Mode::TaskPrompt
                | Mode::SettingsPrompt
        )
    }

    pub fn task_dialog_up(&self) -> bool {
        self.mode == Mode::TaskPrompt
    }

    fn task_layout(&self) -> (Vec<TaskRow>, usize, usize) {
        let key = self.security_key().is_some();
        let reserved = 6 + if key { KEY_REACH } else { 2 };
        let columns = self.width.saturating_sub(reserved).clamp(1, PUSH_COLUMNS);
        let output = TaskLog::rows(
            &[&self.task_log, &self.watch_log],
            columns,
            self.spinner_frame,
        );
        (output, self.task_rows(), columns)
    }

    fn task_rows(&self) -> usize {
        self.height.saturating_sub(7).clamp(1, PUSH_ROWS)
    }

    fn security_key(&self) -> Option<SecurityKey> {
        if dialog_height(self.height, self.task_rows()) >= KEY_ROWS {
            self.task_log.security_key(self.key_time)
        } else {
            None
        }
    }

    fn scroll_task(&mut self, delta: isize, edge: Option<Edge>) {
        let last = self.task_last_top();
        let top = match edge {
            Some(Edge::First) => 0,
            Some(Edge::Last) => last,
            None => {
                let cur = self.task_top.unwrap_or(last);
                signed_clamp((cur as isize) + delta, last)
            }
        };
        self.task_top = (top < last).then_some(top);
    }

    fn task_last_top(&self) -> usize {
        let (output, rows, _) = self.task_layout();
        output.len().saturating_sub(rows)
    }

    fn task_dialog(&self) -> DialogState {
        let (output, rows, columns) = self.task_layout();
        let top = self
            .task_top
            .unwrap_or(output.len())
            .min(output.len().saturating_sub(rows));
        let end = (top + rows).min(output.len());
        let mut slice: Vec<TaskRow> = output[top..end].to_vec();
        while slice.len() < rows {
            slice.push(TaskRow::default());
        }
        let buttons = if self.abort_task.is_some() {
            vec![DialogButton::new("Abort", "a", DialogButtonKind::Cancel)]
        } else if let Some(ref conf) = self.confirmation {
            vec![
                conf.button.clone(),
                DialogButton::new("Cancel", "c", DialogButtonKind::Cancel),
            ]
        } else {
            let mut btns = vec![DialogButton::new("Close", "c", DialogButtonKind::Cancel)];
            if !self.task_retry.is_empty() {
                btns.push(DialogButton::new(
                    self.task_retry.clone(),
                    "p",
                    DialogButtonKind::Normal,
                ));
            }
            btns.push(DialogButton::new("Quit", "Q", DialogButtonKind::Normal));
            btns
        };
        DialogState {
            title: self.task_title.clone(),
            body: slice.iter().map(|r| r.text.clone()).collect(),
            spans: Some(slice.into_iter().map(|r| r.spans).collect()),
            output: true,
            width: Some(columns),
            security_key: self.security_key(),
            buttons,
            ..DialogState::default()
        }
    }

    fn settings_dialog(&self) -> DialogState {
        let fields = if self.mode == Mode::SettingsPrompt {
            self.settings_draft
                .as_ref()
                .map_or_else(Vec::new, SettingsDraft::dialog_fields)
        } else {
            Vec::new()
        };
        DialogState {
            title: "Settings".to_owned(),
            body: Vec::new(),
            fields,
            buttons: vec![
                DialogButton::new("OK", "o", DialogButtonKind::Default),
                DialogButton::new("Cancel", "c", DialogButtonKind::Cancel),
            ],
            ..DialogState::default()
        }
    }

    fn save_dialog(&self) -> DialogState {
        let files = &self.edited_files;
        let n = files.len();
        let amend = match (self.source.as_ref(), self.buffer.as_ref()) {
            (Some(s), Some(b)) => s.pending_amend(b.baseline(), &b.text()),
            _ => None,
        };
        let what = match n {
            0 => {
                if amend.is_some() {
                    "the commit message".to_owned()
                } else {
                    "your edits".to_owned()
                }
            }
            1 => files[0].clone(),
            _ => format!("{n} files"),
        };
        let mut body = vec![format!("Save changes to {what}?")];
        if n > 1 {
            let max = 6usize;
            body.push(String::new());
            for f in files.iter().take(max) {
                body.push(format!("  {f}"));
            }
            if n > max {
                body.push(format!("  … and {} more", n - max));
            }
        }
        DialogState {
            title: "Save Changes".to_owned(),
            body,
            buttons: vec![
                DialogButton::new("Save", "s", DialogButtonKind::Default),
                DialogButton::new("Discard", "d", DialogButtonKind::Normal),
                DialogButton::new("Cancel", "c", DialogButtonKind::Cancel),
            ],
            ..DialogState::default()
        }
    }

    fn amend_dialog(&self) -> DialogState {
        let amend = match (self.source.as_ref(), self.buffer.as_ref()) {
            (Some(s), Some(b)) => s.pending_amend(b.baseline(), &b.text()),
            _ => None,
        };
        let sha: String = amend
            .as_ref()
            .map(|a| a.sha.chars().take(9).collect())
            .unwrap_or_default();
        let full = amend.as_ref().map_or("", |a| a.subject.as_str());
        let full_chars: Vec<char> = full.chars().collect();
        let subject = if full_chars.len() > 46 {
            let prefix: String = full_chars[..45].iter().collect();
            format!("{prefix}…")
        } else {
            full.to_owned()
        };
        DialogState {
            title: "Amend Commit".to_owned(),
            body: vec![
                format!("Amend commit {sha}, or save files only?"),
                format!("“{subject}”"),
            ],
            buttons: vec![
                DialogButton::new("Amend commit", "a", DialogButtonKind::Default),
                DialogButton::new("Save files only", "s", DialogButtonKind::Normal),
                DialogButton::new("Cancel", "c", DialogButtonKind::Cancel),
            ],
            ..DialogState::default()
        }
    }

    fn revert_dialog(&self) -> DialogState {
        if self.source.as_ref().and_then(|s| s.policy()).is_none() {
            return DialogState {
                title: "Revert".to_owned(),
                body: vec!["Revert all edits?".to_owned()],
                buttons: vec![
                    DialogButton::new("Yes", "y", DialogButtonKind::Default),
                    DialogButton::new("Cancel", "c", DialogButtonKind::Cancel),
                ],
                ..DialogState::default()
            };
        }
        let (chunk, file, message) = self.revert_scopes_at();
        let mut buttons = Vec::new();
        if chunk {
            buttons.push(DialogButton::new("Hunk", "h", DialogButtonKind::Normal));
        }
        if file {
            buttons.push(DialogButton::new("File", "f", DialogButtonKind::Normal));
        }
        if message {
            buttons.push(DialogButton::new("Message", "m", DialogButtonKind::Normal));
        }
        buttons.push(DialogButton::new("All", "a", DialogButtonKind::Normal));
        buttons.push(DialogButton::new("Cancel", "c", DialogButtonKind::Cancel));
        DialogState {
            title: "Revert".to_owned(),
            body: vec!["Revert which changes?".to_owned()],
            buttons,
            ..DialogState::default()
        }
    }

    pub fn handle_key(
        &mut self,
        key: &Key,
        before_button_action: Option<&mut dyn FnMut(PushedFrame)>,
    ) {
        self.pending_reveal = None;
        self.pending_push = None;
        self.expire_message();
        let held = self.held.take();
        if let Some(mouse) = key.mouse {
            self.chord = false;
            self.handle_click(mouse, held, before_button_action);
            return;
        }
        if key.name == "wheel-up" || key.name == "wheel-down" {
            self.chord = false;
            self.handle_wheel(if key.name == "wheel-up" { -1 } else { 1 });
            return;
        }
        let prompt = if key.alt && key.name.chars().count() == 1 {
            self.prompt_dialog()
        } else {
            None
        };
        if let Some(dialog) = prompt {
            if !self.press_shortcut(&dialog, key, before_button_action) {
                self.handle_field_key(key);
            }
            return;
        }
        if self.handle_field_key(key) {
            return;
        }
        if self.handle_dialog_navigation(key) {
            return;
        }
        if self.prompting() {
            self.handle_dialog_key(key, before_button_action);
            return;
        }
        if self.mode == Mode::FilePicker {
            self.handle_file_picker(key);
            return;
        }
        if self.mode == Mode::JumpList {
            self.handle_jump_list(key);
            return;
        }
        if self.mode == Mode::Search || self.mode == Mode::DefLookup {
            self.handle_input_key(key);
            return;
        }
        if self.chord {
            self.handle_chord(key);
            return;
        }
        if self.overlay.is_some() {
            self.handle_overlay_key(key);
            return;
        }
        self.handle_normal_key(key);
    }

    fn content_rows(&self) -> usize {
        self.height.saturating_sub(1).max(1)
    }

    fn handle_dialog_navigation(&mut self, key: &Key) -> bool {
        let picker = self.mode == Mode::FilePicker;
        let jump = self.mode == Mode::JumpList;
        let prompt = self.prompting();
        let has_overlay = self.mode == Mode::Normal && !self.chord && self.overlay.is_some();
        if !picker && !jump && !prompt && !has_overlay {
            return false;
        }
        if (picker || (jump && self.jump_searching))
            && !key.ctrl
            && (key.name.chars().count() == 1
                || key.name == "space"
                || key
                    .ch
                    .as_deref()
                    .and_then(|s| s.chars().next())
                    .is_some_and(|c| c >= ' '))
        {
            return false;
        }

        let rows = overlay_box(self.width, self.height).inner_h;
        let page = rows.saturating_sub(1).max(1) as isize;
        let half = (rows / 2).max(1) as isize;
        let mut delta: isize = 0;
        let mut by_line = false;
        let mut edge: Option<Edge> = None;

        match key.name.as_str() {
            "down" | "ctrl-n" | "j" | "J" => {
                delta = 1;
                by_line = true;
            }
            "up" | "ctrl-p" | "k" | "K" => {
                delta = -1;
                by_line = true;
            }
            "left" | "right" => {
                if !prompt {
                    return false;
                }
                delta = if key.name == "left" { -1 } else { 1 };
            }
            "space" => {
                if prompt {
                    return false;
                }
                delta = page;
            }
            "pagedown" | "ctrl-f" => {
                delta = page;
            }
            "pageup" | "ctrl-b" | "b" | "B" => {
                delta = -page;
            }
            "ctrl-d" | "ctrl-u" => {
                delta = if key.name == "ctrl-d" { half } else { -half };
            }
            "g" | "home" => {
                edge = Some(Edge::First);
            }
            "G" | "end" => {
                edge = Some(Edge::Last);
            }
            _ => return false,
        }

        let move_pos = |position: isize, last: usize| -> usize {
            match edge {
                Some(Edge::First) => 0,
                Some(Edge::Last) => last,
                None => signed_clamp(position + delta, last),
            }
        };

        self.message.clear();
        if picker {
            self.picker_sel = move_pos(
                self.picker_sel as isize,
                self.picker_entries.len().saturating_sub(1),
            );
            self.scroll_list_to_selection(self.picker_sel);
        } else if jump {
            self.jump_sel = move_pos(
                self.jump_sel as isize,
                self.jump_entries.len().saturating_sub(1),
            );
            self.scroll_jump_to_selection(self.jump_sel);
        } else if self.mode == Mode::TaskPrompt && key.name != "left" && key.name != "right" {
            self.scroll_task(delta, edge);
        } else if prompt {
            if let Some(dialog) = self.prompt_dialog() {
                let last = (dialog.fields.len() + dialog.buttons.len()).saturating_sub(1);
                let next = move_pos(self.dialog_focus, last);
                self.move_dialog_focus(next as isize);
            }
        } else if has_overlay {
            let has_targets = self
                .overlay
                .as_ref()
                .is_some_and(|o| o.mode == PeekMode::Info && !o.targets.is_empty());
            if by_line && has_targets {
                self.move_card_selection(delta);
            } else {
                let max_scroll = self.overlay_max_scroll();
                self.overlay_scroll = move_pos(self.overlay_scroll as isize, max_scroll);
                if edge.is_some()
                    && let Some(ref mut o) = self.overlay
                {
                    o.card_sel = None;
                }
            }
        }
        true
    }

    fn handle_wheel(&mut self, direction: isize) {
        self.message.clear();
        let delta = direction * MOUSE_WHEEL_STEP;
        if self.mode == Mode::TaskPrompt {
            self.scroll_task(delta, None);
            return;
        }
        if self.prompting() {
            return;
        }
        if self.mode == Mode::FilePicker {
            let last = self.picker_entries.len().saturating_sub(1);
            self.picker_sel = signed_clamp((self.picker_sel as isize) + delta, last);
            self.scroll_list_to_selection(self.picker_sel);
            return;
        }
        if self.mode == Mode::JumpList {
            let last = self.jump_entries.len().saturating_sub(1);
            self.jump_sel = signed_clamp((self.jump_sel as isize) + delta, last);
            self.scroll_jump_to_selection(self.jump_sel);
            return;
        }
        if self.overlay.is_some() {
            let max_scroll = self.overlay_max_scroll();
            self.overlay_scroll =
                signed_clamp((self.overlay_scroll as isize) + delta, max_scroll);
            return;
        }
        self.scroll_to((self.top as isize) + delta);
    }

    fn clamp_scroll(&mut self) {
        let last = self.last_top();
        self.top = clamp(self.top, 0, last);
        if self.wrap_lines() {
            self.left = 0;
        } else {
            let max_l = self.max_left();
            self.left = clamp(self.left, 0, max_l);
        }
    }

    fn last_top(&mut self) -> usize {
        if self.cursor_on {
            max_top(self.current_doc.lines.len(), self.height)
        } else {
            let count = self.display_count();
            self.pager_last_top(count)
        }
    }

    fn scroll_to(&mut self, top: isize) {
        let end = if self.cursor_on {
            self.last_top()
        } else {
            let count = self.display_count();
            self.content_last_top(count)
        };
        let max_allowed = self.top.max(end);
        self.top = signed_clamp(top, max_allowed);
        self.may_pass_end = self.may_pass_end && self.top > end;
    }

    fn pager_last_top(&mut self, row_count: usize) -> usize {
        if self.may_pass_end && self.source.as_ref().is_some_and(|s| s.is_diff()) {
            row_count.saturating_sub(1)
        } else {
            self.content_last_top(row_count)
        }
    }

    fn content_last_top(&mut self, row_count: usize) -> usize {
        if !self.source.as_ref().is_some_and(|s| s.is_diff()) {
            return max_top(row_count, self.height);
        }
        let has_trailing_empty = self
            .fold_plan()
            .display_lines
            .last()
            .is_some_and(|l| l.text.is_empty());
        max_pager_top(
            diff_content_row_count(row_count, has_trailing_empty),
            self.height,
        )
    }

    fn selected_node(&self) -> Option<&StructureNode> {
        self.selected_index
            .and_then(|idx| self.current_doc.flat_structure.get(idx))
    }

    fn rendered_line_changes_columns(&self, line: usize) -> bool {
        self.view_mode == ViewMode::Rendered
            && self.source_doc.lines.get(line).map(|l| &l.text)
                != self.current_doc.lines.get(line).map(|l| &l.text)
    }

    fn node_start_row(&mut self, node: &StructureNode) -> usize {
        let plan = self.wrap_lines().then(|| self.wrap_plan());
        self.node_start_row_with_plan(node, plan.as_deref())
    }

    fn node_start_row_with_plan(
        &mut self,
        node: &StructureNode,
        plan: Option<&WrapPlan>,
    ) -> usize {
        let col = if self.rendered_line_changes_columns(node.start_line) {
            0
        } else {
            node.start_col
        };
        let disp_col = self.display_col(node.start_line, col);
        self.doc_to_display_with_plan(node.start_line, disp_col, plan)
    }

    fn node_end_row(&mut self, node: &StructureNode) -> usize {
        let plan = self.wrap_lines().then(|| self.wrap_plan());
        self.node_end_row_with_plan(node, plan.as_deref())
    }

    fn node_end_row_with_plan(
        &mut self,
        node: &StructureNode,
        plan: Option<&WrapPlan>,
    ) -> usize {
        let folded = self.fold_plan().doc_to_display(node.end_line);
        if self.is_doc_line_collapsed(node.end_line) {
            return match plan {
                Some(p) => p.last_row.get(folded).copied().unwrap_or(0),
                None => folded,
            };
        }
        let end_col = if self.rendered_line_changes_columns(node.end_line) {
            self.current_doc
                .lines
                .get(node.end_line)
                .map_or(0, |l| cp_len(&l.text))
        } else {
            node.end_col
        };
        let disp_col = self.display_col(node.end_line, end_col.saturating_sub(1));
        self.doc_to_display_with_plan(node.end_line, disp_col, plan)
    }

    fn select_node(&mut self, idx: usize) {
        if idx >= self.current_doc.flat_structure.len() {
            return;
        }
        let viewport = self.wrap_lines().then(|| self.viewport_anchor());
        self.selected_index = Some(idx);
        let node = self.current_doc.flat_structure[idx].clone();
        if let Some(vp) = viewport {
            self.restore_wrapped_anchor(vp);
        }
        let start_row = self.node_start_row(&node);
        let count = self.display_count();
        let last = self.last_top();
        self.top = clamp(
            scroll_to_anchor(start_row, self.top, self.height, count),
            0,
            last,
        );
        self.message.clear();
    }

    fn push_overlay(&mut self) {
        if let Some(ov) = self.overlay.clone() {
            self.overlay_stack.push((ov, self.overlay_scroll));
        }
    }

    fn close_overlay(&mut self) {
        self.overlay = None;
        self.overlay_scroll = 0;
        self.overlay_stack.clear();
    }

    fn open_peek(&mut self, node: StructureNode, expanded: bool) {
        let card = build_peek_card(
            &self.source_doc,
            &node,
            self.semantics.as_deref(),
            expanded,
        );
        self.overlay = Some(PeekOverlay {
            title: card.title,
            info: card.info,
            source: Some(card.source),
            mode: PeekMode::Info,
            targets: card.targets,
            card_sel: None,
            node: Some(node),
            static_footer: None,
            info_is_source: false,
        });
        self.overlay_scroll = 0;
    }

    fn expand_card(&mut self, node: &StructureNode) {
        let scroll = self.overlay_scroll;
        let card = build_peek_card(&self.source_doc, node, self.semantics.as_deref(), true);
        if let Some(ref mut ov) = self.overlay {
            ov.info = card.info;
            ov.source = Some(card.source);
            ov.targets = card.targets;
            ov.card_sel = None;
        }
        self.overlay_scroll = scroll;
    }

    fn lookup_definition(&mut self, name: &str) {
        let Some(defs) = self
            .current_doc
            .definitions
            .get(name)
            .filter(|d| !d.is_empty())
        else {
            self.message = format!("No definition found for \"{name}\"");
            return;
        };
        let def = defs[defs.len() - 1].clone();
        let node = self
            .current_doc
            .flat_structure
            .iter()
            .find(|n| n.start_offset == def.start_offset && n.end_offset == def.end_offset)
            .cloned();
        if let Some(node) = node {
            let card = build_peek_card(&self.source_doc, &node, self.semantics.as_deref(), false);
            self.overlay = Some(PeekOverlay {
                title: format!("definition: {}", card.title),
                info: card.info,
                source: Some(card.source),
                mode: PeekMode::Info,
                targets: card.targets,
                card_sel: None,
                node: Some(node),
                static_footer: None,
                info_is_source: false,
            });
        } else {
            let end = (def.end_line + 1).min(self.source_doc.lines.len());
            let start = def.start_line.min(end);
            self.overlay = Some(PeekOverlay {
                title: format!("definition: {name}  ({})", def.kind.as_str()),
                info: self.source_doc.lines[start..end].to_vec(),
                source: None,
                mode: PeekMode::Info,
                targets: Vec::new(),
                card_sel: None,
                node: None,
                static_footer: Some("↑/↓ scroll · esc close".to_owned()),
                info_is_source: true,
            });
        }
        self.overlay_scroll = 0;
    }

    fn active_overlay_lines(overlay: &PeekOverlay) -> &[Line] {
        match (overlay.mode, overlay.source.as_deref()) {
            (PeekMode::Source, Some(src)) => src,
            _ => &overlay.info,
        }
    }

    fn overlay_footer(&self, overlay: &PeekOverlay) -> String {
        if let Some(ref footer) = overlay.static_footer {
            return footer.clone();
        }
        let mut parts: Vec<&str> = Vec::new();
        if overlay.mode == PeekMode::Info && !overlay.targets.is_empty() {
            parts.push("↑/↓ select");
            parts.push("enter open");
        } else {
            parts.push("↑/↓ scroll");
        }
        if overlay.node.is_some() {
            parts.push("z reveal");
        }
        if overlay.source.is_some() {
            parts.push(match overlay.mode {
                PeekMode::Info => "tab source",
                PeekMode::Source => "tab card",
            });
        }
        if !self.overlay_stack.is_empty() {
            parts.push("esc back");
            parts.push("q close");
        } else {
            parts.push("esc close");
        }
        parts.join(" · ")
    }

    fn move_card_selection(&mut self, delta: isize) {
        let Some(ref mut o) = self.overlay else {
            return;
        };
        if o.mode != PeekMode::Info || o.targets.is_empty() {
            return;
        }
        let next_sel = if delta > 0 {
            let max_idx = o.targets.len() - 1;
            match o.card_sel {
                None => 0,
                Some(sel) => (sel + 1).min(max_idx),
            }
        } else {
            match o.card_sel {
                None | Some(0) => {
                    o.card_sel = None;
                    self.overlay_scroll = 0;
                    return;
                }
                Some(sel) => sel - 1,
            }
        };
        o.card_sel = Some(next_sel);
        let line = o.targets[next_sel].card_line;
        self.scroll_list_to_selection(line);
    }

    fn open_external_file(&mut self, target: &CardTarget) {
        let Some(ref file_path) = target.file_path else {
            return;
        };
        let Some(lines) = self
            .semantics
            .as_ref()
            .and_then(|s| s.file_lines(file_path))
        else {
            self.message = format!("Cannot open {file_path}");
            return;
        };
        let name = file_path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(file_path.as_str());
        let max_scroll = lines.len().saturating_sub(1);
        self.overlay = Some(PeekOverlay {
            title: format!(
                "{name}  ·  line {}, column {}",
                target.dest_line + 1,
                target.dest_col + 1
            ),
            info: lines,
            source: None,
            mode: PeekMode::Info,
            targets: Vec::new(),
            card_sel: None,
            node: None,
            static_footer: None,
            info_is_source: true,
        });
        self.overlay_scroll = target.dest_line.saturating_sub(2).min(max_scroll);
    }

    fn find_target_index(&self, target: &CardTarget) -> Option<usize> {
        let def_offset = target.def_offset?;
        if let Some(def_end_offset) = target.def_end_offset
            && let Some(exact) = self.current_doc.flat_structure.iter().position(|n| {
                n.start_offset == def_offset && n.end_offset == def_end_offset
            })
        {
            return Some(exact);
        }
        self.current_doc
            .flat_structure
            .iter()
            .position(|n| n.start_offset == def_offset)
    }

    fn jump_to_target(&mut self, target: &CardTarget) {
        self.close_overlay();
        let idx = self
            .find_target_index(target)
            .or_else(|| node_at_line(&self.current_doc.flat_structure, target.dest_line));
        self.selected_index = idx;
        let node = idx.and_then(|i| self.current_doc.flat_structure.get(i).cloned());
        let source_col = if self.rendered_line_changes_columns(target.dest_line) {
            0
        } else {
            target.dest_col
        };
        let dest_col = self.display_col(target.dest_line, source_col);
        let dest_row = self.doc_to_display(target.dest_line, dest_col);
        let mut start = dest_row;
        let mut end = dest_row;
        if let Some(ref node) = node {
            start = self.node_start_row(node).min(dest_row);
            end = self.node_end_row(node).max(dest_row);
            if end - start + 1 > self.content_rows() {
                start = dest_row;
                end = dest_row;
            }
        }
        let count = self.display_count();
        let last = self.last_top();
        self.top = clamp(frame_top(start, end, self.height, count), 0, last);
        self.reveal_column(target.dest_line, dest_col);
        self.message = format!("→ line {}", target.dest_line + 1);
    }

    fn resolve_target_node(&self, target: &CardTarget) -> Option<StructureNode> {
        let idx = self
            .find_target_index(target)
            .or_else(|| node_at_line(&self.current_doc.flat_structure, target.dest_line))?;
        self.current_doc.flat_structure.get(idx).cloned()
    }

    fn overlay_reveal_target(overlay: &PeekOverlay) -> Option<CardTarget> {
        if let Some(sel) = overlay.card_sel {
            return overlay.targets.get(sel).cloned();
        }
        let node = overlay.node.as_ref()?;
        Some(CardTarget {
            card_line: 0,
            dest_line: node.start_line,
            dest_col: node.start_col,
            def_offset: Some(node.start_offset),
            def_end_offset: Some(node.end_offset),
            file_path: None,
            expand: false,
        })
    }

    fn run_search(&mut self, jump_forward: bool) {
        self.matches = find_matches(&self.current_doc, &self.query);
        if self.matches.is_empty() {
            self.current_match = 0;
            self.message = if self.query.is_empty() {
                String::new()
            } else {
                format!("Pattern not found: {}", self.query)
            };
            return;
        }
        let top_doc = self.display_row_to_doc(self.top);
        self.current_match = if top_doc == 0 {
            if jump_forward {
                0
            } else {
                self.matches.len() - 1
            }
        } else {
            let anchor = top_doc - 1;
            if jump_forward {
                self.matches
                    .iter()
                    .position(|m| m.line >= anchor)
                    .unwrap_or(0)
            } else {
                next_match_index(&self.matches, anchor, 0, false).unwrap_or(0)
            }
        };
        self.reveal_match();
    }

    fn enter_edit_search(&mut self) {
        self.search_anchor = self
            .buffer
            .as_ref()
            .map(|b| CursorPoint { row: b.row, col: b.col });
        self.mode = Mode::Search;
        self.input = self.query.clone();
        self.refresh_search_matches();
    }

    fn refresh_search_matches(&mut self) {
        self.matches = find_matches(&self.current_doc, &self.query);
        if self.matches.is_empty() {
            self.current_match = 0;
            return;
        }
        self.current_match = match self.search_anchor {
            Some(a) => {
                let candidate = first_match_at_or_after(&self.matches, a.row, a.col);
                self.first_editable_match(candidate)
            }
            None => 0,
        };
        self.reveal_match();
    }

    fn first_editable_match(&self, from: usize) -> usize {
        if self.matches.is_empty() {
            return 0;
        }
        let start = from.min(self.matches.len() - 1);
        for n in 0..self.matches.len() {
            let i = (start + n) % self.matches.len();
            if self.is_editable_line(self.matches[i].line) {
                return i;
            }
        }
        start
    }

    fn is_editable_line(&self, line: usize) -> bool {
        let Some(pol) = self.source.as_ref().and_then(|s| s.policy()) else {
            return true;
        };
        if let Some(ref b) = self.buffer {
            pol.edit_start(&b.lines, line).is_some()
        } else {
            let lines: Vec<String> = self
                .current_doc
                .lines
                .iter()
                .map(|l| l.text.clone())
                .collect();
            pol.edit_start(&lines, line).is_some()
        }
    }

    fn place_cursor_at_match(&mut self) {
        let Some(&m) = self.matches.get(self.current_match) else {
            return;
        };
        if !self.cursor_on {
            return;
        }
        if let Some(ref mut b) = self.buffer {
            b.place(m.line, m.start);
        }
        self.ensure_cursor_visible();
    }

    fn step_match(&mut self, forward: bool) {
        if self.matches.is_empty() {
            self.message = "No matches".to_owned();
            return;
        }
        let cur = self.matches[self.current_match];
        let mut idx = next_match_index(&self.matches, cur.line, cur.start, forward)
            .unwrap_or(self.current_match);
        if self.search_anchor.is_none() && !self.collapsed.is_empty() {
            let fold = self.fold_plan();
            let displayed = self.display_match(cur, &fold);
            while idx != self.current_match {
                let candidate = self.matches[idx];
                if !same_displayed_match(displayed, self.display_match(candidate, &fold)) {
                    break;
                }
                idx = next_match_index(&self.matches, candidate.line, candidate.start, forward)
                    .unwrap_or(idx);
            }
        }
        if self.search_anchor.is_some() {
            idx = self.first_editable_match(idx);
        }
        self.current_match = idx;
        self.reveal_match();
    }

    fn reveal_match(&mut self) {
        let Some(&m) = self.matches.get(self.current_match) else {
            return;
        };
        let col = self.display_col(m.line, m.start);
        let row = self.doc_to_display(m.line, col);
        let rows = self.content_rows();
        if row < self.top || row >= self.top + rows {
            let last = self.last_top();
            self.top = clamp(row.saturating_sub(rows / 2), 0, last);
        }
        self.reveal_column(m.line, col);
        self.message.clear();
    }

    fn display_col(&mut self, line: usize, source_col: usize) -> usize {
        if line >= self.current_doc.lines.len() {
            return source_col;
        }
        let needs_reset = self.display_column_cache.as_ref().is_none_or(|c| {
            c.text_version != self.text_version || c.mode != self.display_mode
        });
        if needs_reset {
            self.display_column_cache = Some(DisplayColumnCache {
                text_version: self.text_version,
                mode: self.display_mode,
                columns: HashMap::new(),
            });
        }
        let cache = self.display_column_cache.as_mut().expect("initialized above");
        let columns = cache.columns.entry(line).or_insert_with(|| {
            display_line(&self.current_doc.lines[line], self.display_mode)
                .into_iter()
                .map(|cell| cell.source_end)
                .collect()
        });
        let mut lo = 0usize;
        let mut hi = columns.len();
        while lo < hi {
            let mid = (lo + hi) >> 1;
            if columns[mid] <= source_col {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn handle_input_key(&mut self, key: &Key) {
        if key.name == "escape" {
            self.mode = Mode::Normal;
            self.input.clear();
            self.search_anchor = None;
            if self.query.is_empty() {
                self.matches.clear();
            }
            if self.cursor_on {
                self.ensure_cursor_visible();
            }
            return;
        }
        if key.name == "ctrl-s" {
            if self.mode == Mode::Search {
                self.step_match(true);
            }
            return;
        }
        if key.name == "enter" {
            if self.mode == Mode::Search {
                self.query = self.input.clone();
                if self.search_anchor.is_some() || self.cursor_on {
                    self.place_cursor_at_match();
                } else {
                    self.run_search(true);
                }
            } else {
                let target_name = self.input.trim().to_owned();
                self.lookup_definition(&target_name);
            }
            self.mode = Mode::Normal;
            self.input.clear();
            self.search_anchor = None;
            return;
        }
        if key.name == "backspace" {
            self.input.pop();
            if self.mode == Mode::Search {
                self.query = self.input.clone();
                self.refresh_search_matches();
            }
            return;
        }
        if key.name == "paste" {
            if let Some(ref raw) = key.text {
                let single: String = raw.chars().filter(|&c| c != '\r' && c != '\n').collect();
                if !single.is_empty() {
                    self.input.push_str(&single);
                    if self.mode == Mode::Search {
                        self.query = self.input.clone();
                        self.refresh_search_matches();
                    }
                }
            }
            return;
        }
        if let Some(ref ch) = key.ch
            && ch.chars().next().is_some_and(|c| c >= ' ')
        {
            self.input.push_str(ch);
            if self.mode == Mode::Search {
                self.query = self.input.clone();
                self.refresh_search_matches();
            }
        }
    }

    fn handle_overlay_key(&mut self, key: &Key) {
        let Some(overlay_snapshot) = self.overlay.clone() else {
            return;
        };
        let has_targets =
            overlay_snapshot.mode == PeekMode::Info && !overlay_snapshot.targets.is_empty();
        match key.name.as_str() {
            "escape" => {
                if let Some((prev_ov, prev_scroll)) = self.overlay_stack.pop() {
                    self.overlay = Some(prev_ov);
                    self.overlay_scroll = prev_scroll;
                } else {
                    self.overlay = None;
                    self.overlay_scroll = 0;
                }
            }
            "q" => self.close_overlay(),
            "Q" => self.request_quit(),
            "t" => {
                self.mode = Mode::DefLookup;
                self.input = overlay_snapshot
                    .node
                    .as_ref()
                    .and_then(|n| n.name.clone())
                    .or_else(|| self.selected_node().and_then(|n| n.name.clone()))
                    .unwrap_or_default();
            }
            "enter" => {
                if has_targets
                    && let Some(sel) = overlay_snapshot.card_sel
                    && let Some(target) = overlay_snapshot.targets.get(sel)
                {
                    if target.expand {
                        if let Some(ref node) = overlay_snapshot.node {
                            self.expand_card(node);
                        }
                    } else if target.file_path.is_some() {
                        self.push_overlay();
                        self.open_external_file(target);
                    } else if let Some(node) = self.resolve_target_node(target) {
                        self.push_overlay();
                        self.open_peek(node, false);
                    } else {
                        self.message = "Nothing to open for this reference".to_owned();
                    }
                } else {
                    self.close_overlay();
                }
            }
            "z" | "Z" => {
                if let Some(reveal) = Self::overlay_reveal_target(&overlay_snapshot) {
                    if reveal.expand {
                        return;
                    }
                    if reveal.file_path.is_some() {
                        self.push_overlay();
                        self.open_external_file(&reveal);
                    } else {
                        self.jump_to_target(&reveal);
                    }
                }
            }
            "tab" => {
                if let Some(ref mut ov) = self.overlay
                    && ov.source.is_some()
                {
                    ov.mode = match ov.mode {
                        PeekMode::Info => PeekMode::Source,
                        PeekMode::Source => PeekMode::Info,
                    };
                    ov.card_sel = None;
                    self.overlay_scroll = 0;
                }
            }
            _ => {}
        }
    }

    fn overlay_max_scroll(&self) -> usize {
        let Some(ref ov) = self.overlay else {
            return 0;
        };
        let inner_h = overlay_box(self.width, self.height).inner_h;
        Self::active_overlay_lines(ov).len().saturating_sub(inner_h)
    }

    fn handle_normal_key(&mut self, key: &Key) {
        self.message.clear();

        if key.name == "ctrl-x" && self.source.is_some() {
            self.chord = true;
            return;
        }
        if key.name == "f3" {
            self.request_save(None);
            return;
        }
        if key.alt && is_arrow_name(&key.name) {
            self.scroll_or_pan(&key.name);
            return;
        }
        if self.cursor_on {
            self.handle_edit_key(key);
            return;
        }
        if !key.alt && is_arrow_name(&key.name) {
            self.scroll_or_pan(&key.name);
            return;
        }

        let rows = self.content_rows() as isize;
        match key.name.as_str() {
            "q" | "Q" | "ctrl-c" => self.request_quit(),
            "?" => {
                let has_multi = self.commit_headers().len() > 1;
                let (title, info, static_footer) = help_overlay(has_multi);
                self.overlay = Some(PeekOverlay {
                    title,
                    info,
                    source: None,
                    mode: PeekMode::Info,
                    targets: Vec::new(),
                    card_sel: None,
                    node: None,
                    static_footer: Some(static_footer),
                    info_is_source: false,
                });
                self.overlay_scroll = 0;
            }
            "/" => {
                self.mode = Mode::Search;
                self.input.clear();
                self.search_anchor = None;
            }
            "v" | "V" => self.toggle_view_mode(),
            "e" => self.reveal_cursor(),
            "t" => {
                self.mode = Mode::DefLookup;
                self.input = self
                    .selected_node()
                    .and_then(|n| n.name.clone())
                    .unwrap_or_default();
            }
            "n" => self.step_match(true),
            "N" => self.step_match(false),
            "j" | "J" => self.scroll_to((self.top as isize) + 1),
            "k" | "K" => self.scroll_to((self.top as isize) - 1),
            "h" | "H" => {
                if self.wrap_lines() {
                    self.left = 0;
                } else {
                    let step = self.horizontal_step();
                    let max_l = self.max_left();
                    self.left = clamp(self.left.saturating_sub(step), 0, max_l);
                }
            }
            "l" => {
                if self.wrap_lines() {
                    self.left = 0;
                } else {
                    let step = self.horizontal_step();
                    let max_l = self.max_left();
                    self.left = clamp(self.left + step, 0, max_l);
                }
            }
            "space" | "pagedown" | "ctrl-f" => {
                self.scroll_to((self.top as isize) + rows - 1);
            }
            "pageup" | "ctrl-b" => {
                self.scroll_to((self.top as isize) - rows + 1);
            }
            "b" | "B" => self.toggle_blame(),
            "ctrl-d" => self.scroll_to((self.top as isize) + (rows >> 1)),
            "ctrl-u" => self.scroll_to((self.top as isize) - (rows >> 1)),
            "g" | "home" => {
                self.scroll_to(0);
                self.left = 0;
            }
            "G" | "end" => self.scroll_to(isize::MAX),
            "<" | ">" | "," | "." => self.step_header(&key.name),
            "ctrl-l" => self.perform_expand(),
            "w" | "W" => self.navigate_tree(tree_prev_sibling),
            "s" | "S" => self.navigate_tree(tree_next_sibling),
            "a" | "A" => self.navigate_tree(tree_parent),
            "d" | "D" => self.navigate_tree(tree_child),
            "tab" => self.navigate_tree(tree_pre_order_next),
            "shift-tab" => self.navigate_tree(tree_pre_order_prev),
            "enter" => {
                if let Some(node) = self.selected_node().cloned() {
                    self.open_peek(node, false);
                } else {
                    self.message =
                        "Select a node first (wasd / tab), then Enter for its info card".to_owned();
                }
            }
            "z" | "Z" => {
                if let Some(node) = self.selected_node().cloned() {
                    let start_row = self.node_start_row(&node);
                    let end_row = self.node_end_row(&node);
                    let count = self.display_count();
                    let last = self.last_top();
                    self.top = clamp(frame_top(start_row, end_row, self.height, count), 0, last);
                }
            }
            "\\" => self.cycle_line_wrapping(),
            "#" => self.cycle_line_numbers(),
            "c" => self.cycle_display_mode(),
            "C" => self.toggle_comment_only_files(),
            "f" => self.toggle_current_file(),
            "i" => self.open_jump_list(),
            "F" => self.collapse_all_files(),
            "E" => self.expand_all_files(),
            "T" => self.toggle_file_category(|f| f.is_test, "test"),
            "M" => self.toggle_file_category(|f| f.is_markdown, "Markdown"),
            "P" => self.branch_push_requested = true,
            "O" => self.settings_requested = true,
            "L" => self.land_requested = true,
            "escape" => {
                let anchor = self.wrap_lines().then(|| self.viewport_anchor());
                self.selected_index = None;
                self.query.clear();
                self.matches.clear();
                self.message.clear();
                if let Some(a) = anchor {
                    self.restore_wrapped_anchor(a);
                } else {
                    self.clamp_scroll();
                }
            }
            _ => {}
        }
    }

    fn cycle_display_mode(&mut self) {
        let anchor = self.viewport_anchor();
        let source_col = self.anchor_source_col(anchor);
        let pos = DISPLAY_MODES
            .iter()
            .position(|&m| m == self.display_mode)
            .unwrap_or(0);
        self.display_mode = DISPLAY_MODES[(pos + 1) % DISPLAY_MODES.len()];
        let fold = self.fold_plan();
        let display_col = fold
            .display_lines
            .get(anchor.folded_line)
            .map_or(0, |line| display_column_of(line, self.display_mode, source_col));
        if self.wrap_lines() {
            self.restore_wrapped_anchor(ViewportAnchor {
                display_col,
                ..anchor
            });
        } else {
            self.left = display_col;
            self.clamp_scroll();
        }
        self.message = format!("Non-printables: {}", display_mode_label(self.display_mode));
    }

    fn cycle_line_wrapping(&mut self) {
        let anchor = self.viewport_anchor();
        self.wrap_mode = match self.wrap_mode {
            WrapMode::Off => WrapMode::Hard,
            WrapMode::Hard => WrapMode::Word,
            WrapMode::Word => WrapMode::Off,
        };
        self.expansion_layout_cache = None;
        if self.wrap_lines() {
            self.left = 0;
            self.restore_wrapped_anchor(anchor);
        } else {
            self.top = anchor.folded_line;
            self.left = anchor.display_col;
            self.clamp_scroll();
        }
        self.message = format!("Line wrapping: {}", self.wrap_mode.as_str());
    }

    fn ensure_diff_for_folding(&mut self) -> bool {
        if self.fold_files().is_empty() {
            self.message = "Hiding files is only available in a diff view.".to_owned();
            return false;
        }
        true
    }

    fn fold_anchor(&mut self) -> FoldAnchor {
        let anchor = self.viewport_anchor();
        if let Some(node) = self.selected_node().cloned() {
            let folded = self.fold_plan().doc_to_display(node.start_line);
            let synthetic = self.is_doc_line_collapsed(node.start_line);
            return FoldAnchor {
                doc_line: node.start_line,
                source_col: if self.rendered_line_changes_columns(node.start_line) {
                    0
                } else {
                    node.start_col
                },
                synthetic_display_col: (synthetic && folded == anchor.folded_line)
                    .then_some(anchor.display_col),
            };
        }
        if self.is_doc_line_collapsed(anchor.doc_line) {
            return FoldAnchor {
                doc_line: anchor.doc_line,
                source_col: 0,
                synthetic_display_col: Some(anchor.display_col),
            };
        }
        let source_col = self.anchor_source_col(anchor);
        FoldAnchor {
            doc_line: anchor.doc_line,
            source_col,
            synthetic_display_col: None,
        }
    }

    fn apply_fold_change(&mut self, anchor: FoldAnchor) {
        self.mark_fold_changed();
        let folded = self.fold_plan().doc_to_display(anchor.doc_line);
        let still_synthetic = self.is_doc_line_collapsed(anchor.doc_line);
        let row = match anchor.synthetic_display_col {
            Some(col) if still_synthetic => self.folded_position_to_display(folded, col),
            _ => {
                let disp_col = self.display_col(anchor.doc_line, anchor.source_col);
                self.doc_to_display(anchor.doc_line, disp_col)
            }
        };
        let last = self.last_top();
        self.top = clamp(row, 0, last);
        self.clamp_scroll();
    }

    fn toggle_current_file(&mut self) {
        if !self.ensure_diff_for_folding() {
            return;
        }
        let files = self.fold_files();
        let line = self.fold_anchor().doc_line;
        let file = files
            .iter()
            .find(|f| line >= f.header_line && line <= f.end_line)
            .or_else(|| files.iter().find(|f| f.header_line >= line))
            .unwrap_or_else(|| &files[files.len() - 1])
            .clone();
        let anchor = FoldAnchor {
            doc_line: file.header_line,
            source_col: 0,
            synthetic_display_col: None,
        };
        self.toggle_file(&file, anchor);
    }

    fn toggle_file(&mut self, file: &DiffFileRange, anchor: FoldAnchor) {
        if self.collapsed.remove(&file.index) {
            self.message = format!("Showing {}", file.path);
        } else {
            self.collapsed.insert(file.index);
            self.message = format!("Hiding {}", file.path);
        }
        self.apply_fold_change(anchor);
    }

    fn collapse_all_files(&mut self) {
        if !self.ensure_diff_for_folding() {
            return;
        }
        let anchor = self.fold_anchor();
        let files = self.fold_files();
        let mut changed = false;
        for f in files.iter() {
            if self.collapsed.insert(f.index) {
                changed = true;
            }
        }
        if changed {
            self.apply_fold_change(anchor);
        }
        self.message = "Hid all files.".to_owned();
    }

    fn expand_all_files(&mut self) {
        if !self.ensure_diff_for_folding() {
            return;
        }
        let anchor = self.fold_anchor();
        if !self.collapsed.is_empty() {
            self.collapsed.clear();
            self.apply_fold_change(anchor);
        }
        self.message = "Showing all files.".to_owned();
    }

    fn toggle_file_category(&mut self, matches: impl Fn(&DiffFileRange) -> bool, label: &str) {
        if !self.ensure_diff_for_folding() {
            return;
        }
        let all_files = self.fold_files();
        let files: Vec<&DiffFileRange> = all_files.iter().filter(|f| matches(f)).collect();
        if files.is_empty() {
            self.message = format!("No {label} files.");
            return;
        }
        let anchor = self.fold_anchor();
        let expand = files.iter().all(|f| self.collapsed.contains(&f.index));
        let mut changed = 0usize;
        for f in files {
            if expand {
                if self.collapsed.remove(&f.index) {
                    changed += 1;
                }
            } else if self.collapsed.insert(f.index) {
                changed += 1;
            }
        }
        self.apply_fold_change(anchor);
        self.message = format!(
            "{} {changed} {label} file{}.",
            if expand { "Showing" } else { "Hid" },
            if changed == 1 { "" } else { "s" }
        );
    }

    fn toggle_comment_only_files(&mut self) {
        let flags = self.comment_only_files();
        self.toggle_file_category(
            |file| flags.get(file.index).copied().unwrap_or(false),
            "comment-only",
        );
    }

    fn comment_only_files(&mut self) -> Arc<Vec<bool>> {
        if let Some((ver, ref cached)) = self.comment_only_cache
            && ver == self.source_doc_version
        {
            return Arc::clone(cached);
        }
        let contexts = self
            .source
            .as_ref()
            .and_then(|s| s.diff_count_contexts(&self.source_doc.text))
            .unwrap_or_default();
        let files = Arc::new(comment_only_files(&self.source_doc.text, &contexts));
        self.comment_only_cache = Some((self.source_doc_version, Arc::clone(&files)));
        files
    }

    fn scroll_or_pan(&mut self, name: &str) {
        match name {
            "up" => self.scroll_to((self.top as isize) - 1),
            "down" => self.scroll_to((self.top as isize) + 1),
            "left" => {
                if self.wrap_lines() {
                    self.left = 0;
                } else {
                    let step = self.horizontal_step();
                    let max_l = self.max_left();
                    self.left = clamp(self.left.saturating_sub(step), 0, max_l);
                }
            }
            "right" => {
                if self.wrap_lines() {
                    self.left = 0;
                } else {
                    let step = self.horizontal_step();
                    let max_l = self.max_left();
                    self.left = clamp(self.left + step, 0, max_l);
                }
            }
            _ => {}
        }
    }

    fn reveal_cursor(&mut self) {
        let is_editable = self.source.as_ref().is_some_and(|s| s.editable());
        if !is_editable || self.buffer.is_none() {
            self.message = self
                .source
                .as_ref()
                .and_then(|s| s.reason())
                .unwrap_or("This view has no underlying file to edit.")
                .to_owned();
            return;
        }
        let left_rendered_view = self.set_view_mode(ViewMode::Source, false);
        let was_wrapped = self.wrap_lines();
        let anchor = was_wrapped.then(|| self.viewport_anchor());
        let top_doc = match anchor {
            Some(a) => a.doc_line,
            None => self.display_row_to_doc(self.top),
        };
        let cursor_col = match anchor {
            Some(a) if !self.is_doc_line_collapsed(top_doc) => self.anchor_source_col(a),
            _ => 0,
        };
        self.wrap_mode = WrapMode::Off;
        self.cursor_on = true;
        self.selected_index = None;
        let pictures_appear = self
            .current_doc
            .lines
            .iter()
            .any(|line| !draws_as_pictures(&line.text, self.display_mode));
        self.display_mode = DisplayMode::Pictures;
        if anchor.is_some()
            && let Some(top_line) = self.current_doc.lines.get(top_doc)
        {
            self.left = display_column_of(top_line, DisplayMode::Pictures, cursor_col);
        }
        self.clear_folds();
        self.top = top_doc;
        if let Some(ref mut b) = self.buffer {
            b.place(top_doc, cursor_col);
        }
        self.seed_highlighter();
        self.ensure_cursor_visible();

        let mut changes: Vec<&str> = Vec::new();
        if left_rendered_view {
            changes.push("source view");
        }
        if was_wrapped {
            changes.push("line wrapping turned off");
        }
        if pictures_appear {
            changes.push("non-printables shown as control pictures");
        }
        if !changes.is_empty() {
            let summary = changes.join("; ");
            let mut chars = summary.chars();
            if let Some(first) = chars.next() {
                self.message = format!("{}{} for editing.", first.to_uppercase(), chars.as_str());
            }
        }
    }

    fn mark_fold_changed(&mut self) {
        self.fold_version += 1;
        self.fold_plan_cache = None;
    }

    fn clear_folds(&mut self) {
        if self.collapsed.is_empty() {
            return;
        }
        self.collapsed.clear();
        self.mark_fold_changed();
    }

    fn seed_highlighter(&mut self) {
        let Some(ref source) = self.source else {
            self.highlighter = None;
            return;
        };
        let Some(ref buffer) = self.buffer else {
            self.highlighter = None;
            return;
        };
        self.highlighter = source.create_highlighter(
            &buffer.text(),
            Some(&self.current_doc.lines),
            Some(buffer.line_ending_provenance()),
        );
    }

    fn handle_edit_key(&mut self, key: &Key) {
        if key.alt {
            match key.name.as_str() {
                "f" | "F" => {
                    if let Some(ref mut b) = self.buffer {
                        b.move_word_forward();
                    }
                    self.after_move();
                }
                "b" | "B" => {
                    if let Some(ref mut b) = self.buffer {
                        b.move_word_backward();
                    }
                    self.after_move();
                }
                "v" => self.cursor_page(-1),
                "<" => {
                    if let Some(ref mut b) = self.buffer {
                        b.move_buffer_start();
                    }
                    self.after_move();
                }
                ">" => {
                    if let Some(ref mut b) = self.buffer {
                        b.move_buffer_end();
                    }
                    self.after_move();
                }
                "d" => {
                    if self.guard_forward_word_edit() {
                        if let Some(ref mut b) = self.buffer {
                            b.kill_word_forward();
                        }
                        self.after_edit();
                    }
                }
                "y" => {
                    if self.source.as_ref().and_then(|s| s.policy()).is_some() {
                        self.message = "Yank-pop isn't available while editing a diff.".to_owned();
                        return;
                    }
                    if let Some(ref mut b) = self.buffer {
                        b.yank_pop();
                    }
                    self.after_edit();
                }
                "l" | "L" => {
                    if self.allow_edit(false, true) {
                        if let Some(ref mut b) = self.buffer {
                            b.lowercase_word();
                        }
                        self.after_edit();
                    }
                }
                "u" | "U" => {
                    if self.allow_edit(false, true) {
                        if let Some(ref mut b) = self.buffer {
                            b.uppercase_word();
                        }
                        self.after_edit();
                    }
                }
                "c" | "C" => {
                    if self.allow_edit(false, true) {
                        if let Some(ref mut b) = self.buffer {
                            b.capitalize_word();
                        }
                        self.after_edit();
                    }
                }
                "backspace"
                    if self.guard_backward_edit() => {
                        if let Some(ref mut b) = self.buffer {
                            b.kill_word_backward();
                        }
                        self.after_edit();
                    }
                _ => {}
            }
            return;
        }

        match key.name.as_str() {
            "left" | "ctrl-b" => {
                if let Some(ref mut b) = self.buffer {
                    b.move_left();
                }
                self.after_move();
                return;
            }
            "right" | "ctrl-f" => {
                self.move_right_across_transport();
                self.after_move();
                return;
            }
            "up" | "ctrl-p" => {
                if let Some(ref mut b) = self.buffer {
                    b.move_up();
                }
                self.after_move();
                return;
            }
            "down" | "ctrl-n" => {
                if let Some(ref mut b) = self.buffer {
                    b.move_down();
                }
                self.after_move();
                return;
            }
            "home" | "ctrl-a" => {
                if let Some(ref mut b) = self.buffer {
                    b.move_line_start();
                }
                self.after_move();
                return;
            }
            "end" | "ctrl-e" => {
                if let Some(ref mut b) = self.buffer {
                    b.move_line_end();
                }
                self.after_move();
                return;
            }
            "pageup" => {
                self.cursor_page(-1);
                return;
            }
            "pagedown" | "ctrl-v" => {
                self.cursor_page(1);
                return;
            }
            "escape" => {
                self.cursor_on = false;
                self.reparse(false);
                self.ensure_cursor_visible();
                return;
            }
            "ctrl-s" => {
                self.enter_edit_search();
                return;
            }
            "ctrl-r" => {
                self.open_revert_prompt();
                return;
            }
            "ctrl-l" => {
                self.perform_expand();
                return;
            }
            "ctrl-c" => {
                self.request_quit();
                return;
            }
            "r" | "R" => {
                if self.resurrect_removed_line() {
                    return;
                }
            }
            "delete" | "ctrl-d" => {
                if self.guard_forward_edit() {
                    let end = self.current_logical_line_end();
                    if let Some(ref mut b) = self.buffer {
                        b.delete_forward_at(Some(end));
                    }
                    self.after_edit();
                }
                return;
            }
            "backspace" => {
                self.handle_backspace();
                return;
            }
            "enter" => {
                self.handle_edit_enter();
                return;
            }
            "tab" => {
                if self.allow_edit(false, true) {
                    if let Some(ref mut b) = self.buffer {
                        b.insert("  ");
                    }
                    self.after_edit();
                }
                return;
            }
            "ctrl-k" => {
                if self.guard_forward_edit() {
                    let end = self.current_logical_line_end();
                    if let Some(ref mut b) = self.buffer {
                        b.kill_line_at(Some(end));
                    }
                    self.after_edit();
                }
                return;
            }
            "ctrl-y" => {
                let multiline = self
                    .buffer
                    .as_ref()
                    .and_then(|b| b.kill_ring.first())
                    .is_some_and(|s| s.contains('\n'));
                if self.allow_edit(multiline, true) {
                    if let Some(ref mut b) = self.buffer {
                        b.yank();
                    }
                    self.after_edit();
                }
                return;
            }
            "ctrl-w" => {
                if self.guard_region_edit() {
                    if let Some(ref mut b) = self.buffer {
                        b.kill_region();
                    }
                    self.after_edit();
                }
                return;
            }
            "ctrl-`" | "ctrl-space" => {
                if let Some(ref mut b) = self.buffer {
                    b.set_mark();
                }
                self.message = "Mark set".to_owned();
                return;
            }
            "space" => {
                if self.allow_edit(false, true) {
                    if let Some(ref mut b) = self.buffer {
                        b.insert(" ");
                    }
                    self.after_edit();
                }
                return;
            }
            "paste" => {
                if let Some(ref raw) = key.text {
                    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
                    if !normalized.is_empty()
                        && self.allow_edit(normalized.contains('\n'), true)
                    {
                        self.clamp_to_logical_line();
                        for (idx, seg) in normalized.split('\n').enumerate() {
                            if idx > 0 {
                                let end = self.current_logical_line_end();
                                let suffix = self.plain_newline_suffix();
                                if let Some(ref mut b) = self.buffer {
                                    b.insert_newline_at(Some(end), suffix);
                                }
                            }
                            if !seg.is_empty()
                                && let Some(ref mut b) = self.buffer
                            {
                                b.insert(seg);
                            }
                        }
                        self.after_edit();
                    }
                }
                return;
            }
            _ => {}
        }

        if let Some(ref ch) = key.ch
            && !key.ctrl
            && ch.chars().next().is_some_and(|c| c >= ' ')
            && self.allow_edit(ch.contains('\n'), true)
        {
            if let Some(ref mut b) = self.buffer {
                b.insert(ch);
            }
            self.after_edit();
        }
    }

    fn handle_edit_enter(&mut self) {
        if self.in_message_row() {
            if self.allow_edit(false, false) {
                let indent = self
                    .source
                    .as_ref()
                    .and_then(|s| s.policy())
                    .map_or("", |p| p.message_indent())
                    .to_owned();
                if let Some(ref mut b) = self.buffer {
                    b.insert(&format!("\n{indent}"));
                }
                self.after_edit();
            }
            return;
        }
        let prefix = self
            .source
            .as_ref()
            .and_then(|s| s.policy())
            .map(|p| p.insert_prefix().to_owned());
        if let Some(prefix) = prefix {
            if self.allow_edit(false, false) {
                let Some(row) = self.buffer.as_ref().map(|b| b.row) else {
                    return;
                };
                let hunk_header = self.hunk_header_at(row);
                let start = self.edit_start().unwrap_or(1);
                let logical_end = self.current_logical_line_end();
                let (line, col, line_len) = {
                    let b = self.buffer.as_ref().expect("buffer exists");
                    (
                        b.lines.get(b.row).cloned().unwrap_or_default(),
                        b.col,
                        b.current_line_length(),
                    )
                };
                let on_context = line.starts_with(' ');
                let transport = if logical_end < line_len { "\r" } else { "" };
                if on_context && col <= start {
                    let chars: Vec<char> = line.chars().collect();
                    let s_end = start.min(chars.len());
                    let l_end = logical_end.min(chars.len()).max(s_end);
                    let protected_prefix: String =
                        chars[1.min(s_end)..s_end].iter().collect();
                    if !protected_prefix.is_empty() {
                        let content: String = chars[s_end..l_end].iter().collect();
                        if let Some(ref mut b) = self.buffer {
                            b.splice_lines(
                                row,
                                1,
                                vec![
                                    format!("-{protected_prefix}{content}{transport}"),
                                    format!("{prefix}{protected_prefix}{transport}"),
                                    format!("{prefix}{content}{transport}"),
                                ],
                                2,
                                1,
                            );
                        }
                    } else if let Some(ref mut b) = self.buffer {
                        b.splice_lines(
                            row,
                            0,
                            vec![format!("{prefix}{transport}")],
                            1,
                            start,
                        );
                    }
                    self.split_row = None;
                } else if on_context && col < logical_end {
                    self.prepare_context_edit();
                    self.split_diff_line(&prefix);
                } else if on_context {
                    if let Some(ref mut b) = self.buffer {
                        b.splice_lines(
                            row + 1,
                            0,
                            vec![format!("{prefix}{transport}")],
                            0,
                            cp_len(&prefix),
                        );
                    }
                } else {
                    self.split_diff_line(&prefix);
                }
                self.adjust_hunk_counts(0, 1, hunk_header);
                self.after_edit();
            }
        } else {
            let end = self.current_logical_line_end();
            let suffix = self.plain_newline_suffix();
            if let Some(ref mut b) = self.buffer {
                b.insert_newline_at(Some(end), suffix);
            }
            self.after_edit();
        }
    }

    fn prepare_context_edit(&mut self) {
        if self.source.as_ref().and_then(|s| s.policy()).is_none() || self.in_message_row() {
            return;
        }
        let Some(ref mut b) = self.buffer else {
            return;
        };
        let Some(line) = b.lines.get(b.row) else {
            return;
        };
        if !line.starts_with(' ') {
            return;
        }
        let content = line[1..].to_owned();
        let row = b.row;
        let col = b.col;
        if let Some(mark) = b.mark
            && mark.row == row
        {
            b.mark = Some(CursorPoint {
                row: row + 1,
                col: mark.col,
            });
        }
        b.splice_lines(
            row,
            1,
            vec![format!("-{content}"), format!("+{content}")],
            1,
            col,
        );
        self.split_row = Some(b.row);
    }

    fn split_diff_line(&mut self, prefix: &str) {
        let logical_end = self.current_logical_line_end();
        let Some(ref mut b) = self.buffer else {
            return;
        };
        let chars: Vec<char> = b.lines[b.row].chars().collect();
        let l_end = logical_end.min(chars.len());
        let transport = if l_end < chars.len() { "\r" } else { "" };
        let split = b.col.min(l_end);
        let before: String = chars[..split].iter().collect();
        let after: String = chars[split..l_end].iter().collect();
        let row = b.row;
        b.splice_lines(
            row,
            1,
            vec![
                format!("{before}{transport}"),
                format!("{prefix}{after}{transport}"),
            ],
            1,
            cp_len(prefix),
        );
    }

    fn can_resurrect_removed_line(&self) -> bool {
        let Some(pol) = self.source.as_ref().and_then(|s| s.policy()) else {
            return false;
        };
        let Some(ref b) = self.buffer else {
            return false;
        };
        b.lines
            .get(b.row)
            .is_some_and(|line| line.starts_with('-'))
            && pol.region_kind(&b.lines, b.row) == Some(EditRegionKind::Removed)
    }

    fn resurrect_removed_line(&mut self) -> bool {
        if !self.can_resurrect_removed_line() {
            return false;
        }
        let target_row = self.buffer.as_ref().expect("checked").row;
        let parsed = self.parsed_hunk_at(target_row);
        let hunk_header = parsed.as_ref().map(|p| p.hunk.header_line);
        let line = self.buffer.as_ref().expect("checked").lines[target_row].clone();
        let old_has_utf8_bom = parsed
            .as_ref()
            .and_then(|p| p.model.lines.get(target_row))
            .and_then(|dl| dl.old_line)
            == Some(0)
            && line.chars().nth(1) == Some('\u{FEFF}');
        let new_has_utf8_bom = self
            .source
            .as_ref()
            .and_then(|s| s.policy())
            .and_then(|pol| {
                let b = self.buffer.as_ref().expect("checked");
                pol.has_utf8_bom(&b.lines, target_row)
            })
            == Some(true);
        let carries_new_utf8_bom = new_has_utf8_bom
            && parsed.as_ref().is_some_and(|p| {
                self.new_side_insertion_line(&p.model, &p.hunk, target_row) == 0
            });
        let new_side_bom = if carries_new_utf8_bom {
            parsed
                .as_ref()
                .and_then(|p| self.new_side_bom_carrier(&p.model, &p.hunk))
        } else {
            None
        };
        assert!(
            self.adjust_hunk_counts(0, 1, hunk_header),
            "the hunk header of a resurrectable line did not parse"
        );
        let decoded_content: String = line
            .chars()
            .skip(if old_has_utf8_bom { 2 } else { 1 })
            .collect();
        let new_content = if carries_new_utf8_bom {
            format!("\u{FEFF}{decoded_content}")
        } else {
            decoded_content
        };
        let context = old_has_utf8_bom == carries_new_utf8_bom;
        if let Some(ref mut b) = self.buffer {
            let replacement = if context {
                vec![format!(" {new_content}")]
            } else {
                vec![line, format!("+{new_content}")]
            };
            b.splice_lines(
                target_row,
                1,
                replacement,
                usize::from(!context),
                1 + usize::from(carries_new_utf8_bom),
            );
            if let Some(bom_row) = new_side_bom {
                let carrier_row =
                    bom_row + usize::from(!(context || bom_row < target_row));
                let carrier = b.lines.get(carrier_row).cloned();
                if let Some(ref c) = carrier {
                    if c.starts_with('+') {
                        let stripped: String = c.chars().skip(2).collect();
                        b.lines[carrier_row] = format!("+{stripped}");
                    } else if c.starts_with(' ') {
                        let cur_row = b.row;
                        let cur_col = b.col;
                        let content: String = c.chars().skip(2).collect();
                        b.splice_lines(
                            carrier_row,
                            1,
                            vec![format!("-\u{FEFF}{content}"), format!("+{content}")],
                            0,
                            1,
                        );
                        b.place(
                            cur_row + usize::from(carrier_row < cur_row),
                            cur_col,
                        );
                    }
                }
            }
        }
        self.after_edit();
        self.message = "Resurrected the removed line.".to_owned();
        true
    }

    fn collapse_unchanged_pair(&mut self) {
        if self.source.as_ref().and_then(|s| s.policy()).is_none() {
            return;
        }
        let Some(ref mut b) = self.buffer else {
            return;
        };
        if Some(b.row) != self.split_row || b.row == 0 {
            return;
        }
        let cur = b.lines.get(b.row);
        let above = b.lines.get(b.row - 1);
        if let (Some(cur), Some(above)) = (cur, above)
            && cur.starts_with('+')
            && above.starts_with('-')
            && cur[1..] == above[1..]
        {
            let restored = format!(" {}", &cur[1..]);
            let start_row = b.row - 1;
            let col = b.col;
            b.splice_lines(start_row, 2, vec![restored], 0, col);
            self.split_row = None;
        }
    }

    fn hunk_header_at(&self, row: usize) -> Option<usize> {
        self.parsed_hunk_at(row).map(|p| p.hunk.header_line)
    }

    fn parsed_hunk_at(&self, row: usize) -> Option<ParsedHunk> {
        let b = self.buffer.as_ref()?;
        if let Some(pol) = self.source.as_ref().and_then(|s| s.policy())
            && let Some(ph) = pol.hunk_at(&b.lines, row)
        {
            return Some(ph);
        }
        let model = parse_diff(&b.text())?;
        for file in &model.files {
            for hunk in &file.hunks {
                if row > hunk.header_line && row <= hunk.end_line {
                    return Some(ParsedHunk {
                        model: model.clone(),
                        hunk: hunk.clone(),
                    });
                }
            }
        }
        None
    }

    fn new_side_bom_carrier(&self, model: &DiffModel, hunk: &DiffHunk) -> Option<usize> {
        let b = self.buffer.as_ref()?;
        for row in (hunk.header_line + 1)..=hunk.end_line {
            let Some(dl) = model.lines.get(row) else {
                continue;
            };
            if matches!(dl.kind, DiffLineKind::Ctx | DiffLineKind::Add)
                && dl.new_line == Some(0)
                && b.lines
                    .get(row)
                    .is_some_and(|line| line.chars().nth(1) == Some('\u{FEFF}'))
            {
                return Some(row);
            }
        }
        None
    }

    fn new_side_insertion_line(
        &self,
        model: &DiffModel,
        hunk: &DiffHunk,
        row: usize,
    ) -> isize {
        let mut line: isize = if hunk.new_count == 0 {
            hunk.new_start as isize
        } else {
            (hunk.new_start as isize) - 1
        };
        for candidate in (hunk.header_line + 1)..row {
            if matches!(
                model.lines.get(candidate).map(|l| l.kind),
                Some(DiffLineKind::Ctx | DiffLineKind::Add)
            ) {
                line += 1;
            }
        }
        line
    }

    fn adjust_hunk_counts(
        &mut self,
        old_delta: isize,
        new_delta: isize,
        hunk_header: Option<usize>,
    ) -> bool {
        if self.source.as_ref().and_then(|s| s.policy()).is_none()
            || (old_delta == 0 && new_delta == 0)
        {
            return false;
        }
        let Some(header) = hunk_header else {
            return false;
        };
        let Some(ref mut b) = self.buffer else {
            return false;
        };
        adjust_hunk_header_counts(&mut b.lines, header, old_delta, new_delta)
    }

    fn edit_start(&self) -> Option<usize> {
        let Some(pol) = self.source.as_ref().and_then(|s| s.policy()) else {
            return Some(0);
        };
        let b = self.buffer.as_ref()?;
        pol.edit_start(&b.lines, b.row)
    }

    fn current_logical_line_end(&self) -> usize {
        self.buffer
            .as_ref()
            .map_or(0, |b| self.logical_line_end(b.row))
    }

    fn logical_line_end(&self, row: usize) -> usize {
        let Some(ref b) = self.buffer else {
            return 0;
        };
        let line = b.lines.get(row).map_or("", String::as_str);
        let physical_end = cp_len(line);
        let ordinary_end = if line.ends_with('\r') && row + 1 < b.lines.len() {
            physical_end.saturating_sub(1)
        } else {
            physical_end
        };
        let end = self
            .source
            .as_ref()
            .and_then(|s| s.logical_end(&b.lines, row))
            .unwrap_or(ordinary_end);
        clamp(end, 0, physical_end)
    }

    fn plain_newline_suffix(&self) -> &'static str {
        let Some(ref b) = self.buffer else {
            return "";
        };
        if b.row + 1 < b.lines.len() {
            return if b.lines[b.row].ends_with('\r') {
                "\r"
            } else {
                ""
            };
        }
        if b.row > 0 {
            return if b.lines[b.row - 1].ends_with('\r') {
                "\r"
            } else {
                ""
            };
        }
        ""
    }

    fn move_right_across_transport(&mut self) {
        let logical_end = self.current_logical_line_end();
        let Some(ref mut b) = self.buffer else {
            return;
        };
        if b.col >= logical_end && logical_end < b.current_line_length() && b.row + 1 < b.lines.len()
        {
            let next_row = b.row + 1;
            b.place(next_row, 0);
            return;
        }
        b.move_right();
    }

    fn clamp_to_logical_line(&mut self) {
        let end = self.current_logical_line_end();
        if let Some(ref mut b) = self.buffer
            && b.col > end
        {
            let row = b.row;
            b.place(row, end);
        }
    }

    fn in_message_row(&self) -> bool {
        let Some(pol) = self.source.as_ref().and_then(|s| s.policy()) else {
            return false;
        };
        let Some(ref b) = self.buffer else {
            return false;
        };
        pol.region_kind(&b.lines, b.row) == Some(EditRegionKind::Message)
    }

    fn allow_edit(&mut self, multiline: bool, split: bool) -> bool {
        if self.source.as_ref().and_then(|s| s.policy()).is_none() {
            return true;
        }
        if multiline {
            self.message = MULTILINE_MSG.to_owned();
            return false;
        }
        let Some(start) = self.edit_start() else {
            self.message = self.not_editable_message();
            return false;
        };
        self.clamp_to_logical_line();
        if let Some(ref mut b) = self.buffer
            && b.col < start
        {
            let row = b.row;
            b.place(row, start);
        }
        if split {
            self.prepare_context_edit();
        }
        true
    }

    fn guard_forward_edit(&mut self) -> bool {
        if self.source.as_ref().and_then(|s| s.policy()).is_none() {
            return true;
        }
        let Some(start) = self.edit_start() else {
            self.message = self.not_editable_message();
            return false;
        };
        self.clamp_to_logical_line();
        if let Some(ref mut b) = self.buffer
            && b.col < start
        {
            let row = b.row;
            b.place(row, start);
        }
        let logical_end = self.current_logical_line_end();
        if self.buffer.as_ref().is_some_and(|b| b.col >= logical_end) {
            self.message = JOIN_MSG.to_owned();
            return false;
        }
        self.prepare_context_edit();
        true
    }

    fn guard_forward_word_edit(&mut self) -> bool {
        if self.source.as_ref().and_then(|s| s.policy()).is_none() {
            return true;
        }
        let Some(start) = self.edit_start() else {
            self.message = self.not_editable_message();
            return false;
        };
        if let Some(ref mut b) = self.buffer {
            if b.col < start {
                let row = b.row;
                b.place(row, start);
            }
            if b.word_end_forward().row != b.row {
                self.message = JOIN_MSG.to_owned();
                return false;
            }
        }
        self.prepare_context_edit();
        true
    }

    fn handle_backspace(&mut self) {
        if self.source.as_ref().and_then(|s| s.policy()).is_none() {
            let prev_end = self
                .buffer
                .as_ref()
                .and_then(|b| (b.row > 0).then(|| self.logical_line_end(b.row - 1)));
            if let Some(ref mut b) = self.buffer {
                b.delete_backward_at(prev_end);
            }
            self.after_edit();
            return;
        }
        let Some(start) = self.edit_start() else {
            self.message = self.not_editable_message();
            return;
        };
        self.clamp_to_logical_line();
        let (row, col) = self.buffer.as_ref().map_or((0, 0), |b| (b.row, b.col));
        if col > start {
            self.prepare_context_edit();
            if let Some(ref mut b) = self.buffer {
                b.delete_backward();
            }
            self.after_edit();
            return;
        }
        if self.current_logical_line_end() <= start && row > 0 {
            self.remove_diff_line(start);
            self.after_edit();
            return;
        }
        self.message = MARKER_MSG.to_owned();
    }

    fn remove_diff_line(&mut self, marker_len: usize) {
        let Some(row) = self.buffer.as_ref().map(|b| b.row) else {
            return;
        };
        let marker = self
            .buffer
            .as_ref()
            .and_then(|b| b.lines.get(row))
            .and_then(|l| l.chars().next());
        let context = marker == Some(' ')
            && self
                .source
                .as_ref()
                .and_then(|s| s.policy())
                .and_then(|pol| {
                    let b = self.buffer.as_ref().expect("checked");
                    pol.region_kind(&b.lines, row)
                })
                == Some(EditRegionKind::Hunk);
        let parsed = self.parsed_hunk_at(row);
        let hunk_header = parsed.as_ref().map(|p| p.hunk.header_line);
        let transport_width = self
            .buffer
            .as_ref()
            .map_or(0, |b| b.current_line_length().saturating_sub(self.current_logical_line_end()));
        self.transfer_protected_prefix(marker_len, parsed.as_ref());
        if context {
            if let Some(ref mut b) = self.buffer {
                let tail = b.lines[row][1..].to_owned();
                b.lines[row] = format!("-{tail}");
                b.place(row, 1);
            }
            self.adjust_hunk_counts(0, -1, hunk_header);
            return;
        }
        if let Some(ref mut b) = self.buffer {
            let previous_ending = b.line_ending_provenance()[row - 1];
            b.place(row, 0);
            b.delete_backward();
            for _ in 0..(marker_len + transport_width) {
                b.delete_forward();
            }
            let mut line_endings = b.line_ending_provenance().to_vec();
            if b.row < line_endings.len() {
                line_endings[b.row] = previous_ending;
            }
            b.set_line_ending_provenance(&line_endings);
        }
        let old_delta = if matches!(marker, Some(' ' | '-')) {
            -1
        } else {
            0
        };
        let new_delta = if matches!(marker, Some(' ' | '+')) {
            -1
        } else {
            0
        };
        self.adjust_hunk_counts(old_delta, new_delta, hunk_header);
    }

    fn transfer_protected_prefix(&mut self, marker_len: usize, parsed: Option<&ParsedHunk>) {
        let Some(parsed) = parsed else {
            return;
        };
        let Some(ref mut b) = self.buffer else {
            return;
        };
        let chars: Vec<char> = b.lines[b.row].chars().collect();
        let end = marker_len.min(chars.len());
        if end <= 1 {
            return;
        }
        let prefix: String = chars[1..end].iter().collect();
        if prefix.is_empty() {
            return;
        }
        for row in (b.row + 1)..=parsed.hunk.end_line {
            let Some(dl) = parsed.model.lines.get(row) else {
                continue;
            };
            if !matches!(dl.kind, DiffLineKind::Ctx | DiffLineKind::Add) {
                continue;
            }
            let Some(target_line) = b.lines.get(row) else {
                continue;
            };
            let marker_width = usize::from(
                dl.kind == DiffLineKind::Add || target_line.starts_with(' '),
            );
            let body: String = target_line.chars().skip(marker_width).collect();
            if dl.kind == DiffLineKind::Add {
                b.lines[row] = format!("+{prefix}{body}");
            } else {
                let cur_row = b.row;
                let cur_col = b.col;
                b.splice_lines(
                    row,
                    1,
                    vec![format!("-{body}"), format!("+{prefix}{body}")],
                    0,
                    1,
                );
                b.place(cur_row, cur_col);
            }
            return;
        }
    }

    fn guard_backward_edit(&mut self) -> bool {
        if self.source.as_ref().and_then(|s| s.policy()).is_none() {
            return true;
        }
        let Some(start) = self.edit_start() else {
            self.message = self.not_editable_message();
            return false;
        };
        self.clamp_to_logical_line();
        if let Some(ref b) = self.buffer {
            if b.col <= start {
                self.message = MARKER_MSG.to_owned();
                return false;
            }
            let destination = b.word_start_backward();
            if destination.row != b.row || destination.col < start {
                self.message = MARKER_MSG.to_owned();
                return false;
            }
        }
        self.prepare_context_edit();
        true
    }

    fn guard_region_edit(&mut self) -> bool {
        if self.source.as_ref().and_then(|s| s.policy()).is_none() {
            return true;
        }
        let logical_end = self.current_logical_line_end();
        let Some(mark) = self.buffer.as_ref().and_then(|b| b.mark) else {
            self.message = "Set the mark first (Ctrl-Space).".to_owned();
            return false;
        };
        let (row, col) = self.buffer.as_ref().map_or((0, 0), |b| (b.row, b.col));
        if mark.row != row {
            self.message = MULTILINE_MSG.to_owned();
            return false;
        }
        let Some(start) = self.edit_start() else {
            self.message = self.not_editable_message();
            return false;
        };
        if col.min(mark.col) < start {
            self.message = MARKER_MSG.to_owned();
            return false;
        }
        if col.max(mark.col) > logical_end {
            self.message = JOIN_MSG.to_owned();
            return false;
        }
        self.prepare_context_edit();
        true
    }

    fn not_editable_message(&self) -> String {
        if self.can_resurrect_removed_line() {
            return "This removed line isn't editable; press R to resurrect it.".to_owned();
        }
        if let (Some(pol), Some(b)) = (
            self.source.as_ref().and_then(|s| s.policy()),
            self.buffer.as_ref(),
        ) && let Some(msg) = pol.not_editable_message(&b.lines, b.row)
        {
            return msg;
        }
        NOT_EDITABLE_MSG.to_owned()
    }

    fn after_move(&mut self) {
        self.clamp_to_logical_line();
        self.ensure_cursor_visible();
    }

    fn after_edit(&mut self) {
        self.selected_index = None;
        self.collapse_unchanged_pair();
        self.clamp_to_logical_line();
        if self.source.is_some() && self.buffer.is_some() {
            let text = self.buffer.as_ref().expect("checked").text();
            if let Some(lines) = self.live_highlight(&text) {
                let mut updated = self.source_doc.clone();
                updated.text = text;
                updated.lines = lines;
                self.source_doc_version += 1;
                if let Some(ref sem) = self.semantics {
                    sem.notify_text_changed(&updated.text);
                }
                self.source_doc = updated.clone();
                self.show_document(updated);
                self.needs_reparse = true;
            } else {
                let parsed = {
                    let source = self.source.as_ref().expect("checked");
                    let endings = self
                        .buffer
                        .as_ref()
                        .expect("checked")
                        .line_ending_provenance();
                    source.parse(&text, Some(endings))
                };
                self.set_source_document(parsed);
                self.needs_reparse = false;
            }
        }
        self.clamp_scroll();
        self.ensure_cursor_visible();
    }

    pub fn show_message(&mut self, text: impl Into<String>) {
        self.message = text.into();
        self.transient_message = false;
    }

    pub fn begin_task(&mut self, title: impl Into<String>, abort: Box<dyn FnOnce() + Send>) {
        self.overlay = None;
        self.overlay_stack.clear();
        self.mode = Mode::TaskPrompt;
        self.task_title = title.into();
        self.task_log = TaskLog::new();
        self.task_summary.clear();
        self.continue_task(abort);
    }

    pub fn continue_task(&mut self, abort: Box<dyn FnOnce() + Send>) {
        self.task_top = None;
        self.task_retry.clear();
        self.task_summary.clear();
        self.confirmation = None;
        self.watch_log = TaskLog::new();
        self.pull_request_quit = None;
        self.abort_task = Some(AbortSlot::Active(abort));
        self.dialog_focus = -1;
    }

    fn invoke_abort(&mut self) {
        if let Some(AbortSlot::Active(abort)) = self.abort_task.take() {
            self.abort_task = Some(AbortSlot::Invoked);
            abort();
        }
    }

    pub fn append_task_output(&mut self, text: &str) {
        self.task_log.quote(text);
    }

    pub fn begin_task_step(&mut self, text: TaskText, kind: StepKind) -> EndStep {
        if kind == StepKind::Touch {
            self.key_time = 0;
        }
        self.task_log.step(text, kind)
    }

    pub fn finish_task(&mut self, summary: TaskText, retry: impl Into<String>) {
        self.task_log.stop();
        self.task_log.say(summary.clone());
        self.abort_task = None;
        self.task_summary = summary;
        self.task_retry = retry.into();
        if self.mode == Mode::TaskPrompt {
            self.dialog_focus = 0;
        }
        self.begin_pull_request_quit();
    }

    pub fn begin_watch_step(&mut self, text: TaskText, kind: StepKind) -> EndStep {
        self.watch_log.step(text, kind)
    }

    pub fn stop_pull_request_watch(&mut self, reason: TaskText) {
        self.watch_log.stop();
        let mut parts = vec![TaskPart::Words(
            "Not watching for the pull request: ".to_owned(),
        )];
        parts.extend(reason);
        self.watch_log.say(say(parts));
    }

    pub fn task_spinning(&self) -> bool {
        self.task_dialog_up() && TaskLog::spinning(&[&self.task_log, &self.watch_log])
    }

    pub fn key_frame_delay(&self) -> Option<u64> {
        self.security_key()?;
        self.task_log.key_frame_delay(self.key_time)
    }

    pub fn highlighting(&self) -> bool {
        self.highlight_progress.is_some()
    }

    pub fn advance_spinner(&mut self) {
        self.spinner_frame = self.spinner_frame.wrapping_add(1);
    }

    pub fn advance_key(&mut self) {
        self.key_time += self.key_frame_delay().unwrap_or(0);
    }

    pub fn show_highlight_progress(&mut self, fraction: Option<f64>) {
        self.highlight_progress = fraction;
    }

    pub fn quit_for_pull_request(&mut self, url: impl Into<String>, delay: u64) {
        if self.mode != Mode::TaskPrompt {
            return;
        }
        self.pull_request_quit = Some(PullRequestQuit {
            url: url.into(),
            delay,
        });
        self.watch_log.complete();
        if self.abort_task.is_none() {
            self.begin_pull_request_quit();
        }
    }

    pub fn pull_request_quit_pending(&self) -> bool {
        self.pull_request_quit_delay().is_some()
    }

    pub fn pull_request_quit_delay(&self) -> Option<u64> {
        if self.mode == Mode::TaskPrompt && self.abort_task.is_none() {
            self.pull_request_quit.as_ref().map(|q| q.delay)
        } else {
            None
        }
    }

    pub fn complete_pull_request_quit(&mut self) {
        if self.pull_request_quit_pending() {
            self.do_quit_for_pull_request();
        }
    }

    pub fn exit_message(&self) -> Option<&str> {
        if self.quit {
            self.pull_request_quit.as_ref().map(|q| q.url.as_str())
        } else {
            None
        }
    }

    pub fn open_settings(&mut self, settings: ViewSettings) {
        self.overlay = None;
        self.overlay_stack.clear();
        self.mode = Mode::SettingsPrompt;
        self.message.clear();
        let selected = PULL_REQUEST_TOOLS
            .iter()
            .position(|&t| t == settings.pull_request_tool)
            .unwrap_or(0);
        let touch_edit = LineEdit::new(&settings.touch_gate_token);
        let relay_edit = LineEdit::new(&settings.webhook_relay);
        let quit_on = settings.quit_on_pull_request;
        let quit_delay = settings.quit_delay;
        self.settings_draft = Some(SettingsDraft {
            shown: settings,
            pull_request_tool: RadioButtonsState {
                label: "Pull requests".to_owned(),
                hotkey: "p".to_owned(),
                buttons: pull_request_tool_buttons(),
                selected,
            },
            touch_gate_token: InputLineState {
                label: "Name of the touch-gate token".to_owned(),
                hotkey: "n".to_owned(),
                edit: touch_edit,
            },
            quit_on_pull_request: CheckBoxState {
                label: "Quit when the pull request opens or merges".to_owned(),
                hotkey: "q".to_owned(),
                checked: quit_on,
            },
            quit_delay: SliderState {
                label: "Delay before quitting".to_owned(),
                hotkey: "d".to_owned(),
                stops: &QUIT_DELAYS,
                value: quit_delay,
            },
            webhook_relay: InputLineState {
                label: "Webhook relay (host:port)".to_owned(),
                hotkey: "w".to_owned(),
                edit: relay_edit,
            },
        });
        self.dialog_focus = 0;
    }

    pub fn confirm_land(&mut self, request: MergeRequest) {
        let page = pull_request_url(&request.repository, request.number);
        let short_sha: String = request.sha.chars().take(12).collect();
        let mut parts = merge_verb(request.method);
        parts.push(TaskPart::Words(" pull request ".to_owned()));
        parts.extend(pull_request(request.number, page));
        parts.push(TaskPart::Words(" of ".to_owned()));
        parts.push(TaskPart::Name(request.repository.clone()));
        parts.push(TaskPart::Words(",\nif its head is still ".to_owned()));
        parts.push(TaskPart::Name(short_sha));
        parts.push(TaskPart::Words("?".to_owned()));
        self.ask(
            say(parts),
            DialogButton::new("Merge", "m", DialogButtonKind::Normal),
            ConfirmationAction::Land(request),
        );
    }

    pub fn confirm_push(&mut self, question: TaskText) {
        self.ask(
            question,
            DialogButton::new("Push", "u", DialogButtonKind::Normal),
            ConfirmationAction::Push,
        );
    }

    fn ask(&mut self, question: TaskText, button: DialogButton, action: ConfirmationAction) {
        if self.mode != Mode::TaskPrompt || self.abort_task.is_none() {
            return;
        }
        self.abort_task = None;
        self.confirmation = Some(Confirmation { button, action });
        self.task_log.stop();
        self.task_log.say(question);
        self.dialog_focus = -1;
    }

    pub fn show_task_end(&mut self) {
        self.task_top = None;
    }

    pub fn expire_message(&mut self) {
        if !self.transient_message {
            return;
        }
        self.transient_message = false;
        self.message.clear();
    }

    fn live_highlight(&mut self, text: &str) -> Option<Vec<Line>> {
        if let Some(ref mut hl) = self.highlighter {
            return Some(hl.update(text).to_vec());
        }
        self.source.as_ref().and_then(|s| s.highlight(text))
    }

    pub fn reparse(&mut self, force: bool) {
        if self.source.is_none() || self.buffer.is_none() || !(self.needs_reparse || force) {
            return;
        }
        let selected = self.selected_node().cloned();
        let parsed = {
            let source = self.source.as_ref().expect("checked");
            let buffer = self.buffer.as_ref().expect("checked");
            let text = buffer.text();
            let chosen = if text == self.source_doc.text {
                self.source_doc.text.as_str()
            } else {
                text.as_str()
            };
            source.parse(chosen, Some(buffer.line_ending_provenance()))
        };
        self.set_source_document(parsed);
        self.reselect(selected.as_ref(), |line| line);
        self.needs_reparse = false;
        if self.mode == Mode::JumpList {
            self.rebuild_jump_entries();
        }
        if self.cursor_on {
            self.seed_highlighter();
        } else {
            self.highlighter = None;
        }
        self.clamp_scroll();
        if self.cursor_on {
            self.ensure_cursor_visible();
        }
    }

    fn cursor_page(&mut self, dir: isize) {
        let step = self.content_rows().saturating_sub(1).max(1) as isize;
        if let Some(ref mut b) = self.buffer {
            b.move_rows(dir * step);
        }
        let max_t = max_top(self.current_doc.lines.len(), self.height);
        self.top = signed_clamp((self.top as isize) + dir * step, max_t);
        self.ensure_cursor_visible();
    }

    fn ensure_cursor_visible(&mut self) {
        let Some((row, col, char_end)) = self
            .buffer
            .as_ref()
            .map(|b| (b.row, b.col, b.character_end()))
        else {
            return;
        };
        let rows = self.content_rows();
        if row < self.top {
            self.top = row;
        } else if row >= self.top + rows {
            self.top = (row + 1).saturating_sub(rows);
        }
        self.top = clamp(
            self.top,
            0,
            max_top(self.current_doc.lines.len(), self.height),
        );
        let cw = self.content_width();
        let folded = self.doc_to_folded(row);
        let fold = self.fold_plan();
        let (disp_col, last) = match fold.display_lines.get(folded) {
            Some(line) => {
                let c = display_column_of(line, self.display_mode, col);
                let l = c.max(
                    display_column_of(line, self.display_mode, char_end).saturating_sub(1),
                );
                (c, l)
            }
            None => (0, 0),
        };
        if disp_col < self.left {
            self.left = disp_col;
        } else if last >= self.left + cw {
            self.left = (last + 1).saturating_sub(cw);
        }
        let max_l = self.max_left();
        self.left = clamp(self.left, 0, max_l);
    }

    fn content_width(&mut self) -> usize {
        let blame_shown = self.blame_shown();
        let gutter = self.gutter_width();
        let guide = usize::from(self.selected_node().is_some());
        let margin = if self.has_diff_margin() {
            DIFF_MARGIN_WIDTH
        } else {
            0
        };
        let fitted = fit_view_layout(
            self.width
                .saturating_sub(blame_column_width(self.width, blame_shown)),
            gutter,
            guide,
            margin,
            self.wrap_lines(),
        );
        fitted.content_width + fitted.margin_width
    }

    fn active_diff_annotations(&mut self) -> Vec<DiffAnnotation> {
        if self.mode != Mode::Normal
            || self.overlay.is_some()
            || self.cursor_on
            || self.chord
            || !self.supports_expand()
        {
            return Vec::new();
        }
        match self.expand_offer() {
            ExpandStatus::Offered(offer) => self.display_diff_annotations(Some(&offer)),
            ExpandStatus::Blocked(_) | ExpandStatus::None => Vec::new(),
        }
    }

    fn max_display_width(&mut self) -> usize {
        let fold = self.fold_plan();
        if let Some((t_ver, f_ver, mode, width)) = self.max_display_width_cache
            && t_ver == self.text_version
            && f_ver == self.fold_version
            && mode == self.display_mode
        {
            return width;
        }
        let width = fold
            .display_lines
            .iter()
            .map(|l| display_width(l, self.display_mode))
            .max()
            .unwrap_or(0);
        self.max_display_width_cache =
            Some((self.text_version, self.fold_version, self.display_mode, width));
        width
    }

    fn line_content_width(
        &mut self,
        folded_line: usize,
        annotations: &[DiffAnnotation],
        content_width: usize,
    ) -> usize {
        let annotation_width = annotations
            .iter()
            .find(|item| item.line == folded_line)
            .map_or(0, |a| {
                diff_annotation_decoration(a.kind, content_width, true).first_width
            });
        let totals_width = if folded_line == 0 {
            self.corner_totals_width()
        } else {
            0
        };
        content_width
            .saturating_sub(annotation_width + totals_width)
            .max(1)
    }

    fn max_left(&mut self) -> usize {
        let annotations = self.active_diff_annotations();
        self.max_left_for(&annotations)
    }

    fn max_left_for(&mut self, annotations: &[DiffAnnotation]) -> usize {
        if !self.has_diff_margin() {
            return self.max_display_width();
        }
        let content_width = self.content_width();
        let mut width = self.max_display_width().saturating_sub(content_width);
        let fold = self.fold_plan();
        let mut constrained: HashSet<usize> = annotations.iter().map(|a| a.line).collect();
        if self.corner_totals_width() > 0 {
            constrained.insert(0);
        }
        for line_idx in constrained {
            if let Some(line) = fold.display_lines.get(line_idx) {
                let avail = self.line_content_width(line_idx, annotations, content_width);
                width = width.max(display_width(line, self.display_mode).saturating_sub(avail));
            }
        }
        width
    }

    fn horizontal_step(&mut self) -> usize {
        if !self.has_diff_margin() {
            return HORIZONTAL_STEP;
        }
        let annotations = self.active_diff_annotations();
        let cw = self.content_width();
        let mut width = self.line_content_width(0, &annotations, cw);
        for annotation in &annotations {
            width = width.min(self.line_content_width(annotation.line, &annotations, cw));
        }
        width.clamp(1, HORIZONTAL_STEP)
    }

    fn reveal_column(&mut self, doc_line: usize, col: usize) {
        if self.wrap_lines() {
            return;
        }
        let folded = self.doc_to_folded(doc_line);
        let annotations = self.active_diff_annotations();
        let cw = self.content_width();
        let width = self.line_content_width(folded, &annotations, cw);
        if col >= self.left && col < self.left + width {
            return;
        }
        let leading = width.saturating_sub(1).min(4);
        let max_l = self.max_left();
        self.left = clamp(col.saturating_sub(leading), 0, max_l);
    }

    fn has_diff_margin(&mut self) -> bool {
        !self.cursor_on && self.supports_expand()
    }

    fn cycle_line_numbers(&mut self) {
        let anchor = self.wrap_lines().then(|| self.viewport_anchor());
        self.line_number_mode = match self.line_number_mode {
            LineNumberMode::Off => LineNumberMode::Input,
            LineNumberMode::Input => LineNumberMode::File,
            LineNumberMode::File => LineNumberMode::Off,
        };
        if let Some(a) = anchor {
            self.restore_wrapped_anchor(a);
        } else {
            self.clamp_scroll();
        }
        let label = match self.line_number_mode {
            LineNumberMode::Off => "off",
            LineNumberMode::Input => "input position",
            LineNumberMode::File => "file / message line",
        };
        self.message = format!("Line numbers: {label}");
    }

    fn gutter_width(&mut self) -> usize {
        if self.line_number_mode == LineNumberMode::Off {
            return 0;
        }
        let max_num = self
            .gutter_numbers()
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(0);
        (max_num.max(1).to_string().len() + 1).max(4)
    }

    fn gutter_numbers(&mut self) -> Vec<Option<usize>> {
        let plan = self.fold_plan();
        let rows = plan.display_lines.len();
        let file_nums = if self.line_number_mode == LineNumberMode::File {
            self.file_line_numbers()
        } else {
            None
        };
        (0..rows)
            .map(|r| {
                let doc_line = plan.display_to_doc(r);
                match file_nums {
                    Some(ref nums) => nums.get(doc_line).copied().flatten(),
                    None => Some(doc_line + 1),
                }
            })
            .collect()
    }

    fn file_line_numbers(&mut self) -> Option<Arc<Vec<Option<usize>>>> {
        if let Some((ver, ref cached)) = self.file_line_cache
            && ver == self.text_version
        {
            return cached.clone();
        }
        let computed = self.compute_file_line_numbers().map(Arc::new);
        self.file_line_cache = Some((self.text_version, computed.clone()));
        computed
    }

    fn compute_file_line_numbers(&self) -> Option<Vec<Option<usize>>> {
        if !self.source.as_ref().is_some_and(|s| s.is_diff()) {
            return None;
        }
        let texts: Vec<&str> = self
            .current_doc
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect();
        let mut out = vec![None; texts.len()];
        if let Some(model) = parse_diff(&self.current_doc.text) {
            for (i, dl) in model.lines.iter().enumerate() {
                if i >= out.len() {
                    break;
                }
                if let Some(nl) = dl.new_line {
                    out[i] = Some(nl + 1);
                }
            }
        }
        for m in find_commit_messages(&texts) {
            for (offset, slot) in out
                .iter_mut()
                .skip(m.start)
                .take(m.end.saturating_sub(m.start) + 1)
                .enumerate()
            {
                *slot = Some(offset + 1);
            }
        }
        Some(out)
    }

    fn toggle_blame(&mut self) {
        if !self.blame_on
            && !self
                .blame_targets_cached()
                .is_some_and(|targets| targets.iter().any(Option::is_some))
        {
            self.message = "No line here can be blamed".to_owned();
            return;
        }
        let anchor = self.wrap_lines().then(|| self.viewport_anchor());
        self.blame_on = !self.blame_on;
        if let Some(a) = anchor {
            self.restore_wrapped_anchor(a);
        }
        let shown = self.blame_shown();
        self.message = if !self.blame_on {
            "Blame off".to_owned()
        } else if shown {
            if self
                .blame_targets_in_view()
                .iter()
                .any(Option::is_some)
            {
                "Blame on".to_owned()
            } else {
                "Blame on; no line in view can be blamed".to_owned()
            }
        } else if blame_column_width(self.width, true) == 0 {
            "Blame on; the screen is too narrow to show it".to_owned()
        } else {
            "Blame on; it shows in the source view".to_owned()
        };
    }

    fn blame_shown(&mut self) -> bool {
        if !self.blame_on || blame_column_width(self.width, true) == 0 {
            return false;
        }
        let topology_ok = self.view_mode == ViewMode::Source
            || self
                .source
                .as_ref()
                .is_some_and(|s| s.render_line_topology() != RenderLineTopology::Independent);
        topology_ok && self.blame_targets_cached().is_some()
    }

    fn blame_targets_cached(&mut self) -> Option<Arc<Vec<Option<BlameTarget>>>> {
        let source = self.source.as_ref()?;
        if let Some(ref cache) = self.blame_target_cache
            && cache.source_version == self.source_version
            && cache.source_doc_version == self.source_doc_version
            && cache.baseline_version == self.baseline_version
        {
            return cache.targets.clone();
        }
        let text = self.source_doc.text.as_str();
        let baseline = self
            .buffer
            .as_ref()
            .map_or(text, |b| b.baseline());
        let targets = source.blame_targets(text, baseline).map(Arc::new);
        self.blame_target_cache = Some(BlameTargetCache {
            source_version: self.source_version,
            source_doc_version: self.source_doc_version,
            baseline_version: self.baseline_version,
            targets: targets.clone(),
        });
        targets
    }

    fn blame_column(&mut self) -> Option<BlameView> {
        if !self.blame_shown() {
            return None;
        }
        let targets = self.blame_targets_in_view();
        let lines: Vec<Option<BlameLine>> = targets
            .into_iter()
            .map(|target| target.and_then(|t| self.blame_for(&t)))
            .collect();
        Some(BlameView {
            lines,
            now: (self.now)(),
        })
    }

    fn blame_targets_in_view(&mut self) -> Vec<Option<BlameTarget>> {
        let Some(targets) = self.blame_targets_cached() else {
            return Vec::new();
        };
        let top_doc = self.display_row_to_doc(self.top);
        let first = self.doc_to_folded(top_doc);
        let bot_doc = self.display_row_to_doc(self.top + self.content_rows() - 1);
        let last = self.doc_to_folded(bot_doc);
        let plan = self.fold_plan();
        (0..plan.display_lines.len())
            .map(|row| {
                if row >= first && row <= last {
                    targets.get(plan.display_to_doc(row)).cloned().flatten()
                } else {
                    None
                }
            })
            .collect()
    }

    fn blame_for(&mut self, target: &BlameTarget) -> Option<BlameLine> {
        let key = blame_key(&target.request);
        if self.blame_failures.contains(&key) {
            return None;
        }
        let current = self.blames.get(&key).is_some_and(|entry| {
            blame_request_contents(&entry.load.request) == blame_request_contents(&target.request)
        });
        let needs_load = match self.blames.get(&key) {
            None => true,
            Some(entry) => !current && entry.lines.is_some(),
        };
        if needs_load {
            let id = self.next_blame_id;
            self.next_blame_id += 1;
            let load = BlameLoad {
                id,
                request: target.request.clone(),
            };
            self.blames.insert(
                key,
                BlameEntry {
                    load: load.clone(),
                    lines: None,
                },
            );
            self.blame_wanted.push(load);
            return None;
        }
        if !current {
            return None;
        }
        let line = self
            .blames
            .get(&key)
            .and_then(|e| e.lines.as_ref())
            .and_then(|ls| ls.get(target.line))?;
        if let Some(ref expected) = target.text
            && without_transport_cr(&line.text) != without_transport_cr(expected)
        {
            return None;
        }
        Some(line.clone())
    }

    pub fn take_blame_loads(&mut self) -> Vec<BlameLoad> {
        std::mem::take(&mut self.blame_wanted)
    }

    pub fn finish_blame_load(&mut self, load: &BlameLoad, lines: Vec<BlameLine>) {
        let key = blame_key(&load.request);
        if let Some(entry) = self.blames.get_mut(&key)
            && entry.load.id == load.id
        {
            entry.lines = Some(lines);
        }
    }

    pub fn fail_blame_load(&mut self, load: &BlameLoad, reason: &str) {
        let key = blame_key(&load.request);
        if self.blames.get(&key).is_none_or(|e| e.load.id != load.id) {
            return;
        }
        self.blames.remove(&key);
        self.blame_failures.insert(key);
        if self.blame_on {
            self.message = format!("Blame: {reason}");
        }
    }

    fn handle_chord(&mut self, key: &Key) {
        self.chord = false;
        self.message.clear();
        match key.name.as_str() {
            "ctrl-s" => {
                self.request_save(None);
            }
            "ctrl-c" => self.request_quit(),
            "ctrl-f" => self.open_file_picker(),
            _ => {
                self.message = format!("C-x {}: unbound", key.name);
            }
        }
    }

    fn request_save(&mut self, target: Option<SaveTarget>) -> bool {
        let (Some(source), Some(buffer)) = (self.source.as_ref(), self.buffer.as_mut()) else {
            self.message = "Nothing to save.".to_owned();
            return false;
        };
        if !source.editable() {
            self.message = source.reason().unwrap_or("This view is read-only.").to_owned();
            return false;
        }
        let baseline = buffer.baseline().to_owned();
        let current = buffer.text();
        if !buffer.dirty() {
            self.message = "Saved 0 files".to_owned();
            return true;
        }
        let amend = source.pending_amend(&baseline, &current);
        if amend.is_some() && target.is_none() {
            self.mode = Mode::AmendPrompt;
            self.focus_default_button();
            self.message.clear();
            return false;
        }
        if let Some(ref am) = amend
            && target == Some(SaveTarget::Amend)
            && am.subject.trim().is_empty()
        {
            self.message = "Refusing to amend: the commit message would be empty.".to_owned();
            return false;
        }
        let options = (target == Some(SaveTarget::Workspace)).then_some(SaveOptions {
            amend_commit: Some(false),
        });
        match source.save(
            &current,
            buffer.line_ending_provenance(),
            Some(&baseline),
            options,
        ) {
            Ok(msg) => {
                self.message = msg;
                let saved_baseline = source.baseline_after_save(&baseline, &current, options);
                buffer.set_baseline(saved_baseline);
                self.baseline_version += 1;
                self.blames.clear();
                self.blame_failures.clear();
                self.blame_target_cache = None;
                self.room_cache = None;
                if let Some(refreshed) = source.line_ending_provenance(&current) {
                    let retained = buffer.line_ending_provenance().to_vec();
                    let merged: Vec<Option<LineEndingProvenance>> = (0..buffer.lines.len())
                        .map(|i| {
                            refreshed
                                .get(i)
                                .copied()
                                .flatten()
                                .or_else(|| retained.get(i).copied().flatten())
                        })
                        .collect();
                    buffer.set_line_ending_provenance(&merged);
                }
                if target == Some(SaveTarget::Workspace) && buffer.dirty() {
                    self.message.push_str("; commit message remains unsaved");
                }
                true
            }
            Err(err) => {
                self.message = format!("Save failed: {err}");
                false
            }
        }
    }

    fn apply_amend_button(&mut self, button: &DialogButton) {
        if button.hotkey == "a" || button.hotkey == "s" {
            let target = if button.hotkey == "a" {
                SaveTarget::Amend
            } else {
                SaveTarget::Workspace
            };
            let ok = self.request_save(Some(target));
            self.mode = Mode::Normal;
            self.edited_files.clear();
            let still_dirty = self.buffer.as_ref().is_some_and(EditBuffer::dirty);
            if ok && self.save_prompt_then == Some(SavePromptThen::Quit) && !still_dirty {
                self.quit = true;
            }
            self.save_prompt_then = None;
        } else if button.kind == DialogButtonKind::Cancel {
            self.mode = Mode::Normal;
            self.save_prompt_then = None;
            self.edited_files.clear();
            self.message = "Save cancelled.".to_owned();
        }
    }

    fn request_quit(&mut self) {
        self.pull_request_quit = None;
        if self.buffer.as_ref().is_some_and(EditBuffer::dirty) {
            self.close_overlay();
            self.mode = Mode::SavePrompt;
            self.save_prompt_then = Some(SavePromptThen::Quit);
            self.edited_files = self.compute_edited_files();
            self.focus_default_button();
            self.message.clear();
        } else {
            self.quit = true;
        }
    }

    fn compute_edited_files(&self) -> Vec<String> {
        let (Some(source), Some(buffer)) = (self.source.as_ref(), self.buffer.as_ref()) else {
            return Vec::new();
        };
        if let Some(labels) = source.dirty_labels(buffer.baseline(), &buffer.text()) {
            return labels;
        }
        source
            .label()
            .map_or_else(Vec::new, |lbl| vec![lbl.to_owned()])
    }

    pub fn request_quit_from_signal(&mut self) -> bool {
        if self.mode == Mode::TaskPrompt && self.abort_task.is_some() {
            self.invoke_abort();
            return true;
        }
        if self.pull_request_quit_pending() {
            self.do_quit_for_pull_request();
            return !self.quit;
        }
        if self.mode == Mode::SavePrompt {
            return false;
        }
        let will_prompt = self.buffer.as_ref().is_some_and(EditBuffer::dirty);
        self.request_quit();
        will_prompt
    }

    fn handle_dialog_key(
        &mut self,
        key: &Key,
        before_button_action: Option<&mut dyn FnMut(PushedFrame)>,
    ) {
        let Some(dialog) = self.prompt_dialog() else {
            return;
        };
        let n = dialog.fields.len() + dialog.buttons.len();
        if n == 0 {
            return;
        }
        if key.name == "tab" {
            let next = if self.dialog_focus < 0 {
                0
            } else {
                ((self.dialog_focus as usize) + 1) % n
            };
            self.move_dialog_focus(next as isize);
            return;
        }
        if key.name == "shift-tab" {
            let next = if self.dialog_focus < 0 {
                n - 1
            } else {
                ((self.dialog_focus as usize) + n - 1) % n
            };
            self.move_dialog_focus(next as isize);
            return;
        }

        let index = if key.name == "enter"
            || key.name == "space"
            || key.ch.as_deref() == Some(" ")
        {
            dialog.focus
        } else if key.name == "escape" {
            dialog
                .buttons
                .iter()
                .position(|b| b.kind == DialogButtonKind::Cancel)
        } else {
            self.press_shortcut(&dialog, key, before_button_action);
            return;
        };

        if let Some(idx) = index
            && idx < dialog.buttons.len()
        {
            self.activate_button(&dialog, idx, before_button_action);
        }
    }

    fn press_shortcut(
        &mut self,
        dialog: &DialogState,
        key: &Key,
        before_button_action: Option<&mut dyn FnMut(PushedFrame)>,
    ) -> bool {
        let answers = |hotkey: &str| hotkey == key.name || hotkey == key.name.to_lowercase();

        if self.mode == Mode::SettingsPrompt
            && let Some(ref draft) = self.settings_draft
        {
            for idx in 0..5 {
                if draft.field_hotkey(idx).is_some_and(answers) {
                    self.press_field(idx);
                    return true;
                }
            }
            if let Some(btn) = draft
                .pull_request_tool
                .buttons
                .iter()
                .position(|b| answers(&b.hotkey))
            {
                self.move_dialog_focus(0);
                if let Some(ref mut d) = self.settings_draft {
                    d.pull_request_tool.selected = btn;
                }
                return true;
            }
        }

        let Some(index) = dialog.buttons.iter().position(|b| answers(&b.hotkey)) else {
            return false;
        };
        self.activate_button(dialog, index, before_button_action);
        true
    }

    fn handle_field_key(&mut self, key: &Key) -> bool {
        if self.mode != Mode::SettingsPrompt || self.dialog_focus < 0 {
            return false;
        }
        let idx = self.dialog_focus as usize;
        if idx >= 5 {
            return false;
        }
        let cols = self.input_columns();
        let Some(ref mut draft) = self.settings_draft else {
            return false;
        };
        match idx {
            0 => {
                let step: isize = match key.name.as_str() {
                    "up" | "left" => -1,
                    "down" | "right" => 1,
                    _ => 0,
                };
                let n = draft.pull_request_tool.buttons.len() as isize;
                let cur = draft.pull_request_tool.selected as isize;
                draft.pull_request_tool.selected = ((cur + step + n) % n) as usize;
                step != 0 || key.name == "space"
            }
            1 | 4 => {
                let edit = draft.input_edit_mut(idx).expect("input field");
                if edit.handle_key(key, cols) {
                    return true;
                }
                !key.alt
                    && key.name != "tab"
                    && key.name != "shift-tab"
                    && key.name != "enter"
                    && key.name != "escape"
            }
            2 => {
                if key.name != "space" {
                    return false;
                }
                draft.quit_on_pull_request.checked = !draft.quit_on_pull_request.checked;
                true
            }
            3 => {
                let stops = draft.quit_delay.stops;
                let step = |by: isize, slider: &SliderState| -> u64 {
                    let cur = nearest_stop(slider) as isize;
                    stops[signed_clamp(cur + by, stops.len() - 1)]
                };
                match key.name.as_str() {
                    "left" | "down" => {
                        draft.quit_delay.value = step(-1, &draft.quit_delay);
                        true
                    }
                    "right" | "up" => {
                        draft.quit_delay.value = step(1, &draft.quit_delay);
                        true
                    }
                    "home" => {
                        draft.quit_delay.value = stops[0];
                        true
                    }
                    "end" => {
                        draft.quit_delay.value = stops[stops.len() - 1];
                        true
                    }
                    _ => key.name == "space",
                }
            }
            _ => false,
        }
    }

    fn press_field(&mut self, index: usize) {
        self.move_dialog_focus(index as isize);
        if self.mode == Mode::SettingsPrompt
            && index == 2
            && let Some(ref mut draft) = self.settings_draft
        {
            draft.quit_on_pull_request.checked = !draft.quit_on_pull_request.checked;
        }
    }

    fn handle_click(
        &mut self,
        mouse: MouseButton,
        held: Option<HeldButton>,
        before_button_action: Option<&mut dyn FnMut(PushedFrame)>,
    ) {
        let mx = isize::try_from(mouse.x).unwrap_or(isize::MAX);
        let my = isize::try_from(mouse.y).unwrap_or(isize::MAX);
        let Some(dialog) = self.prompt_dialog() else {
            if mouse.down {
                self.select_list_entry_at(mx, my);
            }
            return;
        };
        let Some(index) = dialog_control_at(self.width, self.height, &dialog, mx, my) else {
            return;
        };
        let fields_len = dialog.fields.len();
        let control_hotkey = if index < fields_len {
            dialog_field_hotkey(&dialog.fields[index]).to_owned()
        } else if let Some(btn) = dialog.buttons.get(index - fields_len) {
            btn.hotkey.clone()
        } else {
            return;
        };

        if mouse.down {
            self.move_dialog_focus(index as isize);
            self.held = Some(HeldButton {
                mode: self.mode,
                hotkey: control_hotkey,
            });
            if self.mode == Mode::SettingsPrompt && index < fields_len {
                let cols = self.input_columns();
                match index {
                    1 | 4 => {
                        let at =
                            input_line_index_at(self.width, self.height, &dialog, index, mx, my);
                        if let Some(ref mut draft) = self.settings_draft
                            && let Some(edit) = draft.input_edit_mut(index)
                        {
                            match at {
                                None => edit.select_all(cols),
                                Some(pos) => edit.move_to(pos, cols),
                            }
                        }
                    }
                    3 => {
                        if let Some(stop) =
                            slider_stop_at(self.width, self.height, &dialog, index, mx, my)
                            && let Some(ref mut draft) = self.settings_draft
                            && let Some(&val) = draft.quit_delay.stops.get(stop)
                        {
                            draft.quit_delay.value = val;
                        }
                    }
                    _ => {}
                }
            }
        } else if Some(index) == self.index_of_held(&dialog, held.as_ref()) {
            if self.mode == Mode::SettingsPrompt && index == 2 {
                self.press_field(index);
            } else if self.mode == Mode::SettingsPrompt && index == 0 {
                if let Some(btn) = radio_button_at(self.width, self.height, &dialog, index, mx, my)
                    && let Some(ref mut draft) = self.settings_draft
                    && btn < draft.pull_request_tool.buttons.len()
                {
                    draft.pull_request_tool.selected = btn;
                }
            } else if index >= fields_len {
                self.activate_button(&dialog, index - fields_len, before_button_action);
            }
        }
    }

    fn select_list_entry_at(&mut self, x: isize, y: isize) {
        let Some(line) = overlay_line_at(self.width, self.height, self.overlay_scroll, x, y) else {
            return;
        };
        if self.mode == Mode::FilePicker && line < self.picker_entries.len() {
            self.picker_sel = line;
        } else if self.mode == Mode::JumpList && line < self.jump_entries.len() {
            self.jump_sel = line;
            self.scroll_jump_to_selection(line);
        } else {
            return;
        }
        self.message.clear();
    }

    fn index_of_held(&self, dialog: &DialogState, held: Option<&HeldButton>) -> Option<usize> {
        let held = held?;
        if held.mode != self.mode {
            return None;
        }
        for (i, f) in dialog.fields.iter().enumerate() {
            if dialog_field_hotkey(f) == held.hotkey {
                return Some(i);
            }
        }
        dialog
            .buttons
            .iter()
            .position(|b| b.hotkey == held.hotkey)
            .map(|i| dialog.fields.len() + i)
    }

    fn activate_button(
        &mut self,
        dialog: &DialogState,
        index: usize,
        before_button_action: Option<&mut dyn FnMut(PushedFrame)>,
    ) {
        self.dialog_focus = (dialog.fields.len() + index) as isize;
        let doc = self.display_doc();
        let mut view = self.view();
        let mut pushed_dialog = dialog.clone();
        pushed_dialog.focus = Some(index);
        pushed_dialog.field_focus = None;
        pushed_dialog.pushed = Some(index);
        view.dialog = Some(pushed_dialog);
        let pushed = PushedFrame { doc, view };
        self.pending_push = Some(pushed.clone());
        if let Some(cb) = before_button_action {
            cb(pushed);
        }
        let button = dialog.buttons[index].clone();
        match self.mode {
            Mode::SavePrompt => self.apply_save_button(&button),
            Mode::AmendPrompt => self.apply_amend_button(&button),
            Mode::RevertPrompt => self.apply_revert_button(&button),
            Mode::SettingsPrompt => self.apply_settings_button(&button),
            _ => self.apply_task_button(&button),
        }
    }

    fn apply_task_button(&mut self, button: &DialogButton) {
        let confirmation = self.confirmation.take();
        if self.abort_task.is_some() {
            self.invoke_abort();
        } else if let Some(conf) = confirmation {
            if button.kind != DialogButtonKind::Cancel {
                match conf.action {
                    ConfirmationAction::Land(req) => self.merge_requested = Some(req),
                    ConfirmationAction::Push => self.push_confirmed = true,
                }
            } else {
                self.close_task_dialog(false);
            }
        } else if button.hotkey == "p" {
            self.retry_requested = true;
        } else if button.hotkey == "Q" {
            self.quit_task_dialog();
        } else {
            self.close_task_dialog(false);
        }
    }

    fn quit_task_dialog(&mut self) {
        if self.pull_request_quit_pending() {
            self.do_quit_for_pull_request();
        } else {
            self.close_task_dialog(true);
        }
    }

    fn close_task_dialog(&mut self, quit: bool) {
        self.mode = Mode::Normal;
        self.message = plain_text(&self.task_summary);
        if quit {
            self.request_quit();
        }
    }

    fn begin_pull_request_quit(&mut self) {
        let Some(quit) = self.pull_request_quit.clone() else {
            return;
        };
        if quit.delay <= NO_QUIT_DELAY {
            self.complete_pull_request_quit();
            return;
        }
        self.task_top = None;
        if !self.task_summary.iter().any(|part| part.text() == quit.url) {
            let mut parts = vec![TaskPart::Words("Pull request: ".to_owned())];
            parts.extend(link(&quit.url));
            self.watch_log.say(say(parts));
        }
        let _ = self.watch_log.step_work(words("Quitting"));
    }

    fn do_quit_for_pull_request(&mut self) {
        let quit = self.pull_request_quit.clone();
        self.close_task_dialog(true);
        self.pull_request_quit = quit;
    }

    fn apply_settings_button(&mut self, button: &DialogButton) {
        let draft = self.settings_draft.take();
        self.mode = Mode::Normal;
        if button.kind == DialogButtonKind::Default
            && let Some(draft) = draft
        {
            self.settings_to_save = Some(SettingsSaveRequest {
                shown: draft.shown,
                settings: ViewSettings {
                    pull_request_tool: PULL_REQUEST_TOOLS[draft.pull_request_tool.selected],
                    touch_gate_token: draft.touch_gate_token.edit.value().trim().to_owned(),
                    quit_on_pull_request: draft.quit_on_pull_request.checked,
                    quit_delay: draft.quit_delay.value,
                    webhook_relay: draft.webhook_relay.edit.value().trim().to_owned(),
                },
            });
        }
    }

    fn apply_save_button(&mut self, button: &DialogButton) {
        if button.hotkey == "s" {
            let ok = self.request_save(None);
            if self.mode == Mode::AmendPrompt {
                return;
            }
            self.mode = Mode::Normal;
            self.edited_files.clear();
            if ok && self.save_prompt_then == Some(SavePromptThen::Quit) {
                self.quit = true;
            }
            self.save_prompt_then = None;
        } else if button.hotkey == "d" {
            self.mode = Mode::Normal;
            self.edited_files.clear();
            if self.save_prompt_then == Some(SavePromptThen::Quit) {
                self.quit = true;
            }
            self.save_prompt_then = None;
        } else if button.kind == DialogButtonKind::Cancel {
            self.mode = Mode::Normal;
            self.save_prompt_then = None;
            self.edited_files.clear();
            self.message = "Cancelled".to_owned();
        }
    }

    fn open_revert_prompt(&mut self) {
        if !self.buffer.as_ref().is_some_and(EditBuffer::dirty) {
            self.message = "Nothing to revert.".to_owned();
            return;
        }
        self.mode = Mode::RevertPrompt;
        self.focus_default_button();
        self.message.clear();
    }

    fn revert_scopes_at(&self) -> (bool, bool, bool) {
        let Some(ref b) = self.buffer else {
            return (false, false, false);
        };
        let row = b.row;
        let message = self.in_message_row();
        let mut file = false;
        let mut chunk = false;
        if let Some(model) = parse_diff(&b.text())
            && let Some(f) = model
                .files
                .iter()
                .find(|f| row >= f.header_line && row <= f.end_line)
        {
            file = true;
            chunk = f
                .hunks
                .iter()
                .any(|h| row >= h.header_line && row <= h.end_line);
        }
        (chunk, file, message)
    }

    fn apply_revert_button(&mut self, button: &DialogButton) {
        let scope = match button.hotkey.as_str() {
            "h" => Some(RevertScope::Chunk),
            "f" => Some(RevertScope::File),
            "m" => Some(RevertScope::Message),
            "a" | "y" => Some(RevertScope::All),
            _ => None,
        };
        if let Some(scope) = scope {
            self.perform_revert(scope);
            self.mode = Mode::Normal;
        } else if button.kind == DialogButtonKind::Cancel {
            self.message = "Cancelled".to_owned();
            self.mode = Mode::Normal;
        }
    }

    fn perform_revert(&mut self, scope: RevertScope) {
        let Some(result) = (match (self.source.as_ref(), self.buffer.as_ref()) {
            (Some(source), Some(buffer)) => source.revert(
                buffer.baseline(),
                &buffer.text(),
                buffer.row,
                scope,
                Some(buffer.line_ending_provenance()),
            ),
            _ => {
                self.message = "Revert isn't available here.".to_owned();
                return;
            }
        }) else {
            self.message = "Nothing to revert there.".to_owned();
            return;
        };

        let endings = result.line_endings.or_else(|| {
            self.source
                .as_ref()
                .and_then(|s| s.line_ending_provenance(&result.text))
        });
        if let Some(ref mut b) = self.buffer {
            b.set_text(
                &result.text,
                result.cursor_line,
                0,
                endings.as_deref().unwrap_or(&[]),
            );
        }
        self.split_row = None;
        self.snap_cursor_to_editable();
        if let (Some(source), Some(buffer)) = (self.source.as_ref(), self.buffer.as_ref()) {
            let parsed = source.parse(&result.text, Some(buffer.line_ending_provenance()));
            self.set_source_document(parsed);
        }
        self.needs_reparse = false;
        if self.cursor_on {
            self.seed_highlighter();
        }
        self.clamp_scroll();
        self.ensure_cursor_visible();
        self.message = match scope {
            RevertScope::All => "Reverted all edits.".to_owned(),
            other => format!("Reverted the {}.", other.as_str()),
        };
    }

    fn snap_cursor_to_editable(&mut self) {
        let Some(pol) = self.source.as_ref().and_then(|s| s.policy()) else {
            return;
        };
        let Some(ref mut b) = self.buffer else {
            return;
        };
        while b.row + 1 < b.lines.len() && pol.edit_start(&b.lines, b.row).is_none() {
            let next_row = b.row + 1;
            b.place(next_row, 0);
        }
    }

    fn perform_expand(&mut self) {
        if !self.supports_expand() || self.buffer.is_none() {
            self.message = "Expanding context isn't available here.".to_owned();
            return;
        }
        let (ref_line, up) = if self.cursor_on {
            let row = self.buffer.as_ref().expect("checked").row;
            (row, None)
        } else {
            match self.expand_offer() {
                ExpandStatus::None => {
                    self.message = "Move to a hunk's edge, then Ctrl-L to expand it.".to_owned();
                    self.transient_message = true;
                    return;
                }
                ExpandStatus::Blocked(blocked) => {
                    self.message = match blocked {
                        ExpandBlocked::Top => "Top of file.",
                        ExpandBlocked::Bottom => "Bottom of file.",
                        ExpandBlocked::Hunk => "No more context to show.",
                    }
                    .to_owned();
                    self.transient_message = true;
                    return;
                }
                ExpandStatus::Offered(offer) => {
                    if self.wrap_lines() {
                        let anns = self.display_diff_annotations(Some(&offer));
                        self.sync_wrap_decorations(&anns);
                    }
                    (offer.line, Some(offer.up))
                }
            }
        };

        let r = {
            let (Some(source), Some(buffer)) = (self.source.as_ref(), self.buffer.as_ref()) else {
                return;
            };
            source.expand_context(&buffer.text(), buffer.baseline(), ref_line, up)
        };
        let Some(r) = r else {
            self.message = "No more context to show.".to_owned();
            return;
        };

        let selected = if self.cursor_on {
            None
        } else {
            self.selected_node().cloned()
        };
        let moved = |n: usize| -> usize {
            let added = if n >= r.inserted_at { r.inserted } else { 0 };
            let sub = usize::from(r.removed_at.is_some_and(|rem| n > rem));
            (n + added).saturating_sub(sub)
        };
        let mut line_endings: Vec<Option<LineEndingProvenance>> =
            vec![None; r.text.split('\n').count()];
        let inserted_at = r
            .inserted_at
            .saturating_sub(usize::from(r.removed_at.is_some() && r.up));
        for (offset, &ending) in r.inserted_line_endings.iter().enumerate() {
            if let Some(slot) = line_endings.get_mut(inserted_at + offset) {
                *slot = ending;
            }
        }
        if let Some(ref b) = self.buffer {
            for (row, &ending) in b.line_ending_provenance().iter().enumerate() {
                if Some(row) == r.removed_at {
                    continue;
                }
                if let Some(e) = ending
                    && let Some(slot) = line_endings.get_mut(moved(row))
                {
                    *slot = Some(e);
                }
            }
        }

        let pin_doc = match r.removed_at {
            Some(rem) => {
                if r.up {
                    rem.saturating_sub(1)
                } else {
                    rem + 1
                }
            }
            None => {
                if r.up {
                    r.inserted_at.saturating_sub(1)
                } else {
                    r.inserted_at
                }
            }
        };
        let pin_row = (self.doc_to_display(pin_doc, 0) as isize) - (self.top as isize);
        let col = if self.cursor_on {
            self.buffer.as_ref().map_or(0, |b| b.col)
        } else {
            0
        };
        if let Some(ref mut b) = self.buffer {
            b.set_baseline(r.baseline.clone());
            self.baseline_version += 1;
            b.set_text(&r.text, r.cursor_line, col, &line_endings);
        }
        self.split_row = None;
        if let (Some(source), Some(buffer)) = (self.source.as_ref(), self.buffer.as_ref()) {
            let parsed = source.parse(&r.text, Some(buffer.line_ending_provenance()));
            self.set_source_document(parsed);
        }
        self.needs_reparse = false;
        self.wrap_decorations.clear();
        self.wrap_decoration_key.clear();
        self.wrap_plan_cache = None;
        self.expansion_layout_cache = None;

        if self.cursor_on {
            self.seed_highlighter();
            self.clamp_scroll();
            self.ensure_cursor_visible();
            self.report_reveal(&r);
            return;
        }

        self.reselect(selected.as_ref(), moved);
        let moved_pin = moved(pin_doc);
        if self.wrap_lines() {
            let base_plan = self.base_wrap_plan();
            let base_pin = self.doc_to_display_with_plan(moved_pin, 0, Some(&base_plan));
            let max_base_top = self.pager_last_top(base_plan.row_count);
            let base_top = signed_clamp((base_pin as isize) - pin_row, max_base_top);
            self.top = base_top;
            let next_offer = match self.expand_offer() {
                ExpandStatus::Offered(o) => Some(o),
                ExpandStatus::Blocked(_) | ExpandStatus::None => None,
            };
            let mut next_annotations = self.display_diff_annotations(next_offer.as_ref());
            let (decs, key) = self.wrap_decoration_state(&next_annotations);
            self.wrap_decorations = decs;
            self.wrap_decoration_key = key;
            self.wrap_plan_cache = None;
            let mut decorated_plan = self.wrap_plan();
            let mut decorated_top = signed_clamp(
                (self.doc_to_display_with_plan(moved_pin, 0, Some(&decorated_plan)) as isize)
                    - pin_row,
                self.pager_last_top(decorated_plan.row_count),
            );
            let visible = self.metadata_with_visible_triangle(
                &next_annotations,
                &decorated_plan,
                decorated_top,
            );
            if visible.len() != next_annotations.len() {
                next_annotations = visible;
                let (decs2, key2) = self.wrap_decoration_state(&next_annotations);
                self.wrap_decorations = decs2;
                self.wrap_decoration_key = key2;
                self.wrap_plan_cache = None;
                decorated_plan = self.wrap_plan();
                decorated_top = signed_clamp(
                    (self.doc_to_display_with_plan(moved_pin, 0, Some(&decorated_plan)) as isize)
                        - pin_row,
                    self.pager_last_top(decorated_plan.row_count),
                );
            }
            self.top = decorated_top;
            self.expansion_layout_cache = Some(ExpansionLayoutCache {
                decorated_plan,
                decorated_top: self.top,
                base_plan,
                base_top,
            });
        } else {
            let disp = self.doc_to_display(moved_pin, 0);
            let max_t = self.last_top();
            self.top = signed_clamp((disp as isize) - pin_row, max_t);
        }
        self.clamp_scroll();
        self.pending_reveal = if r.removed_at.is_some() || self.wrap_lines() {
            None
        } else {
            Some(PendingReveal {
                row: self.doc_to_display(r.inserted_at, 0),
                count: r.inserted,
                up: r.up,
            })
        };
        self.report_reveal(&r);
    }

    fn report_reveal(&mut self, r: &ExpandResult) {
        let lines = if r.revealed.from == r.revealed.to {
            format!("line {}", r.revealed.from)
        } else {
            format!("lines {}-{}", r.revealed.from, r.revealed.to)
        };
        let dir = if r.up { "above" } else { "below" };
        self.message = if r.removed_at.is_some() {
            format!("Showing {lines} {dir} — the two hunks are now one.")
        } else {
            format!("Showing {lines} {dir} the hunk.")
        };
        self.transient_message = true;
    }

    fn reselect(&mut self, node: Option<&StructureNode>, moved: impl Fn(usize) -> usize) {
        let Some(node) = node else {
            return;
        };
        let start_line = moved(node.start_line);
        self.selected_index = self.current_doc.flat_structure.iter().position(|n| {
            n.start_line == start_line
                && n.kind == node.kind
                && (node.kind == StructureKind::Hunk || n.label == node.label)
        });
    }

    fn node_on_screen_with_layout(
        &mut self,
        node: &StructureNode,
        plan: Option<&WrapPlan>,
        top: usize,
    ) -> bool {
        let in_hidden_file = self.fold_files().iter().any(|f| {
            self.collapsed.contains(&f.index)
                && node.start_line > f.header_line
                && node.start_line <= f.end_line
        });
        if in_hidden_file {
            return false;
        }
        self.node_end_row_with_plan(node, plan) >= top
            && self.node_start_row_with_plan(node, plan) < top + self.content_rows()
    }

    fn expansion_target_row(&self, top: usize) -> usize {
        top + self.content_rows().saturating_sub(1) / 4
    }

    fn expansion_layout(&mut self) -> (Option<Arc<WrapPlan>>, usize) {
        if !self.wrap_lines() {
            return (None, self.top);
        }
        let decorated = self.wrap_plan();
        let base = self.base_wrap_plan();
        if let Some(ref cache) = self.expansion_layout_cache
            && Arc::ptr_eq(&cache.decorated_plan, &decorated)
            && Arc::ptr_eq(&cache.base_plan, &base)
            && cache.decorated_top == self.top
        {
            return (Some(base), cache.base_top);
        }
        let clamped = clamp(self.top, 0, decorated.row_count.saturating_sub(1));
        let base_top = wrapped_row_at(&decorated, clamped)
            .and_then(|top_row| wrapped_row_for_position(&base, top_row.line, top_row.offset))
            .map_or(0, |r| r.row);
        self.expansion_layout_cache = Some(ExpansionLayoutCache {
            decorated_plan: decorated,
            decorated_top: self.top,
            base_plan: Arc::clone(&base),
            base_top,
        });
        (Some(base), base_top)
    }

    fn expand_room(&mut self) -> Option<Arc<HashMap<usize, HunkRoom>>> {
        if let Some((ver, ref cached)) = self.room_cache
            && ver == self.text_version
        {
            return cached.clone();
        }
        let room = self
            .source
            .as_ref()
            .and_then(|s| s.expand_room(&self.current_doc.text))
            .map(Arc::new);
        self.room_cache = Some((self.text_version, room.clone()));
        room
    }

    fn diff_metadata_lines(&mut self) -> Arc<Vec<usize>> {
        if let Some((ver, ref lines)) = self.diff_metadata_cache
            && ver == self.text_version
        {
            return Arc::clone(lines);
        }
        let mut lines = Vec::new();
        if let Some(model) = parse_diff(&self.current_doc.text) {
            for (line, dl) in model.lines.iter().enumerate() {
                if matches!(dl.kind, DiffLineKind::Meta | DiffLineKind::Hunk) {
                    lines.push(line);
                }
            }
        }
        let arc = Arc::new(lines);
        self.diff_metadata_cache = Some((self.text_version, Arc::clone(&arc)));
        arc
    }

    fn adjacent_diff_metadata_line(&mut self, expand: Option<&ExpandOffer>) -> Option<usize> {
        let expand = expand?;
        expand.marker_line?;
        let line = if expand.up {
            expand.line
        } else {
            expand.line + 1
        };
        let meta = self.diff_metadata_lines();
        meta.binary_search(&line).ok().map(|_| line)
    }

    fn display_adjacent_diff_metadata_rows(&mut self, expand: Option<&ExpandOffer>) -> Vec<usize> {
        let Some(line) = self.adjacent_diff_metadata_line(expand) else {
            return Vec::new();
        };
        if self.is_doc_line_collapsed(line) {
            return Vec::new();
        }
        let first = self.doc_to_display(line, 0);
        let last = self.doc_to_display_end(line);
        (first..=last).collect()
    }

    fn display_diff_annotations(&mut self, expand: Option<&ExpandOffer>) -> Vec<DiffAnnotation> {
        let (_, top) = self.expansion_layout();
        let Some(expand) = expand else {
            return Vec::new();
        };
        let (Some(marker_line), Some(row)) = (expand.marker_line, expand.row) else {
            return Vec::new();
        };
        if row < top || row >= top + self.content_rows() {
            return Vec::new();
        }
        if self.is_doc_line_collapsed(marker_line) {
            return Vec::new();
        }
        let fold = self.fold_plan();
        let marker = fold.doc_to_display(marker_line);
        let mut annotations = vec![DiffAnnotation {
            line: marker,
            kind: if expand.up {
                DiffAnnotationKind::ExpandUp
            } else {
                DiffAnnotationKind::ExpandDown
            },
        }];
        if let Some(metadata_line) = self.adjacent_diff_metadata_line(Some(expand))
            && !self.is_doc_line_collapsed(metadata_line)
        {
            annotations.push(DiffAnnotation {
                line: fold.doc_to_display(metadata_line),
                kind: DiffAnnotationKind::DiffMetadata,
            });
        }
        annotations
    }

    fn sync_wrap_decorations(&mut self, annotations: &[DiffAnnotation]) -> Vec<DiffAnnotation> {
        let mut visible = annotations.to_vec();
        let base_top = if self.wrap_lines() {
            self.expansion_layout().1
        } else {
            0
        };
        let anchor = self.wrap_lines().then(|| self.viewport_anchor());
        if let Some(a) = anchor {
            let (tentative_decs, _) = self.wrap_decoration_state(&visible);
            let fold = self.fold_plan();
            let cw = self.content_width();
            let plan = build_wrap_plan(
                &fold.display_lines,
                self.display_mode,
                cw,
                &tentative_decs,
                self.active_wrap_mode(),
            );
            let top = self.wrapped_top_for_anchor(a, &plan);
            visible = self.metadata_with_visible_triangle(&visible, &plan, top);
        }
        let (decs, key) = self.wrap_decoration_state(&visible);
        if key == self.wrap_decoration_key {
            return visible;
        }
        self.wrap_decorations = decs;
        self.wrap_decoration_key = key;
        self.wrap_plan_cache = None;
        if let Some(a) = anchor {
            self.restore_wrapped_anchor(a);
            let decorated_plan = self.wrap_plan();
            let base_plan = self.base_wrap_plan();
            self.expansion_layout_cache = Some(ExpansionLayoutCache {
                decorated_plan,
                decorated_top: self.top,
                base_plan,
                base_top,
            });
        }
        visible
    }

    fn wrapped_top_for_anchor(&mut self, anchor: ViewportAnchor, plan: &WrapPlan) -> usize {
        let line = clamp(
            anchor.folded_line,
            0,
            plan.first_row.len().saturating_sub(1),
        );
        let row = wrapped_row_for_position(plan, line, anchor.display_col).map_or(0, |r| r.row);
        let last = self.pager_last_top(plan.row_count);
        clamp(row, 0, last)
    }

    fn metadata_with_visible_triangle(
        &self,
        annotations: &[DiffAnnotation],
        plan: &WrapPlan,
        top: usize,
    ) -> Vec<DiffAnnotation> {
        let Some(triangle) = annotations
            .iter()
            .find(|a| a.kind != DiffAnnotationKind::DiffMetadata)
        else {
            return annotations.to_vec();
        };
        if !annotations
            .iter()
            .any(|a| a.kind == DiffAnnotationKind::DiffMetadata)
        {
            return annotations.to_vec();
        }
        let row = plan.first_row.get(triangle.line).copied().unwrap_or(0);
        if row >= top && row < top + self.content_rows() {
            return annotations.to_vec();
        }
        annotations
            .iter()
            .copied()
            .filter(|a| a.kind != DiffAnnotationKind::DiffMetadata)
            .collect()
    }

    fn wrap_decoration_state(
        &mut self,
        annotations: &[DiffAnnotation],
    ) -> (HashMap<usize, WrapDecoration>, String) {
        let mut decorations = HashMap::new();
        let content_width = self.content_width();
        let totals_width = if self.wrap_lines() {
            self.corner_totals_width()
        } else {
            0
        };
        let metadata_label_line = if self.wrap_lines() {
            let fold = self.fold_plan();
            labeled_diff_metadata_line(
                &fold.display_lines,
                self.display_mode,
                content_width,
                annotations,
                totals_width,
            )
        } else {
            None
        };
        if self.wrap_lines() {
            for annotation in annotations {
                let label_meta = annotation.kind != DiffAnnotationKind::DiffMetadata
                    || Some(annotation.line) == metadata_label_line;
                decorations.insert(
                    annotation.line,
                    diff_annotation_decoration(annotation.kind, content_width, label_meta),
                );
            }
            if totals_width > 0 {
                let existing = decorations.get(&0).copied();
                decorations.insert(
                    0,
                    diff_totals_decoration(totals_width, content_width, existing),
                );
            }
        }
        let key = if self.wrap_lines() {
            let meta_str = metadata_label_line.map_or_else(|| "-".to_owned(), |n| n.to_string());
            let ann_str: Vec<String> = annotations
                .iter()
                .map(|a| format!("{}:{:?}", a.line, a.kind))
                .collect();
            format!(
                "{content_width}|{}|{meta_str}|{totals_width}|{}",
                self.display_mode.as_str(),
                ann_str.join(",")
            )
        } else {
            String::new()
        };
        (decorations, key)
    }

    fn hunks(&mut self) -> Arc<Vec<StructureNode>> {
        if let Some((ver, ref hunks)) = self.hunk_cache
            && ver == self.doc_version
        {
            return Arc::clone(hunks);
        }
        let hunks = Arc::new(
            self.current_doc
                .flat_structure
                .iter()
                .filter(|n| n.kind == StructureKind::Hunk)
                .cloned()
                .collect(),
        );
        self.hunk_cache = Some((self.doc_version, Arc::clone(&hunks)));
        hunks
    }

    fn visible_edges(&mut self, plan: Option<&WrapPlan>, top: usize) -> Vec<ExpandEdge> {
        let Some(room) = self.expand_room() else {
            return Vec::new();
        };
        let rows = self.content_rows();
        let on_screen = |r: usize| r >= top && r < top + rows;
        let hunks = self.hunks();
        let mut out = Vec::new();
        for h in hunks.iter() {
            if !self.node_on_screen_with_layout(h, plan, top) {
                continue;
            }
            let Some(&r) = room.get(&h.start_line) else {
                continue;
            };
            let first_body_line = h.start_line + 1;
            let has_body = first_body_line <= h.end_line;
            let pairs = [
                (h.start_line, has_body.then_some(first_body_line), true),
                (h.end_line, has_body.then_some(h.end_line), false),
            ];
            for (line, marker_line, up) in pairs {
                let aim_row = self.doc_to_display_end_with_plan(line, plan);
                let row = marker_line.map(|ml| self.doc_to_display_with_plan(ml, 0, plan));
                if on_screen(aim_row) {
                    out.push(ExpandEdge {
                        row,
                        marker_line,
                        aim_row,
                        line,
                        up,
                        room: r,
                    });
                }
            }
        }
        out
    }

    fn expand_edge(&mut self) -> Option<ExpandEdge> {
        let (plan_arc, top) = self.expansion_layout();
        let plan = plan_arc.as_deref();
        let edges = self.visible_edges(plan, top);
        if edges.is_empty() {
            return None;
        }
        let sel = self.selected_node().cloned();
        let hunks = self.hunks();
        let own: Vec<ExpandEdge> = match sel {
            Some(ref s) if self.node_on_screen_with_layout(s, plan, top) => edges
                .iter()
                .copied()
                .filter(|e| {
                    hunks.iter().any(|h| {
                        h.start_line <= e.line
                            && e.line <= h.end_line
                            && s.start_line >= h.start_line
                            && s.start_line <= h.end_line
                    })
                })
                .collect(),
            _ => Vec::new(),
        };
        let from = if !own.is_empty() {
            let s = sel.as_ref().expect("own non-empty");
            self.node_start_row_with_plan(s, plan)
        } else {
            self.expansion_target_row(top)
        };
        let pool = if own.is_empty() { &edges } else { &own };
        let mut best = pool[0];
        for &e in &pool[1..] {
            let distance = e.aim_row.abs_diff(from);
            let best_distance = best.aim_row.abs_diff(from);
            let available = if e.up { e.room.up } else { e.room.down };
            let best_available = if best.up {
                best.room.up
            } else {
                best.room.down
            };
            if distance < best_distance
                || (e.aim_row == best.aim_row && available > 0 && best_available == 0)
            {
                best = e;
            }
        }
        Some(best)
    }

    fn expand_offer(&mut self) -> ExpandStatus {
        let Some(edge) = self.expand_edge() else {
            return ExpandStatus::None;
        };
        let avail = if edge.up {
            edge.room.up
        } else {
            edge.room.down
        };
        if avail > 0 {
            return ExpandStatus::Offered(ExpandOffer {
                row: edge.row,
                marker_line: edge.marker_line,
                line: edge.line,
                up: edge.up,
            });
        }
        if edge.up {
            ExpandStatus::Blocked(if edge.room.at_file_top {
                ExpandBlocked::Top
            } else {
                ExpandBlocked::Hunk
            })
        } else {
            ExpandStatus::Blocked(if edge.room.at_file_bottom {
                ExpandBlocked::Bottom
            } else {
                ExpandBlocked::Hunk
            })
        }
    }

    fn open_file_picker(&mut self) {
        if self.files.is_none() {
            self.message = "Opening files isn't available here.".to_owned();
            return;
        }
        let was_cursor_on = self.cursor_on;
        self.cursor_on = false;
        self.reparse(false);
        if was_cursor_on {
            self.ensure_cursor_visible();
        } else {
            self.clamp_scroll();
        }
        self.overlay = None;
        self.overlay_stack.clear();
        self.picker_dir = self.picker_start_dir();
        self.picker_filter.clear();
        self.picker_sel = 0;
        self.overlay_scroll = 0;
        self.mode = Mode::FilePicker;
        self.refresh_picker();
    }

    fn picker_start_dir(&self) -> String {
        let Some(ref fg) = self.files else {
            return String::new();
        };
        if let Some(path) = self.source.as_ref().and_then(|s| s.path()) {
            return fg.parent(path);
        }
        fg.cwd()
    }

    fn refresh_picker(&mut self) {
        let Some(ref fg) = self.files else {
            return;
        };
        let all = fg.list(&self.picker_dir).unwrap_or_default();
        let filter = self.picker_filter.to_lowercase();
        let mut matched: Vec<DirEntry> = all
            .into_iter()
            .filter(|e| e.name.to_lowercase().contains(&filter))
            .collect();
        matched.sort_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                a.name
                    .to_lowercase()
                    .cmp(&b.name.to_lowercase())
                    .then_with(|| b.name.cmp(&a.name))
            })
        });
        if self.picker_filter.is_empty() {
            let mut with_up = Vec::with_capacity(matched.len() + 1);
            with_up.push(DirEntry {
                name: "..".to_owned(),
                is_dir: true,
            });
            with_up.extend(matched);
            self.picker_entries = with_up;
        } else {
            self.picker_entries = matched;
        }
        self.picker_sel = clamp(
            self.picker_sel,
            0,
            self.picker_entries.len().saturating_sub(1),
        );
        self.scroll_list_to_selection(self.picker_sel);
    }

    fn scroll_list_to_selection(&mut self, sel: usize) {
        let inner_h = overlay_box(self.width, self.height).inner_h;
        if sel < self.overlay_scroll {
            self.overlay_scroll = sel;
        } else if inner_h > 0 && sel >= self.overlay_scroll + inner_h {
            self.overlay_scroll = sel + 1 - inner_h;
        }
    }

    fn handle_file_picker(&mut self, key: &Key) {
        self.message.clear();
        match key.name.as_str() {
            "escape" => {
                self.mode = Mode::Normal;
                self.overlay_scroll = 0;
                self.message = "Cancelled".to_owned();
                return;
            }
            "backspace" => {
                if !self.picker_filter.is_empty() {
                    self.picker_filter.pop();
                    self.picker_sel = 0;
                    self.refresh_picker();
                } else {
                    self.picker_up();
                }
                return;
            }
            "tab" | "enter" => {
                self.activate_picked();
                return;
            }
            "paste" => {
                if let Some(ref raw) = key.text {
                    let single: String = raw.chars().filter(|&c| c != '\r' && c != '\n').collect();
                    if !single.is_empty() {
                        self.picker_filter.push_str(&single);
                        self.picker_sel = 0;
                        self.refresh_picker();
                    }
                }
                return;
            }
            _ => {}
        }
        if let Some(ref ch) = key.ch
            && !key.ctrl
            && ch.chars().next().is_some_and(|c| c >= ' ')
        {
            self.picker_filter.push_str(ch);
            self.picker_sel = 0;
            self.refresh_picker();
        }
    }

    fn picker_up(&mut self) {
        let Some(ref fg) = self.files else {
            return;
        };
        self.picker_dir = fg.parent(&self.picker_dir);
        self.picker_filter.clear();
        self.picker_sel = 0;
        self.overlay_scroll = 0;
        self.refresh_picker();
    }

    fn activate_picked(&mut self) {
        let Some(ref fg) = self.files else {
            return;
        };
        let Some(entry) = self.picker_entries.get(self.picker_sel).cloned() else {
            if !self.picker_filter.is_empty() {
                let target = fg.join(&self.picker_dir, &self.picker_filter);
                self.open_picked_file(&target);
            }
            return;
        };
        if entry.name == ".." {
            self.picker_up();
            return;
        }
        let target = fg.join(&self.picker_dir, &entry.name);
        if entry.is_dir {
            self.picker_dir = target;
            self.picker_filter.clear();
            self.picker_sel = 0;
            self.overlay_scroll = 0;
            self.refresh_picker();
        } else {
            self.open_picked_file(&target);
        }
    }

    fn open_picked_file(&mut self, abs_path: &str) {
        if self.files.is_none() {
            return;
        }
        if self.buffer.as_ref().is_some_and(EditBuffer::dirty) {
            self.mode = Mode::Normal;
            self.message =
                "Save or discard your changes before opening another file.".to_owned();
            return;
        }
        let opened = self.files.as_ref().and_then(|fg| fg.open(abs_path));
        let Some(opened) = opened else {
            self.mode = Mode::Normal;
            self.message = format!("Cannot open {abs_path}");
            return;
        };
        let OpenedFile {
            text,
            edit_source: new_source,
            ..
        } = opened;
        let label = new_source.label().unwrap_or(abs_path).to_owned();
        if new_source.default_view_mode() == ViewMode::Rendered {
            self.view_mode = ViewMode::Rendered;
        }
        let endings = new_source.line_ending_provenance(&text).unwrap_or_default();
        let buffer = EditBuffer::with_line_endings(&text, &endings);
        let parsed = new_source.parse(&text, Some(buffer.line_ending_provenance()));

        self.source = Some(new_source);
        self.source_version += 1;
        self.baseline_version += 1;
        self.text_version += 1;
        self.highlight_progress = None;
        self.buffer = Some(buffer);
        self.split_row = None;
        self.highlighter = None;
        self.blames.clear();
        self.blame_failures.clear();
        self.blame_target_cache = None;
        self.clear_folds();
        self.set_source_document(parsed);
        if let Some(ref sem) = self.semantics {
            sem.dispose();
        }
        self.semantics = None;
        self.mode = Mode::Normal;
        self.cursor_on = false;
        self.close_overlay();
        self.selected_index = None;
        self.query.clear();
        self.matches.clear();
        self.current_match = 0;
        self.top = 0;
        self.left = 0;
        self.message = format!("Opened {label}");
    }

    fn picker_overlay(&self) -> OverlayState {
        let mut lines: Vec<Line> = self
            .picker_entries
            .iter()
            .map(|e| {
                let text = if e.is_dir {
                    format!("{}/", e.name)
                } else {
                    e.name.clone()
                };
                let cls = if e.is_dir {
                    TokenClass::Accent
                } else {
                    TokenClass::Plain
                };
                Line::with_spans(text.clone(), vec![Span::simple(0, text, cls)])
            })
            .collect();
        if lines.is_empty() {
            let text = "(no matching files)";
            lines.push(Line::with_spans(
                text,
                vec![Span::simple(0, text, TokenClass::Comment)],
            ));
        }
        let name = self
            .files
            .as_ref()
            .map(|fg| fg.base(&self.picker_dir))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.picker_dir.clone());
        OverlayState {
            title: format!("Open file — {name}"),
            lines,
            scroll: self.overlay_scroll,
            footer: "↑/↓ select · enter open · ⌫ up · esc cancel".to_owned(),
            selected_line: (!self.picker_entries.is_empty()).then_some(self.picker_sel),
            source_view: false,
        }
    }

    fn commit_headers(&mut self) -> Arc<Vec<CommitHeader>> {
        if !self.source.as_ref().is_some_and(|s| s.is_diff()) {
            return Arc::new(Vec::new());
        }
        if let Some((ver, ref headers)) = self.commit_header_cache
            && ver == self.text_version
        {
            return Arc::clone(headers);
        }
        let texts: Vec<&str> = self
            .current_doc
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect();
        let headers = Arc::new(find_commit_headers(&texts));
        self.commit_header_cache = Some((self.text_version, Arc::clone(&headers)));
        headers
    }

    fn open_jump_list(&mut self) {
        let entries = self.build_jump_entries();
        if entries.is_empty() {
            self.message = "The jump list is only available in a diff view.".to_owned();
            return;
        }
        self.jump_all = entries;
        self.jump_filter.clear();
        self.jump_searching = false;
        self.overlay_scroll = 0;
        self.mode = Mode::JumpList;
        self.refresh_jump();
        self.jump_sel = self.jump_entry_at_viewport();
        self.scroll_jump_to_selection(self.jump_sel);
    }

    fn build_jump_entries(&mut self) -> Vec<JumpEntry> {
        if !self.source.as_ref().is_some_and(|s| s.is_diff()) {
            return Vec::new();
        }
        let counts = self.jump_diff_counts();
        let headers = self.commit_headers();
        let files = self.fold_files();
        let texts: Vec<&str> = self
            .current_doc
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect();
        let subjects = commit_subjects(&texts);
        let total_lines = texts.len();

        let counts_of = |file: &DiffFileRange| -> DiffLineCounts {
            counts
                .files
                .get(file.index)
                .copied()
                .unwrap_or(DiffLineCounts {
                    adds: file.adds,
                    dels: file.dels,
                })
        };

        let mut entries = Vec::new();
        let by_net_change = self.jump_by_net_change;
        let collapsed = &self.collapsed;
        let push_files = |group: Vec<&DiffFileRange>, out: &mut Vec<JumpEntry>| {
            let mut ordered = group;
            if by_net_change {
                ordered.sort_by(|a, b| compare_net_change(counts_of(a), counts_of(b)));
            }
            for file in ordered {
                out.push(JumpEntry {
                    line: file.header_line,
                    end_line: file.end_line,
                    display: file_jump_line(
                        file,
                        collapsed.contains(&file.index),
                        counts_of(file),
                    ),
                    filter_text: file.path.to_lowercase(),
                    name: file.path.clone(),
                    file_index: Some(file.index),
                });
            }
        };

        let first_commit_line = headers.first().map_or(usize::MAX, |h| h.line);
        let leading: Vec<&DiffFileRange> = files
            .iter()
            .filter(|f| f.header_line < first_commit_line)
            .collect();
        push_files(leading, &mut entries);

        for (index, header) in headers.iter().enumerate() {
            let end_line = headers
                .get(index + 1)
                .map_or(total_lines, |h| h.line)
                .saturating_sub(1);
            let commit_files: Vec<&DiffFileRange> = files
                .iter()
                .filter(|f| f.header_line > header.line && f.header_line <= end_line)
                .collect();
            let subject = subjects.get(&header.sha).map_or("", String::as_str);
            let short: String = header.sha.chars().take(9).collect();
            let commit_counts: Vec<DiffLineCounts> =
                commit_files.iter().map(|f| counts_of(f)).collect();
            let all_collapsed = !commit_files.is_empty()
                && commit_files.iter().all(|f| collapsed.contains(&f.index));
            entries.push(JumpEntry {
                line: header.line,
                end_line,
                display: commit_jump_line(
                    &short,
                    subject,
                    sum_diff_line_counts(&commit_counts),
                    all_collapsed,
                ),
                filter_text: format!("commit {} {subject}", header.sha).to_lowercase(),
                name: format!("commit {short}"),
                file_index: None,
            });
            push_files(commit_files, &mut entries);
        }
        entries
    }

    fn refresh_jump(&mut self) {
        let filter = self.jump_filter.to_lowercase();
        self.jump_entries = if filter.is_empty() {
            self.jump_all.clone()
        } else {
            self.jump_all
                .iter()
                .filter(|e| e.filter_text.contains(&filter))
                .cloned()
                .collect()
        };
        self.jump_sel = clamp(
            self.jump_sel,
            0,
            self.jump_entries.len().saturating_sub(1),
        );
        self.scroll_jump_to_selection(self.jump_sel);
    }

    fn jump_entry_at_viewport(&mut self) -> usize {
        let line = self.display_row_to_doc(self.top);
        let mut best: Option<usize> = None;
        for (i, entry) in self.jump_entries.iter().enumerate() {
            if entry.line <= line
                && best.is_none_or(|b| entry.line > self.jump_entries[b].line)
            {
                best = Some(i);
            }
        }
        best.unwrap_or(0)
    }

    fn handle_jump_list(&mut self, key: &Key) {
        self.message.clear();
        if key.name == "escape" || (key.name == "q" && !self.jump_searching) {
            if self.jump_searching {
                self.jump_searching = false;
                self.jump_filter.clear();
                self.jump_sel = 0;
                self.refresh_jump();
                return;
            }
            self.mode = Mode::Normal;
            self.overlay_scroll = 0;
            self.message = "Cancelled".to_owned();
            return;
        }
        match key.name.as_str() {
            "backspace" => {
                if self.jump_searching && !self.jump_filter.is_empty() {
                    self.jump_filter.pop();
                    self.jump_sel = 0;
                    self.refresh_jump();
                }
                return;
            }
            "tab" | "enter" => {
                self.activate_jump();
                return;
            }
            _ => {}
        }
        if self.jump_searching {
            if key.name == "paste" {
                if let Some(ref raw) = key.text {
                    let single: String = raw.chars().filter(|&c| c != '\r' && c != '\n').collect();
                    if !single.is_empty() {
                        self.jump_filter.push_str(&single);
                        self.jump_sel = 0;
                        self.refresh_jump();
                    }
                }
                return;
            }
            if let Some(ref ch) = key.ch
                && !key.ctrl
                && ch.chars().next().is_some_and(|c| c >= ' ')
            {
                self.jump_filter.push_str(ch);
                self.jump_sel = 0;
                self.refresh_jump();
            }
            return;
        }
        match key.name.as_str() {
            "<" | ">" | "," | "." => self.step_header(&key.name),
            "/" => {
                self.jump_searching = true;
                self.jump_filter.clear();
                self.jump_sel = 0;
                self.refresh_jump();
            }
            "f" => self.toggle_jump_file(),
            "F" => {
                self.collapse_all_files();
                self.rebuild_jump_entries();
            }
            "E" => {
                self.expand_all_files();
                self.rebuild_jump_entries();
            }
            "T" => {
                self.toggle_file_category(|f| f.is_test, "test");
                self.rebuild_jump_entries();
            }
            "M" => {
                self.toggle_file_category(|f| f.is_markdown, "Markdown");
                self.rebuild_jump_entries();
            }
            "C" => {
                self.toggle_comment_only_files();
                self.rebuild_jump_entries();
            }
            "D" => self.cycle_jump_count_mode(),
            "S" => {
                self.jump_by_net_change = !self.jump_by_net_change;
                self.rebuild_jump_entries();
            }
            _ => {}
        }
    }

    fn toggle_jump_file(&mut self) {
        let Some(entry) = self.jump_entries.get(self.jump_sel).cloned() else {
            return;
        };
        match entry.file_index {
            None => {
                let start = entry.line;
                let end = entry.end_line;
                self.toggle_file_category(
                    |file| file.header_line > start && file.header_line <= end,
                    &entry.name,
                );
            }
            Some(file_idx) => {
                let files = self.fold_files();
                if let Some(file) = files.get(file_idx).cloned() {
                    let anchor = self.fold_anchor();
                    self.toggle_file(&file, anchor);
                }
            }
        }
        self.rebuild_jump_entries();
    }

    fn step_header(&mut self, key: &str) {
        let commits = key == "<" || key == ">";
        let forward = key == ">" || key == ".";
        let in_list = self.mode == Mode::JumpList;
        let positions: Vec<usize> = if in_list {
            self.jump_entries
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| (entry.file_index.is_none() == commits).then_some(index))
                .collect()
        } else {
            let doc_lines: Vec<usize> = if commits {
                self.commit_headers().iter().map(|h| h.line).collect()
            } else {
                self.fold_files().iter().map(|f| f.header_line).collect()
            };
            doc_lines
                .into_iter()
                .map(|line| self.doc_to_display(line, 0))
                .collect()
        };
        let current = if in_list { self.jump_sel } else { self.top };
        let target = if forward {
            positions.into_iter().find(|&pos| pos > current)
        } else {
            positions.into_iter().rev().find(|&pos| pos < current)
        };
        let Some(target) = target else {
            return;
        };
        if in_list {
            self.jump_sel = target;
            self.scroll_jump_to_selection(target);
        } else {
            let doc_line = self.display_row_to_doc(target);
            self.jump_to_header(doc_line);
        }
    }

    fn scroll_jump_to_selection(&mut self, selection: usize) {
        self.scroll_list_to_selection(selection);
        let inner_height = overlay_box(self.width, self.height).inner_h;
        if inner_height > 0
            && !self.jump_entries.is_empty()
            && selection + 1 == self.jump_entries.len()
        {
            self.overlay_scroll = (self.jump_entries.len() + 3).saturating_sub(inner_height);
        }
    }

    fn rebuild_jump_entries(&mut self) {
        let selected_line = self.jump_entries.get(self.jump_sel).map(|e| e.line);
        self.jump_all = self.build_jump_entries();
        self.refresh_jump();
        if let Some(sel_line) = selected_line
            && let Some(index) = self.jump_entries.iter().position(|e| e.line == sel_line)
        {
            self.jump_sel = index;
            self.scroll_jump_to_selection(index);
        }
    }

    fn cycle_jump_count_mode(&mut self) {
        let pos = DIFF_COUNT_MODES
            .iter()
            .position(|&m| m == self.jump_count_mode)
            .unwrap_or(0);
        self.jump_count_mode = DIFF_COUNT_MODES[(pos + 1) % DIFF_COUNT_MODES.len()];
        self.rebuild_jump_entries();
    }

    fn jump_diff_counts(&mut self) -> Arc<DiffCounts> {
        if let Some((ver, mode, ref counts)) = self.jump_count_cache
            && ver == self.source_doc_version
            && mode == self.jump_count_mode
        {
            return Arc::clone(counts);
        }
        let contexts = if self.jump_count_mode == DiffCountMode::Comments {
            self.source
                .as_ref()
                .and_then(|s| s.diff_count_contexts(&self.source_doc.text))
        } else {
            None
        };
        let counts = Arc::new(diff_counts(
            &self.source_doc.text,
            &self.source_doc.lines,
            self.jump_count_mode,
            contexts.as_deref(),
        ));
        self.jump_count_cache =
            Some((self.source_doc_version, self.jump_count_mode, Arc::clone(&counts)));
        counts
    }

    fn activate_jump(&mut self) {
        let Some(entry) = self.jump_entries.get(self.jump_sel).cloned() else {
            return;
        };
        self.mode = Mode::Normal;
        self.overlay_scroll = 0;
        self.jump_to_header(entry.line);
        self.message = format!("Jumped to {}", entry.name);
    }

    fn jump_to_header(&mut self, doc_line: usize) {
        self.selected_index = None;
        self.may_pass_end = true;
        self.top = self.doc_to_display(doc_line, 0);
        self.left = 0;
    }

    fn jump_overlay(&mut self) -> OverlayState {
        let mut lines: Vec<Line> = self.jump_entries.iter().map(|e| e.display.clone()).collect();
        if lines.is_empty() {
            let text = "(no matches)";
            lines.push(Line::with_spans(
                text,
                vec![Span::simple(0, text, TokenClass::Comment)],
            ));
        }
        let counts = self.jump_diff_counts();
        let shown_counts: Vec<DiffLineCounts> = counts
            .files
            .iter()
            .enumerate()
            .filter_map(|(index, &c)| (!self.collapsed.contains(&index)).then_some(c))
            .collect();
        let shown = sum_diff_line_counts(&shown_counts);
        lines.push(Line::with_spans(String::new(), Vec::new()));
        lines.push(jump_count_mode_line(
            self.jump_count_mode,
            self.jump_by_net_change,
        ));
        lines.push(jump_count_summary_line(counts.totals, shown));
        let commit_hint = if self.commit_headers().len() > 1 {
            " <>"
        } else {
            ""
        };
        let footer = if self.jump_searching {
            "type · ↑↓ select · Space page · Enter jump · Esc list".to_owned()
        } else {
            format!("↑↓ g G ,.{commit_hint} · / filter · f F E T M · D S · Enter · Esc")
        };
        OverlayState {
            title: "Jump to file or commit".to_owned(),
            lines,
            scroll: self.overlay_scroll,
            footer,
            selected_line: (!self.jump_entries.is_empty()).then_some(self.jump_sel),
            source_view: false,
        }
    }

    fn navigate_tree(&mut self, step: fn(&[StructureNode], usize) -> usize) {
        if self.current_doc.flat_structure.is_empty() {
            self.message = "No structure detected".to_owned();
            return;
        }
        let nav = self.navigable_indices();
        if nav.is_empty() {
            return;
        }
        let nav_nodes: Vec<StructureNode> = nav
            .iter()
            .map(|&i| self.current_doc.flat_structure[i].clone())
            .collect();
        let Some(sel_idx) = self.selected_index else {
            let vp_idx = self.viewport_node_index(&nav_nodes);
            self.select_node(nav[vp_idx]);
            return;
        };
        let cur = nav
            .iter()
            .position(|&i| i == sel_idx)
            .unwrap_or_else(|| self.reselect_after_collapse(&nav_nodes));
        let next_cur = step(&nav_nodes, cur);
        self.select_node(nav[next_cur]);
    }

    fn navigable_indices(&mut self) -> Vec<usize> {
        let len = self.current_doc.flat_structure.len();
        if self.collapsed.is_empty() {
            return (0..len).collect();
        }
        let all_files = self.fold_files();
        let hidden: Vec<&DiffFileRange> = all_files
            .iter()
            .filter(|f| self.collapsed.contains(&f.index))
            .collect();
        let mut out = Vec::with_capacity(len);
        for (i, n) in self.current_doc.flat_structure.iter().enumerate() {
            let file = hidden
                .iter()
                .find(|f| n.start_line >= f.header_line && n.start_line <= f.end_line);
            if let Some(f) = file
                && !(n.kind == StructureKind::Section && n.start_line == f.header_line)
            {
                continue;
            }
            out.push(i);
        }
        out
    }

    fn reselect_after_collapse(&mut self, nav_nodes: &[StructureNode]) -> usize {
        if let Some(sel_idx) = self.selected_index
            && let Some(sel) = self.current_doc.flat_structure.get(sel_idx)
        {
            let sel_line = sel.start_line;
            if let Some(idx) = nav_nodes.iter().position(|n| {
                n.kind == StructureKind::Section
                    && sel_line >= n.start_line
                    && sel_line <= n.end_line
            }) {
                return idx;
            }
        }
        self.viewport_node_index(nav_nodes)
    }

    fn viewport_node_index(&mut self, nodes: &[StructureNode]) -> usize {
        if nodes.is_empty() {
            return 0;
        }
        let bottom = self.top + self.content_rows() - 1;
        for (i, node) in nodes.iter().enumerate() {
            let row = self.node_start_row(node);
            if row >= self.top && row <= bottom {
                return i;
            }
        }
        let mut enclosing: Option<(usize, usize)> = None;
        for (i, node) in nodes.iter().enumerate() {
            let start = self.node_start_row(node);
            let end = self.node_end_row(node);
            let span = end.saturating_sub(start);
            if start <= self.top
                && end >= self.top
                && enclosing.is_none_or(|(_, best_span)| span <= best_span)
            {
                enclosing = Some((i, span));
            }
        }
        if let Some((idx, _)) = enclosing {
            return idx;
        }
        let top_doc = self.display_row_to_doc(self.top);
        node_at_line(nodes, top_doc).unwrap_or(0)
    }
}

fn is_arrow_name(name: &str) -> bool {
    matches!(name, "up" | "down" | "left" | "right")
}

fn commit_jump_line(
    short_sha: &str,
    subject: &str,
    counts: DiffLineCounts,
    collapsed: bool,
) -> Line {
    let mut spans = Vec::new();
    let mut text = String::new();
    let mut col = 0usize;
    let mut add = |s: &str, cls: TokenClass| {
        let actual_cls = if collapsed { TokenClass::Comment } else { cls };
        spans.push(Span::simple(col, s, actual_cls));
        col += cp_len(s);
        text.push_str(s);
    };
    add("● ", TokenClass::DiffMeta);
    add(&format!("commit {short_sha}"), TokenClass::SectionHeader);
    add("  ", TokenClass::Whitespace);
    add(&format!("+{}", counts.adds), TokenClass::DiffAdd);
    add(" ", TokenClass::Whitespace);
    add(&format!("−{}", counts.dels), TokenClass::DiffDel);
    if !subject.is_empty() {
        add(&format!("  {subject}"), TokenClass::Plain);
    }
    Line::with_spans(text, spans)
}

fn file_jump_line(file: &DiffFileRange, collapsed: bool, counts: DiffLineCounts) -> Line {
    let prefix = format!(
        "{}{} ",
        if file.is_markdown { "M" } else { " " },
        if file.is_test { "T" } else { " " }
    );
    let summary = diff_file_summary(file, counts.adds, counts.dels);
    let mut spans = Vec::with_capacity(summary.spans.len() + 1);
    spans.push(Span::simple(
        0,
        prefix.clone(),
        if collapsed {
            TokenClass::Comment
        } else {
            TokenClass::Accent
        },
    ));
    for mut span in summary.spans {
        span.col += 3;
        if collapsed {
            span.cls = TokenClass::Comment;
        }
        spans.push(span);
    }
    Line::with_spans(format!("{prefix}{}", summary.text), spans)
}

fn jump_count_mode_line(mode: DiffCountMode, by_net_change: bool) -> Line {
    let order = if by_net_change {
        " · Files sorted by net line change"
    } else {
        ""
    };
    let text = format!("Counts: {}{order}", diff_count_mode_label(mode));
    Line::with_spans(text.clone(), vec![Span::simple(0, text, TokenClass::DiffMeta)])
}

fn jump_count_summary_line(all: DiffLineCounts, shown: DiffLineCounts) -> Line {
    let mut spans = Vec::new();
    let mut text = String::new();
    let mut col = 0usize;
    let mut add = |s: &str, cls: TokenClass| {
        spans.push(Span::simple(col, s, cls));
        col += cp_len(s);
        text.push_str(s);
    };
    add("All files ", TokenClass::Plain);
    add(&format!("+{}", all.adds), TokenClass::DiffAdd);
    add(" ", TokenClass::Whitespace);
    add(&format!("−{}", all.dels), TokenClass::DiffDel);
    add(" · Shown files ", TokenClass::Plain);
    add(&format!("+{}", shown.adds), TokenClass::DiffAdd);
    add(" ", TokenClass::Whitespace);
    add(&format!("−{}", shown.dels), TokenClass::DiffDel);
    Line::with_spans(text, spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commitmsg::real_git;
    use crate::diffdoc::{build_diff_document, real_workspace};
    use crate::diffedit::diff_source;
    use crate::editsource::{FileSourceOptions, file_source, readonly_source};
    use crate::filegateway::real_file_gateway;
    use crate::languages::{DefTarget, lookup_language_for_file};
    use crate::model::{Definition, FileBlameRequest};
    use crate::settings::PullRequestTool;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    fn parse_ts(text: &str) -> Document {
        lookup_language_for_file(Some("sample.ts")).parse_document(text, Some("sample.ts"), false)
    }

    fn parse_plain(text: &str) -> Document {
        lookup_language_for_file(Some("notes.txt")).parse_document(text, Some("notes.txt"), false)
    }

    fn key(name: &str) -> Key {
        if name.chars().count() == 1 && name.chars().next().is_some_and(|c| c >= ' ') {
            Key {
                name: name.to_owned(),
                ch: Some(name.to_owned()),
                ..Key::default()
            }
        } else {
            Key::named(name)
        }
    }

    fn alt_key(name: &str) -> Key {
        let mut k = key(name);
        k.alt = true;
        k
    }

    fn press(session: &mut Session, names: &[&str]) {
        for name in names {
            session.handle_key(&key(name), None);
        }
    }

    fn type_chars(session: &mut Session, text: &str) {
        for ch in text.chars() {
            let s = ch.to_string();
            session.handle_key(
                &Key {
                    name: if ch == ' ' {
                        "space".to_owned()
                    } else {
                        s.clone()
                    },
                    ch: Some(s),
                    ..Key::default()
                },
                None,
            );
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("hixide-session-test-{label}-{pid}-{n}"));
            if fs::create_dir(&candidate).is_ok() {
                return candidate;
            }
        }
    }

    struct TempGuard(PathBuf);

    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git_cmd(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    const SAMPLE_TS: &str = "\
function alpha(x: number): number {
  return x + 1;
}

function beta(y: number): number {
  return alpha(y) * 2;
}

class Widget {
  render(): string {
    return String(beta(3));
  }
}
";

    #[test]
    fn vertical_and_horizontal_scrolling_clamping_wheel_and_resize() {
        let lines: String = (0..20)
            .map(|i| format!("line {i:02} with extra horizontal columns 0123456789abcdef"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut s = Session::new(
            parse_plain(&lines),
            SessionOptions::default(),
            20,
            6,
            None,
            None,
            None,
        );
        assert_eq!(s.view().top, 0);
        assert_eq!(s.view().left, 0);

        // Negative clamping at top and left edges.
        press(&mut s, &["k", "up", "h", "left", "pageup", "ctrl-u"]);
        assert_eq!(s.view().top, 0);
        assert_eq!(s.view().left, 0);

        // Line, half-page, page, and end scrolling.
        press(&mut s, &["j", "j", "down"]);
        assert_eq!(s.view().top, 3);
        press(&mut s, &["k"]);
        assert_eq!(s.view().top, 2);
        press(&mut s, &["ctrl-d"]); // content_rows = 5, 5 >> 1 = 2
        assert_eq!(s.view().top, 4);
        press(&mut s, &["space"]); // + (5 - 1) = +4
        assert_eq!(s.view().top, 8);
        press(&mut s, &["pageup"]);
        assert_eq!(s.view().top, 4);
        press(&mut s, &["G"]);
        let expected_bottom = max_top(20, 6);
        assert_eq!(s.view().top, expected_bottom);
        press(&mut s, &["j", "pagedown"]);
        assert_eq!(s.view().top, expected_bottom, "ordinary file stops at max_top");

        // Horizontal panning and g/Home reset.
        press(&mut s, &["l", "right"]);
        assert_eq!(s.view().left, 16);
        press(&mut s, &["h"]);
        assert_eq!(s.view().left, 8);
        press(&mut s, &["g"]);
        assert_eq!(s.view().top, 0);
        assert_eq!(s.view().left, 0);

        // Mouse wheel scrolls by 3 lines and clamps.
        press(&mut s, &["wheel-down", "wheel-down"]);
        assert_eq!(s.view().top, 6);
        press(&mut s, &["wheel-up", "wheel-up", "wheel-up"]);
        assert_eq!(s.view().top, 0);

        // Resize clamps top when viewport grows taller than remaining lines.
        press(&mut s, &["G"]);
        assert_eq!(s.view().top, 15);
        s.resize(30, 18);
        assert_eq!(s.view().top, max_top(20, 18));
    }

    #[test]
    fn diff_bottom_padding_trailing_newline_and_may_pass_end() {
        let diff = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -1 +1 @@
-a
+b
diff --git a/b.rs b/b.rs
--- a/b.rs
+++ b/b.rs
@@ -1 +1 @@
-c
+d
";
        let ws = real_workspace(Path::new("/nonexistent"));
        let model = parse_diff(diff).expect("parse diff");
        let built = build_diff_document(diff, &model, &ws);
        let ro_diff = diff_source(ws, built.edit, None, None, None);
        let mut s = Session::new(
            built.doc,
            SessionOptions::default(),
            40,
            12,
            None,
            Some(ro_diff),
            None,
        );

        // `G` stops at max_pager_top excluding trailing empty line.
        press(&mut s, &["G"]);
        let padded_end = max_pager_top(12, 12);
        assert_eq!(s.view().top, padded_end);
        press(&mut s, &["j"]);
        assert_eq!(s.view().top, padded_end);

        // Jumping to second file header (`.` at line 6) sets may_pass_end if > padded_end,
        // so test with height=16 where padded_end = 12 - 4 = 8 and second file header with taller context:
        s.resize(40, 25); // content_rows = 24, visible_document_rows = 6 -> padded_end = 12 - 6 = 6
        press(&mut s, &["g"]);
        s.resize(40, 33); // content_rows = 32, visible_document_rows = 8 -> padded_end = 12 - 8 = 4
        press(&mut s, &["G"]);
        assert_eq!(s.view().top, 4);

        // `.` jumps directly to b.rs header at line 6 (> padded_end 4) via may_pass_end!
        press(&mut s, &["g", "."]);
        assert_eq!(s.view().top, 6);
        // `j` does not jump backwards while above padded_end, nor scroll past 6.
        press(&mut s, &["j"]);
        assert_eq!(s.view().top, 6);
        // Once we scroll back up to <= padded_end (4), may_pass_end clears and `j` stops at 4!
        press(&mut s, &["k", "k"]);
        assert_eq!(s.view().top, 4);
        press(&mut s, &["j"]);
        assert_eq!(s.view().top, 4);
    }

    #[test]
    fn smartcase_search_match_stepping_folded_deduplication_and_edit_ctrl_s() {
        let text = "Alpha one\nalpha two\nBETA three\nalpha four";
        let mut s = Session::new(
            parse_plain(text),
            SessionOptions::default(),
            40,
            6,
            None,
            None,
            None,
        );

        // Negative case: stepping before any search.
        press(&mut s, &["n"]);
        assert_eq!(s.view().message, "No matches");

        // Lowercase query is case-insensitive (matches Alpha and alpha).
        press(&mut s, &["/"]);
        assert_eq!(s.view().input_line.as_deref(), Some("/"));
        type_chars(&mut s, "alpha");
        assert_eq!(s.view().matches.as_ref().map(Vec::len), Some(3));
        press(&mut s, &["enter"]);
        assert_eq!(s.view().input_line, None);
        assert_eq!(s.view().current_match, 0);

        press(&mut s, &["n"]);
        assert_eq!(s.view().current_match, 1);
        press(&mut s, &["n"]);
        assert_eq!(s.view().current_match, 2);
        press(&mut s, &["n"]);
        assert_eq!(s.view().current_match, 0, "wraps around forward");
        press(&mut s, &["N"]);
        assert_eq!(s.view().current_match, 2, "wraps around backward");

        // Uppercase query triggers case-sensitive smartcase.
        press(&mut s, &["/"]);
        type_chars(&mut s, "Alpha");
        press(&mut s, &["enter"]);
        assert_eq!(s.view().matches.as_ref().map(Vec::len), Some(1));

        // Missing pattern negative case.
        press(&mut s, &["/"]);
        type_chars(&mut s, "nonexistent");
        press(&mut s, &["enter"]);
        assert_eq!(s.view().matches.as_ref().map(Vec::len), Some(0));
        assert_eq!(s.view().message, "Pattern not found: nonexistent");

        // Esc in normal mode clears active search query and message.
        press(&mut s, &["escape"]);
        assert_eq!(s.view().matches, None);
        assert_eq!(s.view().message, "");

        // Edit-mode Ctrl-S skips non-editable removed/header lines in a diff!
        let root = TempGuard(temp_dir("ctrls"));
        fs::write(root.0.join("a.txt"), "keep needle\nnew needle\n").expect("write a.txt");
        let diff = "\
diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -1,2 +1,2 @@
 keep needle
-old needle
+new needle
";
        let ws = real_workspace(&root.0);
        let model = parse_diff(diff).expect("parse diff");
        let built = build_diff_document(diff, &model, &ws);
        let src = diff_source(ws, built.edit, None, None, None);
        let mut ds = Session::new(
            built.doc,
            SessionOptions::default(),
            50,
            10,
            None,
            Some(src),
            None,
        );
        press(&mut ds, &["e"]);
        // Move cursor to removed line 5 (`-old needle`), then Ctrl-S for "needle":
        // match on line 5 is non-editable, so it must land on line 6 (`+new needle`), then wrap to line 4 (` keep needle`)!
        press(&mut ds, &["down", "down", "down", "down", "down"]);
        assert_eq!(ds.view().cursor, Some(CursorPos { line: 5, col: 0 }));
        press(&mut ds, &["ctrl-s"]);
        type_chars(&mut ds, "needle");
        // Pressing Ctrl-S again steps to the next editable match (line 4), skipping line 5!
        let first_landed_match = ds.matches[ds.current_match].line;
        assert_eq!(first_landed_match, 6);
        press(&mut ds, &["ctrl-s"]);
        assert_eq!(ds.matches[ds.current_match].line, 4);
        press(&mut ds, &["enter"]);
        assert_eq!(ds.view().cursor, Some(CursorPos { line: 4, col: 6 }));
    }

    #[test]
    fn ast_structure_navigation_and_empty_structure_negative_case() {
        // Negative case: plain text has no structure nodes.
        let mut plain = Session::new(
            parse_plain("just plain text\nsecond line"),
            SessionOptions::default(),
            40,
            8,
            None,
            None,
            None,
        );
        press(&mut plain, &["w"]);
        assert_eq!(plain.view().message, "No structure detected");
        assert!(plain.view().selected.is_none());

        // Positive case: TypeScript AST navigation with w/a/s/d, Tab/Shift-Tab, z, and Esc.
        let mut s = Session::new(
            parse_ts(SAMPLE_TS),
            SessionOptions::default(),
            60,
            8,
            None,
            None,
            None,
        );
        assert!(
            !s.doc().flat_structure.is_empty(),
            "TypeScript parser extracts functions and class"
        );

        press(&mut s, &["s"]);
        let first = s.view().selected.expect("initial viewport node selected");
        assert_eq!(first.name.as_deref(), Some("alpha"));

        press(&mut s, &["s"]);
        let second = s.view().selected.expect("next sibling");
        assert_eq!(second.name.as_deref(), Some("beta"));

        press(&mut s, &["s"]);
        let third = s.view().selected.expect("Widget class");
        assert_eq!(third.name.as_deref(), Some("Widget"));

        // `d` descends into Widget's child (`render` method), `a` returns to parent (`Widget`).
        press(&mut s, &["d"]);
        let child = s.view().selected.expect("child method");
        assert_eq!(child.name.as_deref(), Some("render"));

        press(&mut s, &["a"]);
        assert_eq!(
            s.view().selected.and_then(|n| n.name.clone()),
            Some("Widget".to_owned())
        );

        // `Shift-Tab` walks backward in pre-order to the deepest leaf inside `beta`;
        // `Tab` from that leaf advances straight to `Widget`.
        let widget_idx = s.selected_index.expect("Widget index");
        assert!(widget_idx >= 2);
        press(&mut s, &["shift-tab"]);
        assert_eq!(s.selected_index, Some(widget_idx - 1));
        assert!(s.view().selected.expect("leaf inside beta").depth > 0);
        press(&mut s, &["tab"]);
        assert_eq!(
            s.view().selected.and_then(|n| n.name.clone()),
            Some("Widget".to_owned())
        );

        // `z` frames the selected node; `Esc` clears selection.
        press(&mut s, &["z"]);
        assert!(s.view().selected.is_some());
        press(&mut s, &["escape"]);
        assert!(s.view().selected.is_none());
    }

    struct MockSemantics {
        disposed: Arc<AtomicBool>,
    }

    impl Semantics for MockSemantics {
        fn type_at(&self, _offset: usize) -> Option<String> {
            Some("(x: number) => number".to_owned())
        }

        fn definition_of(&self, _offset: usize) -> Vec<DefTarget> {
            vec![DefTarget {
                name: "EXT".to_owned(),
                blob_offset: None,
                file_path: Some("/repo/ext.ts".to_owned()),
                file_offset: Some(0),
                line: 3,
                col: Some(0),
                preview: "export const EXT = 1;".to_owned(),
            }]
        }

        fn file_lines(&self, file_path: &str) -> Option<Vec<Line>> {
            if file_path == "/repo/ext.ts" {
                Some(
                    (0..8)
                        .map(|i| Line::plain(format!("ext line {i}")))
                        .collect(),
                )
            } else {
                None
            }
        }

        fn dispose(&self) {
            self.disposed.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn peek_card_overlay_stack_external_links_definition_lookup_and_help() {
        let mut doc = parse_ts(SAMPLE_TS);
        doc.definitions.insert(
            "CONST_VAL".to_owned(),
            vec![Definition {
                name: "CONST_VAL".to_owned(),
                kind: StructureKind::Variable,
                start_offset: 999_999,
                end_offset: 999_999,
                start_line: 0,
                end_line: 1,
            }],
        );

        let disposed = Arc::new(AtomicBool::new(false));
        let sem = Box::new(MockSemantics {
            disposed: Arc::clone(&disposed),
        });
        let mut s = Session::new(
            doc,
            SessionOptions::default(),
            80,
            20,
            Some(sem),
            None,
            None,
        );

        // Negative case: Enter before selecting any node.
        press(&mut s, &["enter"]);
        assert!(s.view().overlay.is_none());
        assert!(s.view().message.contains("Select a node first"));

        // Select `alpha` and open its info card.
        press(&mut s, &["tab", "enter"]);
        let ov = s.view().overlay.expect("peek card open");
        assert!(ov.title.contains("alpha"));
        assert!(!ov.source_view);

        // `Tab` switches to Source view and back to Info view.
        press(&mut s, &["tab"]);
        assert!(s.view().overlay.expect("source overlay").source_view);
        press(&mut s, &["tab"]);
        assert!(!s.view().overlay.expect("info overlay").source_view);

        // `j` selects first reference target; `k` deselects back to None.
        press(&mut s, &["j"]);
        assert!(s.view().overlay.expect("ov").selected_line.is_some());
        press(&mut s, &["k"]);
        assert!(s.view().overlay.expect("ov").selected_line.is_none());

        // Select first target and press Enter to push onto overlay_stack!
        press(&mut s, &["j", "enter"]);
        let pushed_ov = s.view().overlay.expect("second overlay");
        assert!(
            pushed_ov.footer.contains("esc back") && pushed_ov.footer.contains("q close"),
            "overlay stack shows back & close hints: {}",
            pushed_ov.footer
        );

        // `Esc` pops back to previous card rather than closing everything.
        press(&mut s, &["escape"]);
        let restored = s.view().overlay.expect("popped back to alpha card");
        assert!(restored.title.contains("alpha"));

        // Follow external target (`/repo/ext.ts`) onto stack, then `q` closes whole stack.
        press(&mut s, &["j", "enter"]);
        assert!(s.view().overlay.is_some());
        press(&mut s, &["q"]);
        assert!(s.view().overlay.is_none());

        // Negative external file open when `file_lines` returns None.
        s.open_external_file(&CardTarget {
            card_line: 0,
            dest_line: 0,
            dest_col: 0,
            def_offset: None,
            def_end_offset: None,
            file_path: Some("/repo/missing.ts".to_owned()),
            expand: false,
        });
        assert_eq!(s.view().message, "Cannot open /repo/missing.ts");

        // Reopen card and press `z` to reveal in main view and close card.
        press(&mut s, &["enter", "z"]);
        assert!(s.view().overlay.is_none());
        assert!(s.view().message.starts_with("→ line "));

        // `t` definition lookup: structural node match, non-structural slice match, and missing negative case.
        press(&mut s, &["escape", "t"]);
        assert_eq!(s.view().input_line.as_deref(), Some("definition: "));
        type_chars(&mut s, "  beta  ");
        press(&mut s, &["enter"]);
        assert!(
            s.view()
                .overlay
                .expect("beta def")
                .title
                .starts_with("definition: ")
        );
        press(&mut s, &["escape", "t"]);
        type_chars(&mut s, "CONST_VAL");
        press(&mut s, &["enter"]);
        let slice_ov = s.view().overlay.expect("non-node def slice");
        assert!(slice_ov.title.contains("CONST_VAL"));
        assert!(slice_ov.source_view);
        press(&mut s, &["escape", "t"]);
        type_chars(&mut s, "unknownSymbol");
        press(&mut s, &["enter"]);
        assert!(s.view().overlay.is_none());
        assert_eq!(s.view().message, "No definition found for \"unknownSymbol\"");

        // `?` help overlay: single commit vs multi-commit help_overlay().
        press(&mut s, &["?"]);
        assert_eq!(
            s.view().overlay.expect("help").title,
            "hixide — keys"
        );
        press(&mut s, &["wheel-down"]);
        assert_eq!(s.view().overlay.expect("help scrolled").scroll, 3);
        press(&mut s, &["escape"]);
        assert!(s.view().overlay.is_none());

        let (_, single_help, _) = help_overlay(false);
        let (_, multi_help, _) = help_overlay(true);
        assert!(!single_help.iter().any(|l| l.text.contains("< / >")));
        assert!(multi_help.iter().any(|l| l.text.contains("< / >")));
    }

    #[test]
    fn view_mode_wrapping_line_numbers_and_display_mode_toggles() {
        // 1. Rendered view toggle on Markdown + negative cases on plain text and independent topology.
        let root = TempGuard(temp_dir("modes"));
        let md_path = root.0.join("doc.md");
        let md_text = "# Heading\n\nSome **bold** text and\x1b[31mred\x1b[0m\n";
        fs::write(&md_path, md_text).expect("write md");
        let md_lang = lookup_language_for_file(Some("doc.md"));
        let md_doc = md_lang.parse_document(md_text, Some("doc.md"), false);
        let md_src = file_source(
            md_path.to_string_lossy().into_owned(),
            Some(md_lang),
            FileSourceOptions::default(),
        );
        let mut s = Session::new(
            md_doc,
            SessionOptions::default(),
            30,
            8,
            None,
            Some(md_src),
            None,
        );
        // Markdown starts in Source view by default and toggles cleanly to Rendered and back.
        assert_eq!(s.view().view_mode, ViewMode::Source);
        assert!(s.view().can_render);
        assert!(s.view().has_non_printables);
        press(&mut s, &["v"]);
        assert_eq!(s.view().view_mode, ViewMode::Rendered);
        assert_eq!(s.view().message, "View: rendered");
        press(&mut s, &["v"]);
        assert_eq!(s.view().view_mode, ViewMode::Source);
        assert_eq!(s.view().message, "View: source");

        // Negative case: no renderer available.
        let mut plain = Session::new(
            parse_plain("abcdefghijkl\nsecond"),
            SessionOptions::default(),
            4,
            4,
            None,
            None,
            None,
        );
        press(&mut plain, &["v"]);
        assert_eq!(plain.view().view_mode, ViewMode::Source);
        assert_eq!(plain.view().message, "Rendered view isn't available here.");

        // Negative case: independent render topology refuses `v` toggle.
        struct IndependentSource;
        impl EditableSource for IndependentSource {
            fn label(&self) -> Option<&str> {
                None
            }
            fn editable(&self) -> bool {
                false
            }
            fn default_view_mode(&self) -> ViewMode {
                ViewMode::Rendered
            }
            fn render_line_topology(&self) -> RenderLineTopology {
                RenderLineTopology::Independent
            }
            fn has_renderer(&self) -> bool {
                true
            }
            fn parse(
                &self,
                text: &str,
                _le: Option<&[Option<LineEndingProvenance>]>,
            ) -> Document {
                parse_plain(text)
            }
            fn render(&self, _source: &Document) -> Result<Option<Document>, String> {
                Ok(Some(parse_plain("rendered card")))
            }
            fn save(
                &self,
                _t: &str,
                _le: &[Option<LineEndingProvenance>],
                _b: Option<&str>,
                _o: Option<SaveOptions>,
            ) -> Result<String, String> {
                Ok(String::new())
            }
        }
        let mut indep = Session::new(
            parse_plain("raw bytes"),
            SessionOptions::default(),
            40,
            6,
            None,
            Some(Box::new(IndependentSource)),
            None,
        );
        assert_eq!(indep.view().view_mode, ViewMode::Rendered);
        assert!(!indep.view().can_render);
        press(&mut indep, &["v"]);
        assert_eq!(indep.view().view_mode, ViewMode::Rendered);
        assert_eq!(
            indep.view().message,
            "This rendered view has no line-aligned source view."
        );

        // 2. `\` cycles wrapping (off -> hard -> word -> off) preserving content anchor.
        press(&mut plain, &["l", "\\"]);
        assert_eq!(plain.view().wrap_mode, WrapMode::Hard);
        assert_eq!(plain.view().left, 0);
        assert_eq!(plain.view().top, 2);
        assert_eq!(plain.view().message, "Line wrapping: hard");
        press(&mut plain, &["\\"]);
        assert_eq!(plain.view().wrap_mode, WrapMode::Word);
        assert_eq!(plain.view().message, "Line wrapping: word");
        press(&mut plain, &["\\"]);
        assert_eq!(plain.view().wrap_mode, WrapMode::Off);
        assert_eq!(plain.view().message, "Line wrapping: off");

        // 3. `c` cycles non-printables (ansi -> hidden -> pictures -> ansi).
        assert_eq!(s.view().display_mode, DisplayMode::Ansi);
        press(&mut s, &["c"]);
        assert_eq!(s.view().display_mode, DisplayMode::Hidden);
        assert_eq!(s.view().message, "Non-printables: hidden");
        press(&mut s, &["c"]);
        assert_eq!(s.view().display_mode, DisplayMode::Pictures);
        assert_eq!(s.view().message, "Non-printables: control pictures");
        press(&mut s, &["c"]);
        assert_eq!(s.view().display_mode, DisplayMode::Ansi);
        assert_eq!(s.view().message, "Non-printables: ANSI color");

        // 4. `#` cycles line numbers (off -> input -> file/message -> off) on a commit diff.
        let commit_diff = "\
commit 1111111111111111111111111111111111111111
Author: Test <t@example.com>
Date:   Mon Jan 1 00:00:00 2026 +0000

    Subject line
    Body line

diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -10,2 +20,2 @@
 ctx
-del
+add";
        let ws = real_workspace(&root.0);
        let model = parse_diff(commit_diff).expect("parse commit diff");
        let built = build_diff_document(commit_diff, &model, &ws);
        let diff_src = diff_source(ws, built.edit, None, None, None);
        let mut ds = Session::new(
            built.doc,
            SessionOptions::default(),
            60,
            20,
            None,
            Some(diff_src),
            None,
        );
        assert_eq!(ds.view().line_numbers, None);
        press(&mut ds, &["#"]);
        assert_eq!(ds.view().message, "Line numbers: input position");
        let input_nums = ds.view().line_numbers.expect("input numbers");
        assert_eq!(input_nums[0], Some(1));
        assert_eq!(input_nums[11], Some(12));

        press(&mut ds, &["#"]);
        assert_eq!(ds.view().message, "Line numbers: file / message line");
        let file_nums = ds.view().line_numbers.expect("file numbers");
        assert_eq!(file_nums[0], None, "commit header has no file line");
        assert_eq!(file_nums[4], Some(1), "commit subject is message line 1");
        assert_eq!(file_nums[5], Some(2), "commit body is message line 2");
        assert_eq!(file_nums[11], Some(20), "context line at new_start 20");
        assert_eq!(file_nums[12], None, "removed line has no new-file line");
        assert_eq!(file_nums[13], Some(21), "added line at 21");

        press(&mut ds, &["#"]);
        assert_eq!(ds.view().message, "Line numbers: off");
        assert_eq!(ds.view().line_numbers, None);
    }

    #[test]
    fn blame_toggle_and_async_load_lifecycle_staleness_and_failures() {
        // Negative case: view without blame targets refuses `b`.
        let mut plain = Session::new(
            parse_plain("hello\nworld"),
            SessionOptions::default(),
            100,
            10,
            None,
            None,
            None,
        );
        press(&mut plain, &["b"]);
        assert!(!plain.blame_on);
        assert_eq!(plain.view().message, "No line here can be blamed");

        // Positive case: file_source provides blame targets.
        let root = TempGuard(temp_dir("blame"));
        let path = root.0.join("tracked.rs");
        fs::write(&path, "fn main() {}\nlet x = 1;\n").expect("write tracked.rs");
        let src = file_source(
            path.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        let doc = src.parse("fn main() {}\nlet x = 1;\n", None);
        let mut s = Session::new(
            doc,
            SessionOptions {
                now: Some(Arc::new(|| 1_700_000_000_000)),
                ..SessionOptions::default()
            },
            120,
            10,
            None,
            Some(src),
            None,
        );
        press(&mut s, &["b"]);
        assert!(s.blame_on);
        assert!(s.view().blame.is_some(), "blame column shown on 120-col screen");
        assert_eq!(
            s.take_blame_loads().len(),
            1,
            "viewport automatically queues blame load for opened file_source"
        );

        // Drive `blame_for` directly to verify queueing, deduplication, staleness, text check, and failure cache
        // independent of render.rs stub geometry.
        let req_v1 = BlameRequest::File(FileBlameRequest {
            cwd: "/repo".to_owned(),
            path: "tracked.rs".to_owned(),
            rev: None,
            contents: Some(b"fn main() {}\n".to_vec()),
            object: None,
        });
        let target_0 = BlameTarget {
            request: req_v1.clone(),
            line: 0,
            text: Some("fn main() {}".to_owned()),
        };
        assert!(s.blame_for(&target_0).is_none(), "queues initial load");
        assert!(
            s.blame_for(&target_0).is_none(),
            "in-flight load is not queued twice"
        );
        let loads = s.take_blame_loads();
        assert_eq!(loads.len(), 1);
        assert!(s.take_blame_loads().is_empty(), "queue drained");

        // Stale load ID is ignored.
        let stale = BlameLoad {
            id: loads[0].id + 99,
            request: req_v1.clone(),
        };
        s.finish_blame_load(
            &stale,
            vec![BlameLine {
                commit: "deadbeef".to_owned(),
                author: "Wrong".to_owned(),
                time: 100,
                text: "fn main() {}".to_owned(),
                url: None,
            }],
        );
        assert!(s.blame_for(&target_0).is_none(), "stale load was rejected");

        // Matching load populates blame; CRLF transport difference in target.text still matches,
        // while genuinely different line text is rejected!
        s.finish_blame_load(
            &loads[0],
            vec![BlameLine {
                commit: "abcdef12".to_owned(),
                author: "Alice".to_owned(),
                time: 1_699_000_000,
                text: "fn main() {}\r".to_owned(),
                url: None,
            }],
        );
        let hit = s.blame_for(&target_0).expect("resolved blame line");
        assert_eq!(hit.author, "Alice");

        let mismatched_text = BlameTarget {
            request: req_v1.clone(),
            line: 0,
            text: Some("different line".to_owned()),
        };
        assert!(
            s.blame_for(&mismatched_text).is_none(),
            "rejects blame line when expected text does not match"
        );

        // Updated buffer contents for the same key triggers a fresh load!
        let req_v2 = BlameRequest::File(FileBlameRequest {
            cwd: "/repo".to_owned(),
            path: "tracked.rs".to_owned(),
            rev: None,
            contents: Some(b"fn main() { 42 }\n".to_vec()),
            object: None,
        });
        let target_v2 = BlameTarget {
            request: req_v2,
            line: 0,
            text: None,
        };
        assert!(s.blame_for(&target_v2).is_none());
        let loads_v2 = s.take_blame_loads();
        assert_eq!(loads_v2.len(), 1);
        assert_ne!(loads_v2[0].id, loads[0].id);

        // Failing the load caches the failure key and reports the reason while blame_on is true.
        s.fail_blame_load(&loads_v2[0], "git blame exited 128");
        assert_eq!(s.view().message, "Blame: git blame exited 128");
        assert!(s.blame_for(&target_v2).is_none());
        assert!(
            s.take_blame_loads().is_empty(),
            "failed key is cached and not re-queued"
        );

        press(&mut s, &["b"]);
        assert!(!s.blame_on);
        assert_eq!(s.view().message, "Blame off");
    }

    #[test]
    fn diff_folding_categories_header_stepping_and_jump_index() {
        // Negative cases on non-diff session.
        let mut plain = Session::new(
            parse_plain("abc"),
            SessionOptions::default(),
            50,
            10,
            None,
            None,
            None,
        );
        for k in ["f", "F", "E", "T", "M", "C"] {
            press(&mut plain, &[k]);
            assert_eq!(
                plain.view().message,
                "Hiding files is only available in a diff view."
            );
        }
        press(&mut plain, &["i"]);
        assert_eq!(
            plain.view().message,
            "The jump list is only available in a diff view."
        );

        // Multi-commit git diff with real git blobs for code, test, Markdown, and comment-only files.
        let root = TempGuard(temp_dir("foldjump"));
        git_cmd(&root.0, &["init", "-q", "-b", "main"]);
        git_cmd(&root.0, &["config", "user.email", "t@example.com"]);
        git_cmd(&root.0, &["config", "user.name", "Tester"]);
        fs::create_dir_all(root.0.join("src")).expect("mkdir src");
        fs::create_dir_all(root.0.join("tests")).expect("mkdir tests");
        fs::create_dir_all(root.0.join("docs")).expect("mkdir docs");
        fs::write(root.0.join("src/lib.rs"), "fn a() {}\n").expect("write lib.rs v1");
        fs::write(root.0.join("src/only_comments.rs"), "fn keep() {}\n").expect("write comments v1");
        fs::write(root.0.join("tests/app.test.ts"), "test();\n").expect("write test v1");
        fs::write(root.0.join("docs/README.md"), "# Title\n").expect("write md v1");
        git_cmd(&root.0, &["add", "."]);
        git_cmd(&root.0, &["commit", "-q", "-m", "Base"]);

        fs::write(
            root.0.join("src/lib.rs"),
            "fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\n",
        )
        .expect("write lib.rs v2");
        fs::write(
            root.0.join("src/only_comments.rs"),
            "// added doc comment\nfn keep() {}\n",
        )
        .expect("write comments v2");
        git_cmd(&root.0, &["add", "src/lib.rs", "src/only_comments.rs"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "First commit subject"]);

        fs::write(root.0.join("tests/app.test.ts"), "test();\nexpect(1);\n")
            .expect("write test v2");
        fs::write(root.0.join("docs/README.md"), "# Title\nMore prose\n").expect("write md v2");
        git_cmd(&root.0, &["add", "tests/app.test.ts", "docs/README.md"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "Second commit subject"]);

        let diff = git_cmd(&root.0, &["log", "-p", "--reverse", "HEAD~2..HEAD"]);
        let ws = real_workspace(&root.0);
        let model = parse_diff(&diff).expect("parse multi-commit diff");
        let built = build_diff_document(&diff, &model, &ws);
        let src = diff_source(ws, built.edit, None, None, None);
        let full_line_count = built.doc.lines.len();
        let mut s = Session::new(
            built.doc,
            SessionOptions::default(),
            80,
            15,
            None,
            Some(src),
            None,
        );

        // `f` hides the first file (src/lib.rs), shrinking display_doc; `f` again restores it.
        press(&mut s, &["f"]);
        assert_eq!(s.view().message, "Hiding src/lib.rs");
        assert!(s.display_doc().lines.len() < full_line_count);
        press(&mut s, &["f"]);
        assert_eq!(s.view().message, "Showing src/lib.rs");
        assert_eq!(s.display_doc().lines.len(), full_line_count);

        // Category toggles: T (test), M (Markdown), C (comment-only), F (hide all), E (show all).
        press(&mut s, &["T"]);
        assert_eq!(s.view().message, "Hid 1 test file.");
        press(&mut s, &["T"]);
        assert_eq!(s.view().message, "Showing 1 test file.");

        press(&mut s, &["M"]);
        assert_eq!(s.view().message, "Hid 1 Markdown file.");
        press(&mut s, &["M"]);
        assert_eq!(s.view().message, "Showing 1 Markdown file.");

        press(&mut s, &["C"]);
        assert_eq!(s.view().message, "Hid 1 comment-only file.");
        press(&mut s, &["C"]);
        assert_eq!(s.view().message, "Showing 1 comment-only file.");

        press(&mut s, &["F"]);
        assert_eq!(s.view().message, "Hid all files.");
        assert_eq!(s.collapsed.len(), 4);
        press(&mut s, &["E"]);
        assert_eq!(s.view().message, "Showing all files.");
        assert!(s.collapsed.is_empty());

        // Commit stepping (`>` / `<`) and file stepping (`.` / `,`).
        press(&mut s, &["g", ">"]);
        let second_commit_top = s.view().top;
        assert!(second_commit_top > 0);
        press(&mut s, &["<"]);
        assert_eq!(s.view().top, 0);
        press(&mut s, &["."]);
        let first_file_top = s.view().top;
        assert!(first_file_top > 0);
        press(&mut s, &[","]);
        assert_eq!(s.view().top, first_file_top, "no earlier file before first file");

        // Open `i` jump list: 2 commits + 4 files = 6 entries.
        press(&mut s, &["g", "i"]);
        let ov = s.view().overlay.expect("jump list open");
        assert_eq!(ov.title, "Jump to file or commit");
        assert_eq!(s.jump_entries.len(), 6);

        // `D` cycles count modes across DIFF_COUNT_MODES; `S` sorts files within each commit by net change.
        for expected_mode in &DIFF_COUNT_MODES[1..] {
            press(&mut s, &["D"]);
            assert_eq!(s.jump_count_mode, *expected_mode);
        }
        press(&mut s, &["D"]);
        assert_eq!(s.jump_count_mode, DIFF_COUNT_MODES[0]);

        press(&mut s, &["S"]);
        assert!(s.jump_by_net_change);
        assert!(
            s.view()
                .overlay
                .expect("sorted jump")
                .lines
                .iter()
                .any(|l| l.text.contains("sorted by net line change"))
        );
        press(&mut s, &["S"]);
        assert!(!s.jump_by_net_change);

        // `f` on commit entry toggles all files belonging to that commit!
        assert_eq!(s.jump_sel, 0);
        press(&mut s, &["f"]);
        assert!(s.collapsed.contains(&0) && s.collapsed.contains(&1));
        assert!(!s.collapsed.contains(&2));
        press(&mut s, &["f"]);
        assert!(s.collapsed.is_empty());

        // `/` filters entries; Esc exits search back to full jump list; Enter jumps to selected entry.
        press(&mut s, &["/"]);
        type_chars(&mut s, "readme");
        assert_eq!(s.jump_entries.len(), 1);
        assert_eq!(s.view().input_line.as_deref(), Some("jump to: readme"));
        press(&mut s, &["enter"]);
        assert!(s.view().overlay.is_none());
        assert_eq!(s.view().message, "Jumped to docs/README.md");
    }

    #[test]
    fn file_editing_motions_kill_ring_revert_save_and_quit_prompt() {
        // Negative case: read-only source refuses `e` and `F3`.
        let ro = readonly_source("Piped input is read-only.", None, None, None);
        let mut ro_s = Session::new(
            parse_plain("cannot edit"),
            SessionOptions::default(),
            40,
            6,
            None,
            Some(ro),
            None,
        );
        assert!(!ro_s.view().can_edit);
        press(&mut ro_s, &["e"]);
        assert!(ro_s.view().cursor.is_none());
        assert_eq!(ro_s.view().message, "Piped input is read-only.");
        press(&mut ro_s, &["f3"]);
        assert_eq!(ro_s.view().message, "Piped input is read-only.");

        // Positive case: editable file_source.
        let root = TempGuard(temp_dir("fileedit"));
        let path = root.0.join("hello.txt");
        fs::write(&path, "hello world\nsecond line").expect("write hello.txt");
        let src = file_source(
            path.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        let doc = src.parse("hello world\nsecond line", None);
        let mut s = Session::new(
            doc,
            SessionOptions::default(),
            40,
            8,
            None,
            Some(src),
            None,
        );
        assert!(s.view().can_edit);

        // Clean save reports "Saved 0 files".
        press(&mut s, &["f3"]);
        assert_eq!(s.view().message, "Saved 0 files");

        // Enter edit mode after enabling wrapping: forces wrap off & control pictures and announces.
        press(&mut s, &["\\", "e"]);
        assert_eq!(s.view().wrap_mode, WrapMode::Off);
        assert_eq!(s.view().display_mode, DisplayMode::Pictures);
        assert!(s.view().message.contains("for editing."));
        assert_eq!(s.view().cursor, Some(CursorPos { line: 0, col: 0 }));

        // Word capitalize (Alt-C), uppercase (Alt-U), mark + region kill (Ctrl-Space, Ctrl-W), yank (Ctrl-Y).
        s.handle_key(&alt_key("u"), None);
        assert!(s.doc().text.starts_with("HELLO world"));
        press(&mut s, &["ctrl-a", "ctrl-space"]);
        assert_eq!(s.view().message, "Mark set");
        s.handle_key(&alt_key("f"), None);
        press(&mut s, &["ctrl-w"]);
        assert!(s.doc().text.starts_with(" world"));
        press(&mut s, &["ctrl-y"]);
        assert!(s.doc().text.starts_with("HELLO world"));

        // Ctrl-R revert dialog on ordinary file -> Cancel keeps edits, Yes reverts to baseline.
        press(&mut s, &["ctrl-r"]);
        assert_eq!(
            s.view().dialog.as_ref().map(|d| d.title.as_str()),
            Some("Revert")
        );
        press(&mut s, &["escape"]);
        assert!(s.view().dialog.is_none());
        assert_eq!(s.view().message, "Cancelled");
        assert!(s.doc().text.starts_with("HELLO world"));

        press(&mut s, &["ctrl-r", "y"]);
        assert_eq!(s.doc().text, "hello world\nsecond line");
        assert_eq!(s.view().message, "Reverted all edits.");

        // Ctrl-R when clean says "Nothing to revert."
        press(&mut s, &["ctrl-r"]);
        assert_eq!(s.view().message, "Nothing to revert.");

        // Make a fresh edit, press Esc to exit edit mode, then test `q` Save Changes prompt (Cancel, then Save & quit).
        press(&mut s, &["ctrl-e"]);
        type_chars(&mut s, "!");
        press(&mut s, &["escape"]);
        assert!(s.view().cursor.is_none());

        press(&mut s, &["q"]);
        assert!(!s.quit);
        let save_dlg = s.view().dialog.expect("Save Changes dialog");
        assert_eq!(save_dlg.title, "Save Changes");
        assert_eq!(save_dlg.body, vec!["Save changes to hello.txt?"]);

        press(&mut s, &["c"]);
        assert!(!s.quit);
        assert!(s.view().dialog.is_none());
        assert_eq!(s.view().message, "Cancelled");

        // Capture pushed button-press animation frame on Save!
        let mut pushed_frames = Vec::new();
        s.handle_key(&key("q"), None);
        s.handle_key(
            &key("enter"),
            Some(&mut |frame| pushed_frames.push(frame)),
        );
        assert_eq!(pushed_frames.len(), 1);
        assert_eq!(
            pushed_frames[0].view.dialog.as_ref().and_then(|d| d.pushed),
            Some(0)
        );
        assert!(s.quit);
        assert_eq!(
            fs::read_to_string(&path).expect("saved disk content"),
            "hello world!\nsecond line"
        );
    }

    #[test]
    fn diff_editing_context_split_collapse_resurrect_expand_reveal_and_amend() {
        let root = TempGuard(temp_dir("diffsession"));
        git_cmd(&root.0, &["init", "-q", "-b", "main"]);
        git_cmd(&root.0, &["config", "user.email", "t@example.com"]);
        git_cmd(&root.0, &["config", "user.name", "Tester"]);

        let v1: String = (1..=12).map(|i| format!("line {i}\n")).collect();
        fs::write(root.0.join("f.txt"), &v1).expect("write v1");
        git_cmd(&root.0, &["add", "f.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "init"]);

        let v2 = v1
            .replace("line 5\n", "LINE 5\n")
            .replace("line 10\n", "LINE 10\n");
        fs::write(root.0.join("f.txt"), &v2).expect("write v2");
        git_cmd(&root.0, &["add", "f.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "Update lines"]);

        let show = git_cmd(&root.0, &["show", "-U1", "HEAD"]);
        let ws = real_workspace(&root.0);
        let git = real_git(&root.0);
        let model = parse_diff(&show).expect("parse git show");
        let built = build_diff_document(&show, &model, &ws);
        let src = diff_source(ws, built.edit, None, Some(Arc::clone(&git)), None);
        let mut s = Session::new(
            built.doc,
            SessionOptions::default(),
            80,
            25,
            None,
            Some(src),
            None,
        );

        // 1. Pager-mode `Ctrl-L` expands hunk context, sets `pending_reveal` & transient message,
        // and `reveal_frame` produces intermediate frames; pressing Ctrl-L again at file top reports "Top of file.".
        assert!(s.view().expand_margin);
        let hunk_idx = s
            .doc()
            .flat_structure
            .iter()
            .position(|n| n.kind == StructureKind::Hunk)
            .expect("first hunk");
        s.select_node(hunk_idx);
        press(&mut s, &["ctrl-l"]);
        assert!(s.transient_message);
        assert!(
            s.view().message.starts_with("Showing line"),
            "got: {}",
            s.view().message
        );
        let rev = s.pending_reveal.expect("pending_reveal set for non-joining expand");
        let f0 = s.reveal_frame(0).expect("frame 0");
        let full = s.reveal_frame(rev.count).expect("final frame");
        assert_eq!(f0.doc.lines.len() + rev.count, full.doc.lines.len());
        // Pressing Ctrl-L again when lines 1-3 are already revealed hits the top of file!
        press(&mut s, &["ctrl-l"]);
        assert_eq!(s.view().message, "Top of file.");
        // Next key expires transient message!
        press(&mut s, &["escape"]);
        assert!(!s.transient_message);
        assert_eq!(s.view().message, "");

        // 2. Enter edit mode (`e`), test protected lines, context split & collapse, and `R` resurrect.
        press(&mut s, &["e"]);
        // Place cursor on `diff --git` line: non-editable.
        let diff_hdr = s
            .doc()
            .lines
            .iter()
            .position(|l| l.text.starts_with("diff --git"))
            .expect("diff header");
        s.buffer.as_mut().unwrap().place(diff_hdr, 0);
        type_chars(&mut s, "x");
        assert!(s.view().message.contains("isn't editable"));

        // Place cursor on a context line (` line 6`), insert `!` -> splits into `-line 6` / `+line 6!`,
        // then Backspace -> collapses back into ` line 6`!
        let ctx_row = s
            .doc()
            .lines
            .iter()
            .position(|l| l.text == " line 6")
            .expect("context line 6");
        s.buffer.as_mut().unwrap().place(ctx_row, 7);
        type_chars(&mut s, "!");
        assert_eq!(s.buffer.as_ref().unwrap().lines[ctx_row], "-line 6");
        assert_eq!(s.buffer.as_ref().unwrap().lines[ctx_row + 1], "+line 6!");
        press(&mut s, &["backspace"]);
        assert_eq!(s.buffer.as_ref().unwrap().lines[ctx_row], " line 6");
        assert!(!s.buffer.as_ref().unwrap().dirty());

        // Place cursor on removed line (`-line 5`): typing `x` refuses, pressing `R` resurrects!
        let rem_row = s
            .doc()
            .lines
            .iter()
            .position(|l| l.text == "-line 5")
            .expect("removed line 5");
        s.buffer.as_mut().unwrap().place(rem_row, 1);
        assert!(
            s.view()
                .edit_hint
                .expect("edit hint")
                .iter()
                .any(|h| h.label == "Resurrect")
        );
        type_chars(&mut s, "x");
        assert!(s.view().message.contains("press R to resurrect"));
        press(&mut s, &["R"]);
        assert_eq!(s.view().message, "Resurrected the removed line.");
        assert_eq!(s.buffer.as_ref().unwrap().lines[rem_row], " line 5");

        // Revert hunk via Ctrl-R -> `h`!
        press(&mut s, &["ctrl-r"]);
        let rev_dlg = s.view().dialog.expect("diff revert dialog");
        assert!(rev_dlg.buttons.iter().any(|b| b.label == "Hunk"));
        assert_eq!(rev_dlg.focus, None, "diff revert starts unfocused");
        press(&mut s, &["h"]);
        assert_eq!(s.view().message, "Reverted the chunk.");
        assert!(!s.buffer.as_ref().unwrap().dirty());

        // 3. Edit commit message subject + added line, then press Ctrl-X Ctrl-S -> Amend Commit dialog!
        let subj_row = s
            .doc()
            .lines
            .iter()
            .position(|l| l.text == "    Update lines")
            .expect("subject row");
        s.buffer.as_mut().unwrap().place(subj_row, 16);
        type_chars(&mut s, " v2");

        let add_row = s
            .doc()
            .lines
            .iter()
            .position(|l| l.text == "+LINE 5")
            .expect("added row");
        s.buffer.as_mut().unwrap().place(add_row, 7);
        type_chars(&mut s, "!");

        press(&mut s, &["ctrl-x", "ctrl-s"]);
        let amend_dlg = s.view().dialog.expect("Amend Commit dialog");
        assert_eq!(amend_dlg.title, "Amend Commit");
        assert!(amend_dlg.body[1].contains("Update lines v2"));

        // Choose "Save files only" (`s`): writes file to disk while keeping commit message dirty!
        press(&mut s, &["s"]);
        assert!(s.view().dialog.is_none());
        assert!(
            s.view()
                .message
                .contains("commit message remains unsaved"),
            "got: {}",
            s.view().message
        );
        assert!(s.buffer.as_ref().unwrap().dirty());

        // Now save and choose "Amend commit" (`a`): amends git HEAD and marks buffer clean!
        press(&mut s, &["f3", "a"]);
        assert!(!s.buffer.as_ref().unwrap().dirty());
        assert_eq!(
            git_cmd(&root.0, &["log", "-1", "--format=%s"]).trim(),
            "Update lines v2"
        );
    }

    #[test]
    fn file_picker_navigation_filtering_opening_and_dirty_refusal() {
        let root = TempGuard(temp_dir("picker"));
        fs::create_dir(root.0.join("sub")).expect("mkdir sub");
        let a_path = root.0.join("alpha.txt");
        let b_path = root.0.join("sub").join("beta.txt");
        fs::write(&a_path, "alpha content").expect("write alpha");
        fs::write(&b_path, "beta content").expect("write beta");

        // Negative case: Ctrl-X Ctrl-F without a FileGateway.
        let src_no_gw = file_source(
            a_path.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        let mut no_gw = Session::new(
            parse_plain("alpha content"),
            SessionOptions::default(),
            60,
            12,
            None,
            Some(src_no_gw),
            None,
        );
        press(&mut no_gw, &["ctrl-x", "ctrl-f"]);
        assert_eq!(no_gw.view().message, "Opening files isn't available here.");

        // Unbound Ctrl-X chord reports unbound key.
        press(&mut no_gw, &["ctrl-x", "z"]);
        assert_eq!(no_gw.view().message, "C-x z: unbound");

        // Positive case with real_files().
        let disposed = Arc::new(AtomicBool::new(false));
        let sem = Box::new(MockSemantics {
            disposed: Arc::clone(&disposed),
        });
        let src = file_source(
            a_path.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        let mut s = Session::new(
            parse_plain("alpha content"),
            SessionOptions::default(),
            60,
            12,
            Some(sem),
            Some(src),
            Some(real_file_gateway()),
        );

        // Negative case: dirty buffer refuses opening another file.
        press(&mut s, &["e"]);
        type_chars(&mut s, "X");
        press(&mut s, &["ctrl-x", "ctrl-f"]);
        assert_eq!(
            s.view()
                .overlay
                .as_ref()
                .map(|o| o.lines[0].text.as_str()),
            Some("../")
        );
        // Filter to "alpha" and try to open while dirty:
        type_chars(&mut s, "alpha");
        press(&mut s, &["enter"]);
        assert!(s.view().overlay.is_none());
        assert_eq!(
            s.view().message,
            "Save or discard your changes before opening another file."
        );

        // Revert edits so buffer is clean, then navigate into `sub/` and open `beta.txt`!
        press(&mut s, &["e", "ctrl-r", "y", "ctrl-x", "ctrl-f"]);
        // Entries: `../`, `sub/`, `alpha.txt`. Select `sub/` (down once) and press Enter.
        press(&mut s, &["down", "enter"]);
        let sub_ov = s.view().overlay.expect("inside sub/");
        assert!(sub_ov.title.contains("sub"));
        // Select `beta.txt` (index 1 after `../`) and press Enter.
        press(&mut s, &["down", "enter"]);
        assert!(s.view().overlay.is_none());
        assert_eq!(s.doc().text, "beta content");
        assert!(s.view().message.starts_with("Opened "));
        assert!(
            disposed.load(Ordering::SeqCst),
            "previous file's Semantics was disposed"
        );
    }

    #[test]
    fn settings_dialog_controls_shortcuts_task_lifecycle_and_signals() {
        let mut s = Session::new(
            parse_plain("line 1\nline 2"),
            SessionOptions::default(),
            90,
            24,
            None,
            None,
            None,
        );

        // Branch / settings / land request flags.
        press(&mut s, &["P"]);
        assert!(s.branch_push_requested);
        press(&mut s, &["L"]);
        assert!(s.land_requested);
        press(&mut s, &["O"]);
        assert!(s.settings_requested);

        // Open Settings dialog and exercise radio buttons, text inputs, checkbox, slider, and OK save.
        let initial = ViewSettings {
            pull_request_tool: PullRequestTool::Link,
            touch_gate_token: "tok1".to_owned(),
            quit_on_pull_request: false,
            quit_delay: 1000,
            webhook_relay: "relay.example:8081".to_owned(),
        };
        s.open_settings(initial.clone());
        assert_eq!(
            s.view().dialog.as_ref().map(|d| d.title.as_str()),
            Some("Settings")
        );

        // Alt+T selects "Use touch-gate and a security key" radio button directly!
        s.handle_key(&alt_key("t"), None);
        // Tab to touch_gate_token input (selected all on focus), replace with "  tok2  ".
        press(&mut s, &["tab"]);
        type_chars(&mut s, "  tok2  ");
        // Tab to checkbox and press Space to check it.
        press(&mut s, &["tab", "space"]);
        // Tab to slider and press End (max delay) then Left (one stop down), plus verify delay_text helper.
        assert_eq!(delay_text(NO_QUIT_DELAY), "none");
        assert_eq!(delay_text(250), "250 ms");
        assert_eq!(delay_text(1500), "1.5 s");
        assert_eq!(delay_text(2000), "2 s");
        press(&mut s, &["tab", "end"]);
        // Press Enter to activate default OK button!
        press(&mut s, &["enter"]);
        assert!(s.view().dialog.is_none());
        let saved = s.settings_to_save.take().expect("settings_to_save");
        assert_eq!(saved.shown, initial);
        assert_eq!(saved.settings.pull_request_tool, PullRequestTool::TouchGate);
        assert_eq!(saved.settings.touch_gate_token, "tok2");
        assert!(saved.settings.quit_on_pull_request);
        assert_eq!(
            saved.settings.quit_delay,
            *QUIT_DELAYS.last().expect("max quit delay")
        );

        // Cancel discards changes.
        s.open_settings(initial);
        s.handle_key(&alt_key("a"), None);
        press(&mut s, &["escape"]);
        assert!(s.settings_to_save.is_none());

        // Highlight progress spinner.
        assert!(!s.highlighting());
        s.show_highlight_progress(Some(0.5));
        assert!(s.highlighting());
        s.advance_spinner();
        assert_eq!(
            s.view().highlighting,
            Some(HighlightProgress {
                fraction: 0.5,
                frame: 1
            })
        );
        s.show_highlight_progress(None);
        assert!(!s.highlighting());

        // Task dialog lifecycle: running task, signal abort, land confirmation, retry, and PR auto-quit!
        let aborted = Arc::new(AtomicU64::new(0));
        let aborted_clone = Arc::clone(&aborted);
        s.begin_task(
            "Push branch",
            Box::new(move || {
                aborted_clone.fetch_add(1, Ordering::SeqCst);
            }),
        );
        assert!(s.task_dialog_up());
        let step_end = s.begin_task_step(words("Pushing to origin"), StepKind::Work);
        s.append_task_output("remote: Counting objects\n");
        assert!(s.task_spinning());

        // Signal while task is active invokes abort once without quitting session!
        assert!(s.request_quit_from_signal());
        assert!(!s.quit);
        assert_eq!(aborted.load(Ordering::SeqCst), 1);
        assert!(
            s.request_quit_from_signal(),
            "second signal while still awaiting finish_task keeps dialog up without double-invoking"
        );
        assert_eq!(aborted.load(Ordering::SeqCst), 1);
        drop(step_end);
        s.finish_task(words("Push aborted."), "Push again");
        assert!(!s.task_spinning());

        // Retry button (`p`) sets retry_requested.
        press(&mut s, &["p"]);
        assert!(s.retry_requested);

        // Continue task -> confirm_land -> Merge sets merge_requested!
        s.continue_task(Box::new(|| {}));
        let merge_req = MergeRequest {
            repository: "owner/repo".to_owned(),
            number: 42,
            method: MergeMethod::Squash,
            sha: "1234567890abcdef1234567890abcdef12345678".to_owned(),
        };
        s.confirm_land(merge_req.clone());
        press(&mut s, &["m"]);
        assert_eq!(s.merge_requested, Some(merge_req));

        // Continue task -> confirm_push -> Push sets push_confirmed!
        s.continue_task(Box::new(|| {}));
        s.confirm_push(words("Force-push branch?"));
        press(&mut s, &["u"]);
        assert!(s.push_confirmed);

        // Watch log + delayed quit_for_pull_request + exit_message.
        s.continue_task(Box::new(|| {}));
        let _watch = s.begin_watch_step(words("Waiting for PR"), StepKind::Work);
        s.stop_pull_request_watch(words("relay offline"));
        s.finish_task(words("Pushed branch."), "");
        s.quit_for_pull_request("https://github.com/owner/repo/pull/42", 1500);
        assert!(s.pull_request_quit_pending());
        assert_eq!(s.pull_request_quit_delay(), Some(1500));
        assert_eq!(s.exit_message(), None, "not quit yet");
        s.complete_pull_request_quit();
        assert!(s.quit);
        assert_eq!(
            s.exit_message(),
            Some("https://github.com/owner/repo/pull/42")
        );
    }

    #[test]
    fn signal_quit_prompts_on_dirty_buffer_and_exits_on_second_signal() {
        let root = TempGuard(temp_dir("sigquit"));
        let path = root.0.join("dirty.txt");
        fs::write(&path, "clean").expect("write dirty.txt");
        let src = file_source(
            path.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        let mut s = Session::new(
            parse_plain("clean"),
            SessionOptions::default(),
            60,
            10,
            None,
            Some(src),
            None,
        );
        press(&mut s, &["e"]);
        type_chars(&mut s, "!");

        // First SIGINT opens Save Changes dialog and returns true (handled in-app).
        assert!(s.request_quit_from_signal());
        assert!(!s.quit);
        assert_eq!(
            s.view().dialog.as_ref().map(|d| d.title.as_str()),
            Some("Save Changes")
        );

        // Second SIGINT while SavePrompt is already open returns false so caller can force-exit.
        assert!(!s.request_quit_from_signal());
    }

    #[test]
    fn save_dialog_truncates_more_than_six_dirty_files() {
        struct ManyDirtySource;
        impl EditableSource for ManyDirtySource {
            fn label(&self) -> Option<&str> {
                None
            }
            fn editable(&self) -> bool {
                true
            }
            fn parse(
                &self,
                text: &str,
                _le: Option<&[Option<LineEndingProvenance>]>,
            ) -> Document {
                parse_plain(text)
            }
            fn dirty_labels(&self, _orig: &str, _cur: &str) -> Option<Vec<String>> {
                Some((1..=8).map(|i| format!("file_{i}.rs")).collect())
            }
            fn save(
                &self,
                _t: &str,
                _le: &[Option<LineEndingProvenance>],
                _b: Option<&str>,
                _o: Option<SaveOptions>,
            ) -> Result<String, String> {
                Ok("Saved 8 files".to_owned())
            }
        }
        let mut s = Session::new(
            parse_plain("a"),
            SessionOptions::default(),
            60,
            15,
            None,
            Some(Box::new(ManyDirtySource)),
            None,
        );
        press(&mut s, &["e"]);
        type_chars(&mut s, "b");
        press(&mut s, &["escape", "q"]);
        let dlg = s.view().dialog.expect("Save Changes dialog");
        assert_eq!(dlg.body[0], "Save changes to 8 files?");
        assert_eq!(dlg.body.last().map(String::as_str), Some("  … and 2 more"));

        // Discard (`d`) quits immediately without saving.
        press(&mut s, &["d"]);
        assert!(s.quit);
    }

    #[test]
    fn folded_diff_skips_interior_ast_nodes_and_deduplicates_collapsed_search_matches() {
        let diff = "\
diff --git a/first.rs b/first.rs
--- a/first.rs
+++ b/first.rs
@@ -1,2 +1,2 @@
 needle one
-needle two
+needle three
diff --git a/second.rs b/second.rs
--- a/second.rs
+++ b/second.rs
@@ -1 +1 @@
-other
+needle four
";
        let ws = real_workspace(Path::new("/nonexistent"));
        let model = parse_diff(diff).expect("parse diff");
        let built = build_diff_document(diff, &model, &ws);
        let src = diff_source(ws, built.edit, None, None, None);
        let mut s = Session::new(
            built.doc,
            SessionOptions::default(),
            80,
            20,
            None,
            Some(src),
            None,
        );

        // Search for "needle": 4 raw matches (3 in first.rs, 1 in second.rs).
        press(&mut s, &["/"]);
        type_chars(&mut s, "needle");
        press(&mut s, &["enter"]);
        assert_eq!(s.view().matches.as_ref().map(Vec::len), Some(4));

        // Collapse first.rs: its 3 raw matches collapse into 1 summary match -> 2 displayed matches total,
        // and a single `n` steps straight from collapsed first.rs to second.rs!
        press(&mut s, &["f"]);
        assert_eq!(s.view().matches.as_ref().map(Vec::len), Some(2));
        assert_eq!(s.view().current_match, 0);
        press(&mut s, &["n"]);
        assert_eq!(s.view().current_match, 1);

        // Expand all, select an interior hunk inside first.rs, then collapse first.rs and press `Tab`:
        // navigation snaps out of the hidden hunk and advances to second.rs!
        press(&mut s, &["E", "escape", "g"]);
        let hunk_in_first = s
            .doc()
            .flat_structure
            .iter()
            .position(|n| n.kind == StructureKind::Hunk)
            .expect("hunk in first.rs");
        s.select_node(hunk_in_first);
        press(&mut s, &["f", "tab"]);
        let landed = s.view().selected.expect("landed after collapse");
        assert_eq!(landed.kind, StructureKind::Section);
        assert!(landed.label.contains("second.rs"));
    }

    #[test]
    fn diff_enter_and_backspace_adjust_hunk_counts_and_empty_amend_subject_is_refused() {
        let root = TempGuard(temp_dir("emptyamend"));
        git_cmd(&root.0, &["init", "-q", "-b", "main"]);
        git_cmd(&root.0, &["config", "user.email", "t@example.com"]);
        git_cmd(&root.0, &["config", "user.name", "Tester"]);

        fs::write(root.0.join("a.txt"), "one\ntwo\n").expect("write v1");
        git_cmd(&root.0, &["add", "a.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "init"]);

        fs::write(root.0.join("a.txt"), "one\nTWO\n").expect("write v2");
        git_cmd(&root.0, &["add", "a.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "Subject"]);

        let show = git_cmd(&root.0, &["show", "HEAD"]);
        let ws = real_workspace(&root.0);
        let git = real_git(&root.0);
        let model = parse_diff(&show).expect("parse show");
        let built = build_diff_document(&show, &model, &ws);
        let src = diff_source(ws, built.edit, None, Some(Arc::clone(&git)), None);
        let mut s = Session::new(
            built.doc,
            SessionOptions::default(),
            80,
            25,
            None,
            Some(src),
            None,
        );

        press(&mut s, &["e"]);
        // Split `+TWO` with Enter, increasing new_count from 2 to 3, then Backspace the empty `+` line back to 2!
        let add_row = s
            .doc()
            .lines
            .iter()
            .position(|l| l.text == "+TWO")
            .expect("+TWO row");
        s.buffer.as_mut().unwrap().place(add_row, 4);
        press(&mut s, &["enter"]);
        assert!(
            s.buffer
                .as_ref()
                .unwrap()
                .lines
                .iter()
                .any(|l| l.starts_with("@@ -1,2 +1,3 @@"))
        );
        press(&mut s, &["backspace"]);
        assert!(
            s.buffer
                .as_ref()
                .unwrap()
                .lines
                .iter()
                .any(|l| l.starts_with("@@ -1,2 +1,2 @@"))
        );

        // Wipe the commit message subject to whitespace and attempt to amend: must refuse!
        let subj_row = s
            .doc()
            .lines
            .iter()
            .position(|l| l.text == "    Subject")
            .expect("subject row");
        s.buffer.as_mut().unwrap().place(subj_row, 4);
        press(&mut s, &["ctrl-k", "f3", "a"]);
        assert_eq!(
            s.view().message,
            "Refusing to amend: the commit message would be empty."
        );
        assert_eq!(
            git_cmd(&root.0, &["log", "-1", "--format=%s"]).trim(),
            "Subject",
            "git HEAD was not amended with an empty message"
        );
    }

    #[test]
    fn paste_key_inserts_text_in_search_inline_editor_picker_and_jump_list() {
        let paste = |text: &str| Key {
            name: "paste".to_owned(),
            text: Some(text.to_owned()),
            ..Key::default()
        };

        // 1. `/` search input strips CR/LF, stays in search mode, and matches concatenated text.
        let mut search_sess = Session::new(
            parse_plain("alphabeta\nunrelated\n"),
            SessionOptions::default(),
            60,
            12,
            None,
            None,
            None,
        );
        press(&mut search_sess, &["/"]);
        search_sess.handle_key(&paste("alpha\r\nbeta\n"), None);
        assert_eq!(search_sess.mode, Mode::Search);
        assert_eq!(search_sess.input, "alphabeta");
        assert_eq!(search_sess.view().matches.as_ref().map(Vec::len), Some(1));
        search_sess.handle_key(&paste("\r\n"), None);
        assert_eq!(search_sess.mode, Mode::Search);
        assert_eq!(search_sess.input, "alphabeta");

        // 2. `e` inline editor preserves multi-line paste with normalized line breaks.
        let dir = TempGuard(temp_dir("paste-modes"));
        let target_path = dir.0.join("target_file.rs");
        fs::write(&target_path, "start").expect("write target_file.rs");
        fs::write(dir.0.join("other_file.rs"), "other").expect("write other_file.rs");
        let src = file_source(
            target_path.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        let mut edit_sess = Session::new(
            parse_plain("start"),
            SessionOptions::default(),
            60,
            14,
            None,
            Some(src),
            None,
        );
        press(&mut edit_sess, &["e", "ctrl-e"]);
        edit_sess.handle_key(&paste(" one\r\ntwo\rthree"), None);
        assert_eq!(
            edit_sess.buffer.as_ref().expect("edit buffer").lines,
            vec!["start one", "two", "three"]
        );

        // 3. File picker filter strips CR/LF and narrows entries without premature activation.
        let picker_src = file_source(
            target_path.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        let mut picker_sess = Session::new(
            parse_plain("start"),
            SessionOptions::default(),
            60,
            14,
            None,
            Some(picker_src),
            Some(real_file_gateway()),
        );
        press(&mut picker_sess, &["ctrl-x", "ctrl-f"]);
        assert_eq!(picker_sess.mode, Mode::FilePicker);
        picker_sess.handle_key(&paste("target_\r\nfile\n"), None);
        assert_eq!(picker_sess.mode, Mode::FilePicker);
        assert_eq!(picker_sess.picker_filter, "target_file");
        assert_eq!(
            picker_sess
                .picker_entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            vec!["target_file.rs"]
        );
        picker_sess.handle_key(&paste("\r\n"), None);
        assert_eq!(picker_sess.picker_filter, "target_file");

        // 4. Jump list filter (`i` then `/`) strips CR/LF and filters matching files.
        let diff = "\
diff --git a/first_mod.rs b/first_mod.rs
--- a/first_mod.rs
+++ b/first_mod.rs
@@ -1 +1 @@
-a
+b
diff --git a/second_mod.rs b/second_mod.rs
--- a/second_mod.rs
+++ b/second_mod.rs
@@ -1 +1 @@
-c
+d
";
        let ws = real_workspace(Path::new("/nonexistent"));
        let model = parse_diff(diff).expect("parse diff");
        let built = build_diff_document(diff, &model, &ws);
        let diff_src = diff_source(ws, built.edit, None, None, None);
        let mut jump_sess = Session::new(
            built.doc,
            SessionOptions::default(),
            80,
            20,
            None,
            Some(diff_src),
            None,
        );
        press(&mut jump_sess, &["i", "/"]);
        assert_eq!(jump_sess.mode, Mode::JumpList);
        assert!(jump_sess.jump_searching);
        let unfiltered_len = jump_sess.jump_entries.len();
        assert!(unfiltered_len >= 2);
        jump_sess.handle_key(&paste("second_\r\nmod\n"), None);
        assert_eq!(jump_sess.mode, Mode::JumpList);
        assert_eq!(jump_sess.jump_filter, "second_mod");
        assert_eq!(jump_sess.jump_entries.len(), 1);
        assert_ne!(jump_sess.jump_entries.len(), unfiltered_len);
    }

    #[test]
    fn display_col_in_pictures_mode_aligns_wide_cjk_versus_ascii_columns() {
        let mut s = Session::new(
            parse_plain("a中b\nabcd"),
            SessionOptions::default(),
            60,
            10,
            None,
            None,
            None,
        );
        press(&mut s, &["c", "c"]);
        assert_eq!(s.view().display_mode, DisplayMode::Pictures);

        assert_eq!(s.display_col(0, 0), 0);
        assert_eq!(s.display_col(0, 1), 1);
        assert_eq!(s.display_col(0, 2), 3);
        assert_eq!(s.display_col(0, 3), 4);

        assert_eq!(s.display_col(1, 0), 0);
        assert_eq!(s.display_col(1, 1), 1);
        assert_eq!(s.display_col(1, 2), 2);
        assert_eq!(s.display_col(1, 3), 3);
        assert_ne!(s.display_col(0, 2), s.display_col(1, 2));
    }

    #[test]
    fn multiline_paste_in_crlf_file_buffer_preserves_crlf_on_save_while_lf_saves_lf() {
        let dir = TempGuard(temp_dir("paste-crlf"));
        let paste = |text: &str| Key {
            name: "paste".to_owned(),
            text: Some(text.to_owned()),
            ..Key::default()
        };

        let crlf_path = dir.0.join("win.txt");
        fs::write(&crlf_path, b"alpha\r\nomega\r\n").expect("write win.txt");
        let crlf_src = file_source(
            crlf_path.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        let mut crlf_sess = Session::new(
            parse_plain("alpha\r\nomega\r\n"),
            SessionOptions::default(),
            60,
            14,
            None,
            Some(crlf_src),
            None,
        );
        press(&mut crlf_sess, &["e", "ctrl-e"]);
        crlf_sess.handle_key(&paste(" beta\ngamma\r\ndelta"), None);
        press(&mut crlf_sess, &["f3"]);
        assert_eq!(crlf_sess.message, "Saved 1 file");
        assert_eq!(
            fs::read(&crlf_path).expect("read saved win.txt"),
            b"alpha beta\r\ngamma\r\ndelta\r\nomega\r\n"
        );

        let lf_path = dir.0.join("unix.txt");
        fs::write(&lf_path, b"alpha\nomega\n").expect("write unix.txt");
        let lf_src = file_source(
            lf_path.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        let mut lf_sess = Session::new(
            parse_plain("alpha\nomega\n"),
            SessionOptions::default(),
            60,
            14,
            None,
            Some(lf_src),
            None,
        );
        press(&mut lf_sess, &["e", "ctrl-e"]);
        lf_sess.handle_key(&paste(" beta\r\ngamma\rdelta"), None);
        press(&mut lf_sess, &["f3"]);
        assert_eq!(lf_sess.message, "Saved 1 file");
        assert_eq!(
            fs::read(&lf_path).expect("read saved unix.txt"),
            b"alpha beta\ngamma\ndelta\nomega\n"
        );
    }
}
