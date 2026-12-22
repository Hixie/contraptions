use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use regex::Regex;

use crate::display::{
    CharRange, DisplayMode, character_at, display_column_of, source_column_of,
};
use crate::lines::lines_equal_text;

pub use crate::model::{LineEnding, LineEndingProvenance};

/// 0-based `(row, col)` cursor position in code-point coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorPoint {
    pub row: usize,
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastKill {
    None,
    Append,
    Prepend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct YankSpan {
    row: usize,
    col: usize,
    end_row: usize,
    end_col: usize,
}

static NEXT_EDIT_BUFFER_REVISION: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_buffer_revision() -> u64 {
    NEXT_EDIT_BUFFER_REVISION.fetch_add(1, Ordering::Relaxed)
}

/// Pure multi-line text buffer with grapheme-aware motion, Emacs kill ring,
/// mark/region operations, and line-ending provenance tracking.
#[derive(Debug, Clone)]
pub struct EditBuffer {
    lines: Vec<String>,
    pub row: usize,
    pub col: usize,
    pub mark: Option<CursorPoint>,
    pub kill_ring: Vec<String>,
    goal_col: Option<usize>,
    yank_index: Option<usize>,
    last_yank: Option<YankSpan>,
    last_kill: LastKill,
    original: String,
    line_endings: Vec<Option<LineEndingProvenance>>,
    may_be_dirty: Cell<bool>,
    revision: u64,
}

impl EditBuffer {
    pub fn new(text: &str) -> Self {
        Self::with_line_endings(text, &[])
    }

    pub fn with_line_endings(
        text: &str,
        line_endings: &[Option<LineEndingProvenance>],
    ) -> Self {
        let lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
        let endings = (0..lines.len())
            .map(|i| line_endings.get(i).copied().flatten())
            .collect();
        Self {
            lines,
            row: 0,
            col: 0,
            mark: None,
            kill_ring: Vec::new(),
            goal_col: None,
            yank_index: None,
            last_yank: None,
            last_kill: LastKill::None,
            original: text.to_owned(),
            line_endings: endings,
            may_be_dirty: Cell::new(false),
            revision: next_buffer_revision(),
        }
    }

    #[inline]
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    #[inline]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    #[inline]
    fn mark_mutated(&mut self) {
        self.may_be_dirty.set(true);
        self.revision = next_buffer_revision();
    }

    /// Code-point column where the character after the cursor begins, or line length at end.
    pub fn character_end(&self) -> usize {
        self.char_range_at(self.row, self.col).end
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn dirty(&self) -> bool {
        if !self.may_be_dirty.get() {
            return false;
        }
        let is_dirty = !lines_equal_text(&self.lines, &self.original);
        if !is_dirty {
            self.may_be_dirty.set(false);
        }
        is_dirty
    }

    pub fn set_baseline(&mut self, text: impl Into<String>) {
        self.original = text.into();
        self.mark_mutated();
    }

    pub fn set_line(&mut self, row: usize, text: String) {
        if let Some(slot) = self.lines.get_mut(row) {
            *slot = text;
            self.mark_mutated();
        }
    }

    pub fn lines_mut(&mut self) -> &mut [String] {
        self.mark_mutated();
        &mut self.lines
    }

    pub fn baseline(&self) -> &str {
        &self.original
    }

    pub fn line_ending_provenance(&self) -> &[Option<LineEndingProvenance>] {
        &self.line_endings
    }

    pub fn set_line_ending_provenance(&mut self, line_endings: &[Option<LineEndingProvenance>]) {
        self.line_endings = (0..self.lines.len())
            .map(|i| line_endings.get(i).copied().flatten())
            .collect();
    }

    pub fn set_text(
        &mut self,
        text: &str,
        row: usize,
        col: usize,
        line_endings: &[Option<LineEndingProvenance>],
    ) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        self.mark = None;
        self.lines = text.split('\n').map(str::to_owned).collect();
        self.line_endings = (0..self.lines.len())
            .map(|i| line_endings.get(i).copied().flatten())
            .collect();
        self.row = row.min(self.lines.len() - 1);
        self.col = col.min(self.line_len(self.row));
        self.mark_mutated();
    }

    pub fn splice_lines(
        &mut self,
        row: usize,
        count: usize,
        replacement: Vec<String>,
        cursor_row: usize,
        cursor_col: usize,
    ) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        let start = row.min(self.lines.len());
        let end = start.saturating_add(count).min(self.lines.len());
        let actual_count = end - start;
        let removed_endings: Vec<Option<LineEndingProvenance>> =
            self.line_endings[start..end].to_vec();
        let replacement_endings: Vec<Option<LineEndingProvenance>> =
            if actual_count == replacement.len() {
                removed_endings
            } else if actual_count == 0 {
                vec![None; replacement.len()]
            } else {
                let inherited = removed_endings.iter().rev().flatten().copied().next();
                vec![inherited; replacement.len()]
            };
        self.lines.splice(start..end, replacement);
        self.line_endings.splice(start..end, replacement_endings);
        if self.lines.is_empty() {
            self.lines.push(String::new());
            self.line_endings.push(None);
        }
        self.row = row.saturating_add(cursor_row).min(self.lines.len() - 1);
        self.col = cursor_col.min(self.line_len(self.row));
        self.mark_mutated();
    }

    fn chars_of(&self, row: usize) -> Vec<char> {
        self.lines
            .get(row)
            .map_or_else(Vec::new, |s| s.chars().collect())
    }

    fn line_len(&self, row: usize) -> usize {
        self.lines.get(row).map_or(0, |s| s.chars().count())
    }

    fn char_range_at(&self, row: usize, col: usize) -> CharRange {
        let cps = self.chars_of(row);
        character_at(&cps, col)
    }

    pub fn current_line_length(&self) -> usize {
        self.line_len(self.row)
    }

    pub fn place(&mut self, row: usize, col: usize) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        self.row = row.min(self.lines.len() - 1);
        self.col = col.min(self.line_len(self.row));
    }

    fn reset_goal(&mut self) {
        self.goal_col = None;
    }

    fn end_kill(&mut self) {
        self.last_kill = LastKill::None;
    }

    fn end_yank(&mut self) {
        self.yank_index = None;
        self.last_yank = None;
    }

    pub fn move_left(&mut self) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        if self.col > 0 {
            self.col = self.char_range_at(self.row, self.col - 1).start;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.line_len(self.row);
        }
    }

    pub fn move_right(&mut self) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        if self.col < self.line_len(self.row) {
            self.col = self.char_range_at(self.row, self.col).end;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    pub fn move_up(&mut self) {
        self.move_rows(-1);
    }

    pub fn move_down(&mut self) {
        self.move_rows(1);
    }

    pub fn move_rows(&mut self, delta: isize) {
        self.end_kill();
        self.end_yank();
        let goal = match self.goal_col {
            Some(g) => g,
            None => {
                let text = self.lines.get(self.row).map_or("", String::as_str);
                let g = display_column_of(text, DisplayMode::Pictures, self.col);
                self.goal_col = Some(g);
                g
            }
        };
        let max_row = self.lines.len() - 1;
        self.row = if delta < 0 {
            self.row.saturating_sub(delta.unsigned_abs())
        } else {
            self.row.saturating_add(delta.unsigned_abs()).min(max_row)
        };
        let text = self.lines.get(self.row).map_or("", String::as_str);
        self.col = source_column_of(text, DisplayMode::Pictures, goal);
    }

    pub fn move_line_start(&mut self) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        self.col = 0;
    }

    pub fn move_line_end(&mut self) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        self.col = self.line_len(self.row);
    }

    pub fn move_buffer_start(&mut self) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        self.row = 0;
        self.col = 0;
    }

    pub fn move_buffer_end(&mut self) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        self.row = self.lines.len() - 1;
        self.col = self.line_len(self.row);
    }

    pub fn move_word_forward(&mut self) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        let pos = self.next_word_end(self.row, self.col);
        self.row = pos.row;
        self.col = pos.col;
    }

    pub fn move_word_backward(&mut self) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        let pos = self.prev_word_start(self.row, self.col);
        self.row = pos.row;
        self.col = pos.col;
    }

    pub fn word_end_forward(&self) -> CursorPoint {
        self.next_word_end(self.row, self.col)
    }

    pub fn word_start_backward(&self) -> CursorPoint {
        self.prev_word_start(self.row, self.col)
    }

    pub fn set_mark(&mut self) {
        self.mark = Some(CursorPoint {
            row: self.row,
            col: self.col,
        });
    }

    pub fn insert(&mut self, s: &str) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        if s.is_empty() {
            return;
        }
        self.insert_raw(s);
    }

    fn insert_segment(&mut self, seg: &str) {
        if seg.is_empty() {
            return;
        }
        let line = &mut self.lines[self.row];
        let (idx, byte_idx) = char_col_to_byte(line, self.col);
        line.insert_str(byte_idx, seg);
        self.col = idx + seg.chars().count();
        self.mark_mutated();
    }

    pub fn insert_char(&mut self, ch: char) {
        let line = &mut self.lines[self.row];
        let (idx, byte_idx) = char_col_to_byte(line, self.col);
        line.insert(byte_idx, ch);
        self.col = idx + 1;
        self.mark_mutated();
    }

    pub fn insert_newline(&mut self) {
        self.insert_newline_at(None, "");
    }

    pub fn insert_newline_at(&mut self, end_column: Option<usize>, new_boundary_suffix: &str) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        self.split_line(end_column, new_boundary_suffix);
    }

    fn split_line(&mut self, end_column: Option<usize>, new_boundary_suffix: &str) {
        let cps = self.chars_of(self.row);
        let end = end_column.unwrap_or(cps.len()).min(cps.len());
        let split = self.col.min(end);
        let suffix = &cps[end..];
        let mut before: String = cps[..split].iter().collect();
        if suffix.is_empty() {
            before.push_str(new_boundary_suffix);
        } else {
            before.extend(suffix);
        }
        let mut after: String = cps[split..end].iter().collect();
        after.extend(suffix);
        let ending = self.line_endings[self.row];
        self.lines.splice(self.row..=self.row, [before, after]);
        self.line_endings
            .splice(self.row..=self.row, [ending, ending]);
        self.row += 1;
        self.col = 0;
        self.mark_mutated();
    }

    pub fn delete_backward(&mut self) {
        self.delete_backward_at(None);
    }

    pub fn delete_backward_at(&mut self, previous_end_column: Option<usize>) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        if self.col > 0 {
            let mut cps = self.chars_of(self.row);
            let range = character_at(&cps, self.col - 1);
            cps.drain(range.start..range.end);
            self.lines[self.row] = cps.into_iter().collect();
            self.col = range.start;
            self.mark_mutated();
        } else if self.row > 0 {
            let previous = self.chars_of(self.row - 1);
            let previous_end = previous_end_column
                .unwrap_or(previous.len())
                .min(previous.len());
            let mut joined: String = previous[..previous_end].iter().collect();
            joined.push_str(&self.lines[self.row]);
            self.lines[self.row - 1] = joined;
            self.line_endings[self.row - 1] = self.line_endings[self.row];
            self.lines.remove(self.row);
            self.line_endings.remove(self.row);
            self.row -= 1;
            self.col = previous_end;
            self.mark_mutated();
        }
    }

    pub fn delete_forward(&mut self) {
        self.delete_forward_at(None);
    }

    pub fn delete_forward_at(&mut self, end_column: Option<usize>) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        let mut cps = self.chars_of(self.row);
        let end = end_column.unwrap_or(cps.len()).min(cps.len());
        if self.col < end {
            let next = character_at(&cps, self.col).end.min(end);
            cps.drain(self.col..next);
            self.lines[self.row] = cps.into_iter().collect();
            self.mark_mutated();
        } else if self.col == end && self.row + 1 < self.lines.len() {
            let mut joined: String = cps[..end].iter().collect();
            joined.push_str(&self.lines[self.row + 1]);
            self.lines[self.row] = joined;
            self.line_endings[self.row] = self.line_endings[self.row + 1];
            self.lines.remove(self.row + 1);
            self.line_endings.remove(self.row + 1);
            self.mark_mutated();
        }
    }

    pub fn kill_line_at(&mut self, end_column: Option<usize>) {
        self.reset_goal();
        self.end_yank();
        let cps = self.chars_of(self.row);
        let end = end_column.unwrap_or(cps.len()).min(cps.len());
        if self.col < end {
            let killed: String = cps[self.col..end].iter().collect();
            let mut kept: String = cps[..self.col].iter().collect();
            kept.extend(&cps[end..]);
            self.lines[self.row] = kept;
            self.mark_mutated();
            self.push_kill(killed, LastKill::Append);
        } else if self.col == end && self.row + 1 < self.lines.len() {
            let transport: String = cps[end..].iter().collect();
            let mut joined: String = cps[..end].iter().collect();
            joined.push_str(&self.lines[self.row + 1]);
            self.lines[self.row] = joined;
            self.line_endings[self.row] = self.line_endings[self.row + 1];
            self.lines.remove(self.row + 1);
            self.line_endings.remove(self.row + 1);
            self.mark_mutated();
            self.push_kill(format!("{transport}\n"), LastKill::Append);
        }
    }

    pub fn kill_whole_line(&mut self) {
        self.reset_goal();
        self.end_yank();
        let had_newline = self.row + 1 < self.lines.len();
        let mut killed = self.lines[self.row].clone();
        if had_newline {
            killed.push('\n');
        }
        if self.lines.len() == 1 {
            self.lines[0].clear();
        } else {
            if self.row + 1 == self.lines.len() {
                self.line_endings[self.row - 1] = self.line_endings[self.row];
            }
            self.lines.remove(self.row);
            self.line_endings.remove(self.row);
            if self.row >= self.lines.len() {
                self.row = self.lines.len() - 1;
            }
        }
        self.col = 0;
        self.mark_mutated();
        self.push_kill(killed, LastKill::Append);
    }

    pub fn kill_word_forward(&mut self) {
        self.reset_goal();
        self.end_yank();
        let end = self.next_word_end(self.row, self.col);
        let killed = self.cut(self.row, self.col, end.row, end.col);
        self.push_kill(killed, LastKill::Append);
    }

    pub fn kill_word_backward(&mut self) {
        self.reset_goal();
        self.end_yank();
        let start = self.prev_word_start(self.row, self.col);
        let killed = self.cut(start.row, start.col, self.row, self.col);
        self.row = start.row;
        self.col = start.col;
        self.push_kill(killed, LastKill::Prepend);
    }

    pub fn kill_region(&mut self) {
        self.reset_goal();
        self.end_yank();
        let Some(mark) = self.mark else {
            return;
        };
        let (a, b) = order_points(
            mark,
            CursorPoint {
                row: self.row,
                col: self.col,
            },
        );
        let killed = self.cut(a.row, a.col, b.row, b.col);
        self.row = a.row;
        self.col = a.col;
        self.mark = None;
        self.push_kill(killed, LastKill::Append);
    }

    pub fn copy_region(&mut self) {
        self.reset_goal();
        self.end_yank();
        let Some(mark) = self.mark else {
            return;
        };
        let (a, b) = order_points(
            mark,
            CursorPoint {
                row: self.row,
                col: self.col,
            },
        );
        let copied = self.slice_range(a.row, a.col, b.row, b.col);
        self.mark = None;
        self.push_kill(copied, LastKill::Append);
    }

    pub fn yank(&mut self) {
        self.reset_goal();
        self.end_kill();
        if self.kill_ring.is_empty() {
            return;
        }
        self.yank_index = Some(0);
        let entry = self.kill_ring[0].clone();
        self.insert_yank(&entry);
    }

    pub fn yank_pop(&mut self) {
        self.reset_goal();
        self.end_kill();
        let (Some(idx), Some(span)) = (self.yank_index, self.last_yank) else {
            return;
        };
        if self.kill_ring.is_empty() {
            return;
        }
        self.cut(span.row, span.col, span.end_row, span.end_col);
        self.row = span.row;
        self.col = span.col;
        let next_idx = (idx + 1) % self.kill_ring.len();
        self.yank_index = Some(next_idx);
        let entry = self.kill_ring[next_idx].clone();
        self.insert_yank(&entry);
    }

    fn insert_yank(&mut self, s: &str) {
        let start_row = self.row;
        let start_col = self.col;
        self.insert_raw(s);
        self.last_yank = Some(YankSpan {
            row: start_row,
            col: start_col,
            end_row: self.row,
            end_col: self.col,
        });
    }

    fn insert_raw(&mut self, s: &str) {
        for (idx, seg) in s.split('\n').enumerate() {
            if idx > 0 {
                self.split_line(None, "");
            }
            self.insert_segment(seg);
        }
    }

    fn push_kill(&mut self, text: String, mode: LastKill) {
        if text.is_empty() {
            return;
        }
        if self.last_kill != LastKill::None && !self.kill_ring.is_empty() {
            if mode == LastKill::Prepend {
                self.kill_ring[0] = format!("{text}{}", self.kill_ring[0]);
            } else {
                self.kill_ring[0].push_str(&text);
            }
        } else {
            self.kill_ring.insert(0, text);
        }
        self.last_kill = mode;
        self.yank_index = None;
        self.last_yank = None;
    }

    pub fn lowercase_word(&mut self) {
        self.transform_word(|s| s.to_lowercase());
    }

    pub fn uppercase_word(&mut self) {
        self.transform_word(|s| s.to_uppercase());
    }

    pub fn capitalize_word(&mut self) {
        self.transform_word(|s| {
            let Some(m) = letter_or_number_re().find(s) else {
                return s.to_owned();
            };
            let i = m.start();
            let Some(ch) = s[i..].chars().next() else {
                return s.to_owned();
            };
            let after = i + ch.len_utf8();
            format!("{}{}{}", &s[..i], ch.to_uppercase(), s[after..].to_lowercase())
        });
    }

    fn transform_word(&mut self, f: impl FnOnce(&str) -> String) {
        self.reset_goal();
        self.end_kill();
        self.end_yank();
        let end = self.next_word_end(self.row, self.col);
        if end.row != self.row {
            self.col = self.line_len(self.row);
            return;
        }
        let mut cps = self.chars_of(self.row);
        let seg: String = cps[self.col..end.col].iter().collect();
        let replaced: Vec<char> = f(&seg).chars().collect();
        let new_len = replaced.len();
        cps.splice(self.col..end.col, replaced);
        self.lines[self.row] = cps.into_iter().collect();
        self.col += new_len;
        self.mark_mutated();
    }

    fn slice_range(&self, a_row: usize, a_col: usize, b_row: usize, b_col: usize) -> String {
        if a_row == b_row {
            let cps = self.chars_of(a_row);
            return cps[a_col.min(cps.len())..b_col.min(cps.len())]
                .iter()
                .collect();
        }
        let first = self.chars_of(a_row);
        let last = self.chars_of(b_row);
        let mut parts = Vec::with_capacity(b_row - a_row + 1);
        parts.push(first[a_col.min(first.len())..].iter().collect::<String>());
        for r in (a_row + 1)..b_row {
            parts.push(self.lines[r].clone());
        }
        parts.push(last[..b_col.min(last.len())].iter().collect::<String>());
        parts.join("\n")
    }

    fn cut(&mut self, a_row: usize, a_col: usize, b_row: usize, b_col: usize) -> String {
        if a_row == b_row {
            let mut cps = self.chars_of(a_row);
            let s = a_col.min(cps.len());
            let e = b_col.min(cps.len());
            if s == e {
                return String::new();
            }
            self.mark_mutated();
            let out: String = cps.drain(s..e).collect();
            self.lines[a_row] = cps.into_iter().collect();
            return out;
        }
        self.mark_mutated();
        let first = self.chars_of(a_row);
        let last = self.chars_of(b_row);
        let out = self.slice_range(a_row, a_col, b_row, b_col);
        let mut joined: String = first[..a_col.min(first.len())].iter().collect();
        joined.extend(&last[b_col.min(last.len())..]);
        self.line_endings[a_row] = self.line_endings[b_row];
        self.lines.splice(a_row..=b_row, [joined]);
        self.line_endings.drain((a_row + 1)..=b_row);
        out
    }

    fn next_word_end(&self, row: usize, col: usize) -> CursorPoint {
        let mut r = row;
        let mut c = col;
        loop {
            let cps = self.chars_of(r);
            if c >= cps.len() {
                if r + 1 < self.lines.len() {
                    r += 1;
                    c = 0;
                    continue;
                }
                return CursorPoint { row: r, col: c };
            }
            if is_word_char(cps[c]) {
                while c < cps.len() && is_word_char(cps[c]) {
                    c += 1;
                }
                return CursorPoint { row: r, col: c };
            }
            c += 1;
        }
    }

    fn prev_word_start(&self, row: usize, col: usize) -> CursorPoint {
        let mut r = row;
        let mut c = col;
        loop {
            if c == 0 {
                if r > 0 {
                    r -= 1;
                    c = self.line_len(r);
                    continue;
                }
                return CursorPoint { row: r, col: c };
            }
            let cps = self.chars_of(r);
            if is_word_char(cps[c - 1]) {
                while c > 0 && is_word_char(cps[c - 1]) {
                    c -= 1;
                }
                return CursorPoint { row: r, col: c };
            }
            c -= 1;
        }
    }
}

fn word_char_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[\p{L}\p{M}\p{N}_]\z").expect("word char regex"))
}

fn letter_or_number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\p{L}\p{N}]").expect("letter/number regex"))
}

fn is_word_char(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_alphanumeric() || ch == '_';
    }
    let mut buf = [0u8; 4];
    word_char_re().is_match(ch.encode_utf8(&mut buf))
}

fn char_col_to_byte(line: &str, col: usize) -> (usize, usize) {
    let mut seen = 0usize;
    for (byte_idx, _) in line.char_indices() {
        if seen == col {
            return (col, byte_idx);
        }
        seen += 1;
    }
    (seen, line.len())
}

fn order_points(a: CursorPoint, b: CursorPoint) -> (CursorPoint, CursorPoint) {
    if a.row < b.row || (a.row == b.row && a.col <= b.col) {
        (a, b)
    } else {
        (b, a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(b: &EditBuffer) -> (usize, usize) {
        (b.row, b.col)
    }

    #[test]
    fn grapheme_and_wide_goal_column_motion() {
        let mut b = EditBuffer::new("e\u{0301}👍🏽x");
        let mut cols = Vec::new();
        for _ in 0..3 {
            b.move_right();
            cols.push(b.col);
        }
        for _ in 0..3 {
            b.move_left();
            cols.push(b.col);
        }
        assert_eq!(cols, vec![2, 4, 5, 4, 2, 0]);

        let mut disp = EditBuffer::new("abc\nae\u{0301}x\n漢字ab");
        disp.col = 2;
        disp.move_down();
        assert_eq!(at(&disp), (1, 3));
        disp.move_down();
        assert_eq!(at(&disp), (2, 1));
        disp.move_right();
        disp.move_up();
        assert_eq!(at(&disp), (1, 4));

        let mut wide_goal = EditBuffer::new("漢字ab\nabcdef");
        wide_goal.col = 2;
        wide_goal.move_rows(-3);
        assert_eq!(at(&wide_goal), (0, 2));
        wide_goal.move_down();
        assert_eq!(at(&wide_goal), (1, 4));

        let mut ctrl = EditBuffer::new("\x01\u{0301}z");
        ctrl.move_right();
        assert_eq!(ctrl.col, 2);
    }

    #[test]
    fn deletion_crlf_transport_and_line_ending_provenance() {
        let mut inside = EditBuffer::new("ae\u{0301}b");
        inside.col = 2;
        inside.delete_backward();
        assert_eq!((inside.lines[0].as_str(), inside.col), ("ab", 1));

        let mut split = EditBuffer::new("ab\r\ncd\r\n");
        split.col = 2;
        split.insert_newline_at(Some(2), "");
        assert_eq!(split.text(), "ab\r\n\r\ncd\r\n");

        let mut killed = EditBuffer::new("ab\r\ncd\r\n");
        killed.col = 2;
        killed.kill_line_at(Some(2));
        assert_eq!(killed.text(), "abcd\r\n");
        assert_eq!(killed.kill_ring[0], "\r\n");
        killed.yank();
        assert_eq!(killed.text(), "ab\r\ncd\r\n");

        let crlf = LineEndingProvenance {
            ending: LineEnding::Crlf,
            body_carries_crlf_ending: true,
        };
        let lf = LineEndingProvenance {
            ending: LineEnding::Lf,
            body_carries_crlf_ending: false,
        };
        let mut prov = EditBuffer::with_line_endings("a\nb", &[Some(crlf), Some(lf)]);
        prov.col = 1;
        prov.insert_newline();
        assert_eq!(
            prov.line_ending_provenance(),
            &[Some(crlf), Some(crlf), Some(lf)]
        );
        prov.delete_backward();
        assert_eq!(prov.line_ending_provenance(), &[Some(crlf), Some(lf)]);

        let mut replaced = EditBuffer::with_line_endings("a\nb", &[Some(crlf), Some(lf)]);
        replaced.splice_lines(0, 1, vec!["head".into(), "tail".into()], 0, 0);
        assert_eq!(
            replaced.line_ending_provenance(),
            &[Some(crlf), Some(crlf), Some(lf)]
        );
        replaced.splice_lines(0, 2, vec!["joined".into()], 0, 0);
        assert_eq!(replaced.line_ending_provenance(), &[Some(crlf), Some(lf)]);
        replaced.splice_lines(1, 0, vec!["inserted".into()], 0, 0);
        assert_eq!(
            replaced.line_ending_provenance(),
            &[Some(crlf), None, Some(lf)]
        );
    }

    #[test]
    fn kill_ring_accretion_yank_pop_regions_and_word_case() {
        let mut b = EditBuffer::new("foo bar");
        b.kill_word_forward();
        b.kill_word_forward();
        assert_eq!(b.kill_ring, vec!["foo bar".to_owned()]);
        b.yank();
        assert_eq!(b.text(), "foo bar");

        let mut back = EditBuffer::new("one two three");
        back.move_line_end();
        back.kill_word_backward();
        back.kill_word_backward();
        assert_eq!(back.kill_ring[0], "two three");

        let mut solo = EditBuffer::new("only");
        solo.kill_whole_line();
        assert_eq!(solo.kill_ring[0], "only");
        solo.yank();
        assert_eq!(solo.text(), "only");
        assert!(!solo.dirty());

        let mut ring = EditBuffer::new("");
        ring.kill_ring = vec!["A".into(), "B".into(), "C".into()];
        ring.yank();
        assert_eq!(ring.text(), "A");
        ring.yank_pop();
        assert_eq!(ring.text(), "B");
        ring.yank_pop();
        assert_eq!(ring.text(), "C");
        ring.yank_pop();
        assert_eq!(ring.text(), "A");

        let mut reg = EditBuffer::new("0123456789");
        reg.col = 7;
        reg.set_mark();
        reg.col = 2;
        reg.copy_region();
        assert_eq!(reg.text(), "0123456789");
        assert_eq!(reg.kill_ring[0], "23456");
        reg.col = 7;
        reg.set_mark();
        reg.col = 2;
        reg.kill_region();
        assert_eq!(reg.text(), "01789");

        let mut words = EditBuffer::new("foo BAR --- baz\n____");
        words.uppercase_word();
        assert_eq!(words.text(), "FOO BAR --- baz\n____");
        words.col = 8;
        words.capitalize_word();
        assert_eq!(words.text(), "FOO BAR --- Baz\n____");
        words.move_line_start();
        words.lowercase_word();
        assert_eq!(words.text(), "foo BAR --- Baz\n____");
        words.place(1, 0);
        words.capitalize_word();
        assert_eq!(words.lines[1], "____");
    }

    #[test]
    fn dirty_tracks_in_place_mutations_and_round_trips_without_joining() {
        let mut buf = EditBuffer::new("alpha\nbeta\ngamma");
        assert!(!buf.may_be_dirty.get());
        assert!(!buf.dirty());
        buf.place(1, 4);
        buf.insert("!");
        assert!(buf.may_be_dirty.get());
        assert!(buf.dirty());
        buf.delete_backward();
        assert!(buf.may_be_dirty.get());
        assert!(!buf.dirty());
        assert!(!buf.may_be_dirty.get());
        buf.insert_newline();
        assert!(buf.dirty());
        buf.delete_backward();
        assert!(!buf.dirty());
        assert!(!buf.may_be_dirty.get());
        let next = format!("{}x", buf.lines[2]);
        buf.set_line(2, next);
        assert!(buf.may_be_dirty.get());
        assert!(buf.dirty());
        buf.set_baseline("alpha\nbeta\ngammax");
        assert!(buf.may_be_dirty.get());
        assert!(!buf.dirty());
        assert!(!buf.may_be_dirty.get());
    }

    #[test]
    fn revision_increases_monotonically_on_mutations_and_stays_fixed_on_reads_and_motion() {
        let mut buf = EditBuffer::new("alpha\nbeta\ngamma");
        let second = EditBuffer::new("alpha\nbeta\ngamma");
        assert!(second.revision() > buf.revision());
        assert_eq!(buf.lines(), &["alpha", "beta", "gamma"]);

        let mut rev = buf.revision();
        // Cursor motion, region copying, read-only queries, and boundary operations that do not alter text leave the revision unchanged.
        buf.place(1, 2);
        buf.move_right();
        buf.move_left();
        buf.move_down();
        buf.move_up();
        buf.move_line_end();
        buf.move_line_start();
        buf.move_word_forward();
        buf.move_word_backward();
        buf.set_mark();
        buf.move_line_end();
        buf.copy_region();
        buf.move_buffer_start();
        buf.insert("");
        buf.delete_backward();
        buf.move_buffer_end();
        buf.delete_forward();
        buf.set_line(99, "oob".to_owned());
        let _ = (
            buf.lines(),
            buf.text(),
            buf.dirty(),
            buf.baseline(),
            buf.current_line_length(),
            buf.character_end(),
        );
        assert_eq!(buf.revision(), rev);
        assert!(!buf.dirty());

        let mut check_advance = |step: &mut dyn FnMut(&mut EditBuffer)| {
            step(&mut buf);
            let next = buf.revision();
            assert!(next > rev, "expected revision > {rev}, got {next}");
            rev = next;
        };

        check_advance(&mut |b| b.insert("!"));
        check_advance(&mut |b| b.insert_char('?'));
        check_advance(&mut |b| b.delete_backward());
        check_advance(&mut |b| b.insert_newline());
        check_advance(&mut |b| b.delete_backward());
        check_advance(&mut |b| {
            b.move_left();
            b.delete_forward();
        });
        check_advance(&mut |b| b.set_line(0, "ALPHA".to_owned()));
        check_advance(&mut |b| {
            b.splice_lines(1, 1, vec!["BETA".to_owned(), "DELTA".to_owned()], 0, 0);
        });
        check_advance(&mut |b| b.set_text("one two\nthree", 0, 0, &[]));
        check_advance(&mut |b| b.uppercase_word());
        check_advance(&mut |b| {
            b.move_line_start();
            b.lowercase_word();
        });
        check_advance(&mut |b| {
            b.move_line_start();
            b.capitalize_word();
        });
        check_advance(&mut |b| {
            b.move_line_start();
            b.kill_word_forward();
        });
        check_advance(&mut |b| b.yank());
        check_advance(&mut |b| b.kill_word_backward());
        check_advance(&mut |b| b.kill_line_at(None));
        check_advance(&mut |b| b.kill_whole_line());
        check_advance(&mut |b| {
            b.insert("hello world");
        });
        check_advance(&mut |b| {
            b.move_line_start();
            b.set_mark();
            b.col = 5;
            b.kill_region();
        });
        check_advance(&mut |b| b.yank());
        check_advance(&mut |b| b.yank_pop());
        check_advance(&mut |b| {
            b.lines_mut()[0].push('!');
        });
        check_advance(&mut |b| b.set_baseline(b.text()));
    }
}
