use std::borrow::Borrow;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::ansi::cp_len;
use crate::width::{graphemes, show_controls, shown_cells};

/// Frames of a running step's spinner.
pub const SPINNER: [&str; 4] = ["◐", "◓", "◑", "◒"];

/// Duration in milliseconds for the security key animation to slide into the dialog edge.
pub const KEY_PLUG_MS: u64 = 350;

const KEY_FRAME_MS: u64 = 16;
const KEY_BLINK_MS: u64 = 300;
const WAIT_DOTS: &str = "...";
const QUOTE_INDENT: &str = "  ";

/// What a step waits for: background work by the viewer, an external action by a person,
/// or a touch on a FIDO2 security key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StepKind {
    #[default]
    Work,
    Person,
    Touch,
}

impl StepKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Person => "person",
            Self::Touch => "touch",
        }
    }
}

/// A piece of rich task dialog text: viewer prose, quoted external output, an interpolated name,
/// or a hyperlinked name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskPart {
    Words(String),
    Quote(String),
    Name(String),
    Link { text: String, url: String },
}

impl TaskPart {
    pub fn text(&self) -> &str {
        match self {
            Self::Words(s) | Self::Quote(s) | Self::Name(s) | Self::Link { text: s, .. } => s,
        }
    }

    pub fn url(&self) -> Option<&str> {
        match self {
            Self::Link { url, .. } => Some(url),
            Self::Words(_) | Self::Quote(_) | Self::Name(_) => None,
        }
    }

    pub fn is_quote(&self) -> bool {
        matches!(self, Self::Quote(_))
    }
}

/// Sequence of styled parts shown in the task dialog or flattened onto the status bar.
pub type TaskText = Vec<TaskPart>;

/// Viewer prose span.
pub fn words(text: impl Into<String>) -> TaskText {
    say([TaskPart::Words(text.into())])
}

/// Quoted output from another program or service, laid out in an indented block of its own.
pub fn quote(text: impl Into<String>) -> TaskText {
    say([TaskPart::Quote(text.into())])
}

/// Interpolated identifier or label without a link.
pub fn name(text: impl Into<String>) -> TaskText {
    say([TaskPart::Name(text.into())])
}

/// Interpolated identifier or label linking to `url`.
pub fn named_link(text: impl Into<String>, url: impl Into<String>) -> TaskText {
    say([TaskPart::Link {
        text: text.into(),
        url: url.into(),
    }])
}

/// Web address linking to itself.
pub fn link(url: impl Into<String>) -> TaskText {
    let url = url.into();
    named_link(url.clone(), url)
}

/// Pull request number linking to its page at `url`.
pub fn pull_request(number: u64, url: impl Into<String>) -> TaskText {
    named_link(number.to_string(), url)
}

/// Normalize a sequence of `TaskPart`s: drop empty parts and merge adjacent parts that draw
/// with identical styling and target URL, keeping every `Quote` as a block of its own.
pub fn say(parts: impl IntoIterator<Item = TaskPart>) -> TaskText {
    let mut out: Vec<TaskPart> = Vec::new();
    for part in parts {
        if part.text().is_empty() {
            continue;
        }
        match (out.last_mut(), part) {
            (Some(TaskPart::Words(prev)), TaskPart::Words(next)) => prev.push_str(&next),
            (Some(TaskPart::Name(prev)), TaskPart::Name(next)) => prev.push_str(&next),
            (
                Some(TaskPart::Link {
                    text: prev_text,
                    url: prev_url,
                }),
                TaskPart::Link {
                    text: next_text,
                    url: next_url,
                },
            ) if *prev_url == next_url => prev_text.push_str(&next_text),
            (_, part) => out.push(part),
        }
    }
    out
}

/// Flatten `text` into single-line plain text for the status bar, terminating each non-empty
/// quoted line as a sentence.
pub fn plain_text(text: &[TaskPart]) -> String {
    let mut out = String::new();
    for part in text {
        match part {
            TaskPart::Words(s) | TaskPart::Name(s) | TaskPart::Link { text: s, .. } => {
                out.push_str(&s.replace('\n', " "));
            }
            TaskPart::Quote(s) => {
                let mut first = true;
                for line in s.split('\n') {
                    let collapsed: String =
                        line.split_whitespace().collect::<Vec<&str>>().join(" ");
                    if collapsed.is_empty() {
                        continue;
                    }
                    if !first {
                        out.push(' ');
                    }
                    first = false;
                    out.push_str(&collapsed);
                    if !collapsed.ends_with(['.', '!', '?']) {
                        out.push('.');
                    }
                }
            }
        }
    }
    out
}

/// Visual tone for a span of a dialog row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogTone {
    Plain,
    Bright,
    Name,
    Busy,
    Done,
    Failed,
}

impl DialogTone {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Bright => "bright",
            Self::Name => "name",
            Self::Busy => "busy",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

/// Half-open `char` range `[from, to)` on a dialog row with its tone and optional hyperlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogSpan {
    pub from: usize,
    pub to: usize,
    pub tone: DialogTone,
    pub url: Option<String>,
}

/// One laid-out row of the task dialog's body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskRow {
    pub text: String,
    pub spans: Vec<DialogSpan>,
}

/// State of the light along the security key's edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityKeyLight {
    Off,
    On,
    Touched,
}

impl SecurityKeyLight {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Touched => "touched",
        }
    }
}

/// Position and light state of the security key drawn beside the task dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityKey {
    pub time: u64,
    pub light: SecurityKeyLight,
}

/// Completion callback returned when a task step starts.
pub type EndStep = Box<dyn FnOnce() + Send>;

/// Function signature that records a running step and returns its completion callback.
pub type BeginStep<'a> = &'a dyn Fn(TaskText, StepKind) -> EndStep;

/// Sink where a task reports running steps and streams external program output.
pub trait TaskOutput: Send + Sync {
    fn write(&self, text: &str);
    fn step(&self, text: TaskText, kind: StepKind) -> EndStep;

    fn step_work(&self, text: TaskText) -> EndStep {
        self.step(text, StepKind::Work)
    }
}

impl TaskOutput for std::sync::Mutex<TaskLog> {
    fn write(&self, text: &str) {
        self.lock().expect("task log lock").quote(text);
    }

    fn step(&self, text: TaskText, kind: StepKind) -> EndStep {
        self.lock().expect("task log lock").step(text, kind)
    }
}

const STATE_BUSY: u8 = 0;
const STATE_DONE: u8 = 1;
const STATE_FAILED: u8 = 2;
const STATE_LEFT: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepState {
    Busy,
    Done,
    Failed,
    Left,
}

impl StepState {
    fn from_u8(v: u8) -> Self {
        match v {
            STATE_DONE => Self::Done,
            STATE_FAILED => Self::Failed,
            STATE_LEFT => Self::Left,
            _ => Self::Busy,
        }
    }
}

#[derive(Debug, Clone)]
enum TaskEntry {
    Quote {
        lines: Vec<String>,
    },
    Text {
        text: TaskText,
    },
    Step {
        text: TaskText,
        waits: StepKind,
        state: Arc<AtomicU8>,
    },
}

/// Log of steps, viewer messages, and quoted subprocess output shown in a task dialog.
#[derive(Debug, Clone, Default)]
pub struct TaskLog {
    entries: Vec<TaskEntry>,
    returned: bool,
}

impl TaskLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append output written by an external program, restarting the current line on `\r`.
    pub fn quote(&mut self, text: &str) {
        if !matches!(self.entries.last(), Some(TaskEntry::Quote { .. })) {
            self.entries.push(TaskEntry::Quote {
                lines: vec![String::new()],
            });
        }
        let Some(TaskEntry::Quote { lines }) = self.entries.last_mut() else {
            return;
        };

        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                lines.push(String::new());
                self.returned = false;
                i += 2;
            } else if bytes[i] == b'\n' {
                lines.push(String::new());
                self.returned = false;
                i += 1;
            } else if bytes[i] == b'\r' {
                self.returned = true;
                i += 1;
            } else {
                let start = i;
                while i < bytes.len() && bytes[i] != b'\r' && bytes[i] != b'\n' {
                    i += 1;
                }
                let part = &text[start..i];
                if let Some(last) = lines.last_mut() {
                    if self.returned {
                        last.clear();
                    }
                    last.push_str(part);
                }
                self.returned = false;
            }
        }
    }

    /// Append viewer prose `text` when non-empty.
    pub fn say(&mut self, text: TaskText) {
        if !text.is_empty() {
            self.entries.push(TaskEntry::Text { text });
        }
    }

    /// Begin a running step of `kind`, returning a callback that marks it done if still busy.
    pub fn step(&mut self, text: TaskText, kind: StepKind) -> EndStep {
        let state = Arc::new(AtomicU8::new(STATE_BUSY));
        let done_state = Arc::clone(&state);
        self.entries.push(TaskEntry::Step {
            text,
            waits: kind,
            state,
        });
        Box::new(move || {
            let _ = done_state.compare_exchange(
                STATE_BUSY,
                STATE_DONE,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        })
    }

    /// Begin a running step of `StepKind::Work`.
    pub fn step_work(&mut self, text: TaskText) -> EndStep {
        self.step(text, StepKind::Work)
    }

    /// Mark every currently running step as done.
    pub fn complete(&mut self) {
        for entry in &self.entries {
            if let TaskEntry::Step { state, .. } = entry {
                let _ = state.compare_exchange(
                    STATE_BUSY,
                    STATE_DONE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
    }

    /// Mark the last running step as failed and any outer running steps as left unfinished.
    pub fn stop(&mut self) {
        let last_busy = self.entries.iter().rposition(|entry| {
            matches!(entry, TaskEntry::Step { state, .. } if state.load(Ordering::Acquire) == STATE_BUSY)
        });
        let Some(last_idx) = last_busy else {
            return;
        };
        for (i, entry) in self.entries.iter().enumerate() {
            if let TaskEntry::Step { state, .. } = entry {
                let target = if i == last_idx {
                    STATE_FAILED
                } else {
                    STATE_LEFT
                };
                let _ = state.compare_exchange(
                    STATE_BUSY,
                    target,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
    }

    /// Security key indicator state `time` milliseconds after the latest touch step began.
    pub fn security_key(&self, time: u64) -> Option<SecurityKey> {
        let state = self.touch_state()?;
        if state != StepState::Busy {
            return Some(SecurityKey {
                time: KEY_PLUG_MS,
                light: if state == StepState::Done {
                    SecurityKeyLight::Touched
                } else {
                    SecurityKeyLight::Off
                },
            });
        }
        let light = if time >= KEY_PLUG_MS && ((time - KEY_PLUG_MS) / KEY_BLINK_MS).is_multiple_of(2) {
            SecurityKeyLight::On
        } else {
            SecurityKeyLight::Off
        };
        Some(SecurityKey { time, light })
    }

    /// Milliseconds until the next security key animation frame after `time`, when active.
    pub fn key_frame_delay(&self, time: u64) -> Option<u64> {
        if self.touch_state() != Some(StepState::Busy) {
            return None;
        }
        Some(if time < KEY_PLUG_MS {
            KEY_FRAME_MS.min(KEY_PLUG_MS - time)
        } else {
            KEY_BLINK_MS
        })
    }

    fn touch_state(&self) -> Option<StepState> {
        self.entries.iter().rev().find_map(|entry| match entry {
            TaskEntry::Step {
                waits: StepKind::Touch,
                state,
                ..
            } => Some(StepState::from_u8(state.load(Ordering::Acquire))),
            _ => None,
        })
    }

    /// Whether `logs`, taken in sequence, show an active spinner.
    pub fn spinning<L: Borrow<TaskLog>>(logs: &[L]) -> bool {
        let entries: Vec<&TaskEntry> = logs
            .iter()
            .flat_map(|log| log.borrow().entries.iter())
            .collect();
        spinner_index(&entries).is_some()
    }

    /// Lay out `logs` into rows of at most `columns` terminal columns, separated by blank rows
    /// between paragraphs, with the active spinner at `frame`.
    pub fn rows<L: Borrow<TaskLog>>(logs: &[L], columns: usize, frame: usize) -> Vec<TaskRow> {
        let entries: Vec<&TaskEntry> = logs
            .iter()
            .flat_map(|log| log.borrow().entries.iter())
            .collect();
        let active_spinner = spinner_index(&entries);
        let mut rows: Vec<TaskRow> = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            let spinner = if active_spinner == Some(i) {
                SPINNER[frame % SPINNER.len()]
            } else {
                ""
            };
            for block in entry_blocks(entry, spinner) {
                let laid_out = block_rows(&block, columns);
                if laid_out.is_empty() {
                    continue;
                }
                if !rows.is_empty() {
                    rows.push(TaskRow::default());
                }
                for row in laid_out {
                    rows.push(to_row(&row));
                }
            }
        }
        rows
    }
}

fn spinner_index(entries: &[&TaskEntry]) -> Option<usize> {
    let last_busy = entries.iter().rposition(|entry| {
        matches!(entry, TaskEntry::Step { state, .. } if state.load(Ordering::Acquire) == STATE_BUSY)
    })?;
    match entries[last_busy] {
        TaskEntry::Step {
            waits: StepKind::Work,
            ..
        } => Some(last_busy),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct Cell {
    ch: String,
    tone: DialogTone,
    url: Option<String>,
    glued: bool,
}

enum Block {
    Paragraph(Vec<Vec<Cell>>),
    Quote(String),
}

/// Grapheme clusters of `text` segmented after replacing control characters with their
/// one-codepoint Control Pictures glyphs, returning slices of the original `text`.
pub fn drawn_characters(text: &str) -> Vec<&str> {
    let shown = show_controls(text);
    let mut indices = text.char_indices();
    let mut start_byte = 0usize;
    let mut out = Vec::new();
    for cluster in graphemes(&shown) {
        let count = cluster.chars().count();
        for _ in 0..count {
            let _ = indices.next();
        }
        let end_byte = indices.clone().next().map_or(text.len(), |(idx, _)| idx);
        out.push(&text[start_byte..end_byte]);
        start_byte = end_byte;
    }
    out
}

fn web_address_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"https?://\S*[^\s.,;:!?)\]'\"…]"#).expect("web address regex")
    })
}

/// Byte ranges `(start, end)` of every web address in `text`, excluding trailing clause punctuation.
pub fn web_addresses(text: &str) -> Vec<(usize, usize)> {
    web_address_regex()
        .find_iter(text)
        .map(|m| (m.start(), m.end()))
        .collect()
}

fn link_addresses(cells: &[Cell]) -> Vec<Cell> {
    let mut text = String::new();
    for cell in cells {
        text.push_str(&cell.ch);
    }
    let mut linked = cells.to_vec();
    for (start_byte, end_byte) in web_addresses(&text) {
        let matched = &text[start_byte..end_byte];
        let from = cp_len(&text[..start_byte]);
        let to = from + cp_len(matched);
        let mut covered = Vec::new();
        let mut at = 0usize;
        for (i, cell) in cells.iter().enumerate() {
            if at >= from && at < to {
                covered.push(i);
            }
            at += cp_len(&cell.ch);
        }
        if covered.iter().all(|&i| cells[i].url.is_none()) {
            for i in covered {
                linked[i].url = Some(matched.to_owned());
            }
        }
    }
    linked
}

fn entry_blocks(entry: &TaskEntry, spinner: &str) -> Vec<Block> {
    if let TaskEntry::Quote { lines } = entry {
        return vec![Block::Quote(lines.join("\n"))];
    }

    let (parts, step_info) = match entry {
        TaskEntry::Text { text } => (text.as_slice(), None),
        TaskEntry::Step { text, waits, state } => (
            text.as_slice(),
            Some((*waits, StepState::from_u8(state.load(Ordering::Acquire)))),
        ),
        TaskEntry::Quote { .. } => unreachable!(),
    };

    let mut blocks: Vec<Block> = Vec::new();
    let mut lines: Vec<Vec<Cell>> = Vec::new();
    let mut line: Vec<Cell> = Vec::new();

    let end_line = |line: &mut Vec<Cell>, lines: &mut Vec<Vec<Cell>>| {
        let first = line.iter().position(|c| c.ch != " ");
        let last = line.iter().rposition(|c| c.ch != " ");
        if let (Some(first), Some(last)) = (first, last) {
            let points = &line[first..=last];
            let mut joined = String::new();
            for cell in points {
                joined.push_str(&cell.ch);
            }
            let mut at = 0usize;
            let characters: Vec<Cell> = drawn_characters(&joined)
                .into_iter()
                .map(|ch| {
                    let base = &points[at];
                    at += cp_len(ch);
                    Cell {
                        ch: ch.to_owned(),
                        tone: base.tone,
                        url: base.url.clone(),
                        glued: base.glued,
                    }
                })
                .collect();
            lines.push(link_addresses(&characters));
        }
        line.clear();
    };

    let end_paragraph =
        |line: &mut Vec<Cell>, lines: &mut Vec<Vec<Cell>>, blocks: &mut Vec<Block>| {
            end_line(line, lines);
            if !lines.is_empty() {
                blocks.push(Block::Paragraph(std::mem::take(lines)));
            }
        };

    for part in parts {
        if let TaskPart::Quote(quoted) = part {
            end_paragraph(&mut line, &mut lines, &mut blocks);
            blocks.push(Block::Quote(quoted.clone()));
            continue;
        }
        let tone = match part {
            TaskPart::Name(_) | TaskPart::Link { .. } => DialogTone::Name,
            TaskPart::Words(_) => DialogTone::Bright,
            TaskPart::Quote(_) => unreachable!(),
        };
        let url = part.url().map(str::to_owned);
        for (i, piece) in part.text().split('\n').enumerate() {
            if i > 0 {
                end_line(&mut line, &mut lines);
            }
            for ch in piece.chars() {
                line.push(Cell {
                    ch: ch.to_string(),
                    tone,
                    url: url.clone(),
                    glued: false,
                });
            }
        }
    }

    if let Some((waits, state)) = step_info {
        if waits == StepKind::Work {
            for (i, ch) in WAIT_DOTS.chars().enumerate() {
                line.push(Cell {
                    ch: ch.to_string(),
                    tone: DialogTone::Bright,
                    url: None,
                    glued: i > 0,
                });
            }
        }
        let (glyph, glyph_tone) = match state {
            StepState::Busy => (spinner, DialogTone::Busy),
            StepState::Done => ("✓", DialogTone::Done),
            StepState::Failed => ("✗", DialogTone::Failed),
            StepState::Left => ("", DialogTone::Bright),
        };
        if !glyph.is_empty() && state != StepState::Left {
            line.push(Cell {
                ch: " ".to_owned(),
                tone: DialogTone::Bright,
                url: None,
                glued: true,
            });
            line.push(Cell {
                ch: glyph.to_owned(),
                tone: glyph_tone,
                url: None,
                glued: true,
            });
        }
    }

    end_paragraph(&mut line, &mut lines, &mut blocks);
    blocks
}

fn block_rows(block: &Block, columns: usize) -> Vec<Vec<Cell>> {
    match block {
        Block::Paragraph(lines) => lines.iter().flat_map(|line| wrap(line, columns)).collect(),
        Block::Quote(text) => {
            let lines: Vec<&str> = text
                .split('\n')
                .map(|line| line.trim_end_matches(' '))
                .collect();
            let Some(first) = lines.iter().position(|line| !line.is_empty()) else {
                return Vec::new();
            };
            let Some(last) = lines.iter().rposition(|line| !line.is_empty()) else {
                return Vec::new();
            };
            let max_indent = columns.saturating_sub(1);
            let indent: Vec<Cell> = QUOTE_INDENT
                .chars()
                .take(max_indent)
                .map(|ch| Cell {
                    ch: ch.to_string(),
                    tone: DialogTone::Plain,
                    url: None,
                    glued: false,
                })
                .collect();
            let width = columns.saturating_sub(indent.len());
            lines[first..=last]
                .iter()
                .flat_map(|line| {
                    let raw_cells: Vec<Cell> = drawn_characters(line)
                        .into_iter()
                        .map(|ch| Cell {
                            ch: ch.to_owned(),
                            tone: DialogTone::Plain,
                            url: None,
                            glued: false,
                        })
                        .collect();
                    let linked = link_addresses(&raw_cells);
                    wrap(&linked, width).into_iter().map(|row| {
                        let mut full = indent.clone();
                        full.extend(row);
                        full
                    })
                })
                .collect()
        }
    }
}

fn wrap(cells: &[Cell], columns: usize) -> Vec<Vec<Cell>> {
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    let mut at = 0usize;
    loop {
        let mut fit = at;
        let mut used = 0usize;
        while fit < cells.len() {
            used += shown_cells(&cells[fit].ch).len();
            if used > columns {
                break;
            }
            fit += 1;
        }
        if fit == cells.len() {
            break;
        }
        fit = fit.max(at + 1);
        let search_end = fit.min(cells.len() - 1);
        let found_space =
            (at..=search_end)
                .rev()
                .find(|&i| cells[i].ch == " " && !cells[i].glued);

        let broke_at_space = if let Some(space) = found_space {
            let mut word_end = space;
            while word_end > at && cells[word_end - 1].ch == " " {
                word_end -= 1;
            }
            if word_end > at {
                rows.push(cells[at..word_end].to_vec());
                at = space + 1;
                while at < cells.len() && cells[at].ch == " " {
                    at += 1;
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        if !broke_at_space {
            while fit > at + 1 && fit < cells.len() && cells[fit].glued {
                fit -= 1;
            }
            rows.push(cells[at..fit].to_vec());
            at = fit;
        }
    }
    if at < cells.len() || rows.is_empty() {
        rows.push(cells[at..].to_vec());
    }
    rows
}

fn to_row(cells: &[Cell]) -> TaskRow {
    let mut spans: Vec<DialogSpan> = Vec::new();
    let mut text = String::new();
    let mut at = 0usize;
    for cell in cells {
        let to = at + cp_len(&cell.ch);
        text.push_str(&cell.ch);
        if let Some(last) = spans.last_mut()
            && last.tone == cell.tone
            && last.url == cell.url
        {
            last.to = to;
        } else {
            spans.push(DialogSpan {
                from: at,
                to,
                tone: cell.tone,
                url: cell.url.clone(),
            });
        }
        at = to;
    }
    TaskRow { text, spans }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://github.com/octo/repo/pull/7";

    fn texts_of(log: &TaskLog, columns: usize) -> Vec<String> {
        TaskLog::rows(std::slice::from_ref(log), columns, 0)
            .into_iter()
            .map(|r| r.text)
            .collect()
    }

    #[test]
    fn say_merges_matching_parts_and_keeps_quotes_apart() {
        let built = say([
            TaskPart::Words("Pushing ".into()),
            TaskPart::Name("feature".into()),
            TaskPart::Words(" to ".into()),
            TaskPart::Name("origin".into()),
        ]);
        assert_eq!(
            built,
            vec![
                TaskPart::Words("Pushing ".into()),
                TaskPart::Name("feature".into()),
                TaskPart::Words(" to ".into()),
                TaskPart::Name("origin".into()),
            ]
        );

        let quotes = say([TaskPart::Quote("one".into()), TaskPart::Quote("two".into())]);
        assert_eq!(
            quotes,
            vec![TaskPart::Quote("one".into()), TaskPart::Quote("two".into())]
        );

        let merged = say([
            TaskPart::Words("a".into()),
            TaskPart::Words(String::new()),
            TaskPart::Words("b".into()),
            TaskPart::Link {
                text: "x".into(),
                url: URL.into(),
            },
            TaskPart::Link {
                text: "y".into(),
                url: URL.into(),
            },
        ]);
        assert_eq!(
            merged,
            vec![
                TaskPart::Words("ab".into()),
                TaskPart::Link {
                    text: "xy".into(),
                    url: URL.into(),
                },
            ]
        );
    }

    #[test]
    fn plain_text_formats_prose_and_quotes_as_sentences() {
        let msg = say([
            TaskPart::Words("Failed: ".into()),
            TaskPart::Quote(" no  way\n\nnot now ".into()),
            TaskPart::Words(" Again.".into()),
        ]);
        assert_eq!(plain_text(&msg), "Failed: no way. not now. Again.");

        let bang = say([
            TaskPart::Words("Failed: ".into()),
            TaskPart::Quote("it broke!".into()),
        ]);
        assert_eq!(plain_text(&bang), "Failed: it broke!");
        assert_eq!(plain_text(&words("Push?\nYes.")), "Push? Yes.");
    }

    #[test]
    fn complete_and_stop_transition_running_steps() {
        let mut log = TaskLog::new();
        let failing = log.step_work(words("Failing"));
        log.stop();
        let waiting = log.step_work(words("Waiting"));
        log.complete();
        failing();
        waiting();
        assert_eq!(texts_of(&log, 40), vec!["Failing... ✗", "", "Waiting... ✓"]);

        let mut nested = TaskLog::new();
        let _outer = nested.step_work(words("Creating"));
        let _inner = nested.step(words("Touch the key"), StepKind::Person);
        nested.stop();
        assert_eq!(
            texts_of(&nested, 40),
            vec!["Creating...", "", "Touch the key ✗"]
        );
        assert!(!TaskLog::spinning(&[&nested]));
    }

    #[test]
    fn security_key_and_frame_delay_track_plug_and_blink_timing() {
        let mut non_touch = TaskLog::new();
        let _ = non_touch.step_work(words("Pushing"));
        let _ = non_touch.step(words("Waiting"), StepKind::Person);
        assert_eq!(non_touch.security_key(0), None);
        assert_eq!(non_touch.key_frame_delay(0), None);

        let mut touching = TaskLog::new();
        let done = touching.step(words("Touch the key"), StepKind::Touch);
        let states: Vec<SecurityKey> = [0, 349, 350, 649, 650, 949, 950]
            .into_iter()
            .map(|t| touching.security_key(t).expect("security key"))
            .collect();
        assert_eq!(
            states,
            vec![
                SecurityKey {
                    time: 0,
                    light: SecurityKeyLight::Off
                },
                SecurityKey {
                    time: 349,
                    light: SecurityKeyLight::Off
                },
                SecurityKey {
                    time: 350,
                    light: SecurityKeyLight::On
                },
                SecurityKey {
                    time: 649,
                    light: SecurityKeyLight::On
                },
                SecurityKey {
                    time: 650,
                    light: SecurityKeyLight::Off
                },
                SecurityKey {
                    time: 949,
                    light: SecurityKeyLight::Off
                },
                SecurityKey {
                    time: 950,
                    light: SecurityKeyLight::On
                },
            ]
        );
        let delays: Vec<Option<u64>> = [0, 16, 320, 336, 350, 650]
            .into_iter()
            .map(|t| touching.key_frame_delay(t))
            .collect();
        assert_eq!(
            delays,
            vec![Some(16), Some(16), Some(16), Some(14), Some(300), Some(300)]
        );

        done();
        assert_eq!(
            touching.security_key(0),
            Some(SecurityKey {
                time: 350,
                light: SecurityKeyLight::Touched
            })
        );
        assert_eq!(touching.key_frame_delay(0), None);

        let mut stopped = TaskLog::new();
        let _ = stopped.step(words("Touch the key"), StepKind::Touch);
        stopped.stop();
        assert_eq!(
            stopped.security_key(1000),
            Some(SecurityKey {
                time: 350,
                light: SecurityKeyLight::Off
            })
        );
    }

    #[test]
    fn rows_handles_graphemes_wrapping_quotes_carriage_returns_and_links() {
        let mut combined_grapheme = TaskLog::new();
        combined_grapheme.say(say([
            TaskPart::Words("ab".into()),
            TaskPart::Name("c".into()),
            TaskPart::Words("\u{0301}".into()),
        ]));
        let rows = TaskLog::rows(&[&combined_grapheme], 3, 0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "abc\u{0301}");
        assert_eq!(
            rows[0].spans,
            vec![
                DialogSpan {
                    from: 0,
                    to: 2,
                    tone: DialogTone::Bright,
                    url: None,
                },
                DialogSpan {
                    from: 2,
                    to: 4,
                    tone: DialogTone::Name,
                    url: None,
                },
            ]
        );

        let mut step_dots = TaskLog::new();
        let _ = step_dots.step_work(words("x".repeat(10)));
        for cols in [11, 12, 13, 14] {
            assert_eq!(texts_of(&step_dots, cols), vec!["xxxxxxxxxx", "... ◐"]);
        }

        let mut narrow_quote = TaskLog::new();
        narrow_quote.quote("ab\t  \n");
        assert_eq!(texts_of(&narrow_quote, 1), vec!["a", "b", "\t"]);
        assert_eq!(texts_of(&narrow_quote, 2), vec![" a", " b", " \t"]);
        assert_eq!(texts_of(&narrow_quote, 6), vec!["  ab\t"]);

        let mut wide_char = TaskLog::new();
        wide_char.say(words("a漢\nb"));
        assert_eq!(texts_of(&wide_char, 1), vec!["a", "漢", "b"]);

        let mut progress = TaskLog::new();
        progress.quote("Writing  50%\r");
        progress.quote("Writing 100%\r\nTo origin");
        progress.quote(" done\n");
        assert_eq!(
            texts_of(&progress, 40),
            vec!["  Writing 100%", "  To origin done"]
        );

        let mut adjoining_link = TaskLog::new();
        adjoining_link.say(say([
            TaskPart::Words("see https://a.test/".into()),
            TaskPart::Link {
                text: "x".into(),
                url: URL.into(),
            },
        ]));
        let [adjoining_row] = TaskLog::rows(&[&adjoining_link], 60, 0)
            .try_into()
            .expect("single row");
        assert_eq!(
            adjoining_row.spans,
            vec![
                DialogSpan {
                    from: 0,
                    to: 19,
                    tone: DialogTone::Bright,
                    url: None,
                },
                DialogSpan {
                    from: 19,
                    to: 20,
                    tone: DialogTone::Name,
                    url: Some(URL.into()),
                },
            ]
        );

        let address = "https://relay.example.test/a";
        let mut step_url = TaskLog::new();
        let _ = step_url.step_work(words(format!("Reading {address}")));
        let [url_row] = TaskLog::rows(&[&step_url], 60, 2)
            .try_into()
            .expect("single row");
        assert_eq!(url_row.text, format!("Reading {address}... ◑"));
        let linked_spans: Vec<DialogSpan> = url_row
            .spans
            .into_iter()
            .filter(|s| s.url.is_some())
            .collect();
        assert_eq!(
            linked_spans,
            vec![DialogSpan {
                from: 8,
                to: 8 + address.len(),
                tone: DialogTone::Bright,
                url: Some(address.into()),
            }]
        );
    }

    #[test]
    fn spinning_tracks_last_busy_step_across_multiple_logs() {
        let mut first = TaskLog::new();
        let _ = first.step_work(words("Merging"));
        let mut second = TaskLog::new();
        let touched = second.step(words("Touch the key"), StepKind::Person);
        assert!(!TaskLog::spinning(&[&first, &second]));
        touched();
        assert!(TaskLog::spinning(&[&first, &second]));

        let mut touch_wait = TaskLog::new();
        let _ = touch_wait.step_work(words("Merging"));
        let _ = touch_wait.step(words("Touch the key"), StepKind::Touch);
        assert!(!TaskLog::spinning(&[&touch_wait]));
        assert_eq!(texts_of(&touch_wait, 40), vec!["Merging...", "", "Touch the key"]);
    }

    #[test]
    fn rows_splits_inline_quotes_omits_blank_quotes_and_preserves_wrapped_quote_links() {
        let mut inline_quote = TaskLog::new();
        inline_quote.say(say([
            TaskPart::Words("Landing failed: ".into()),
            TaskPart::Quote("not mergeable".into()),
            TaskPart::Words(" Try again.".into()),
        ]));
        assert_eq!(
            texts_of(&inline_quote, 40),
            vec!["Landing failed:", "", "  not mergeable", "", "Try again."]
        );

        let mut blank_quotes = TaskLog::new();
        blank_quotes.quote("\n   \n");
        blank_quotes.say(words("Words."));
        blank_quotes.say(quote("\n\nreason   \n\n"));
        assert_eq!(texts_of(&blank_quotes, 40), vec!["Words.", "", "  reason"]);

        let long_url = format!("https://example.test/{}", "a".repeat(30));
        let mut wrapped_quote_url = TaskLog::new();
        wrapped_quote_url.quote(&format!("See {long_url}."));
        let laid_out = TaskLog::rows(&[&wrapped_quote_url], 40, 0);
        let row_texts: Vec<&str> = laid_out.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(
            row_texts,
            vec![
                "  See",
                &format!("  {}", &long_url[..38]),
                &format!("  {}.", &long_url[38..]),
            ]
        );
        assert_eq!(
            laid_out[1].spans,
            vec![
                DialogSpan {
                    from: 0,
                    to: 2,
                    tone: DialogTone::Plain,
                    url: None,
                },
                DialogSpan {
                    from: 2,
                    to: 40,
                    tone: DialogTone::Plain,
                    url: Some(long_url.clone()),
                },
            ]
        );
        assert_eq!(
            laid_out[2].spans[1],
            DialogSpan {
                from: 2,
                to: 2 + long_url.len() - 38,
                tone: DialogTone::Plain,
                url: Some(long_url),
            }
        );

        let out_log = std::sync::Mutex::new(TaskLog::new());
        out_log.write("from tool\n");
        let done = out_log.step_work(words("Working"));
        done();
        let inner = out_log.into_inner().unwrap();
        assert_eq!(texts_of(&inner, 40), vec!["  from tool", "", "Working... ✓"]);
    }
}
