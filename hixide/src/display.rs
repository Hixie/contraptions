use crate::ansi::{Rgb, Style, cp_len};
use crate::highlight::span_style;
use crate::model::{Line, Span};
use crate::width::{char_columns, grapheme_at, graphemes};
use unicode_segmentation::UnicodeSegmentation;

pub use crate::width::{glyph_for, is_non_printable_char, show_controls, shown_cells};

/// How non-printable characters and ANSI escape sequences are presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DisplayMode {
    #[default]
    Ansi,
    Hidden,
    Pictures,
}

impl DisplayMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ansi => "ansi",
            Self::Hidden => "hidden",
            Self::Pictures => "pictures",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "ansi" => Some(Self::Ansi),
            "hidden" => Some(Self::Hidden),
            "pictures" => Some(Self::Pictures),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        display_mode_label(self)
    }
}

/// Tab stop spacing in `DisplayMode::Ansi`, measured in display columns.
pub const TAB_STOP: usize = 4;

/// Toggle cycle order starting with the initial mode.
pub const DISPLAY_MODES: [DisplayMode; 3] = [
    DisplayMode::Ansi,
    DisplayMode::Hidden,
    DisplayMode::Pictures,
];

/// Short status-bar label for `mode`.
pub fn display_mode_label(mode: DisplayMode) -> &'static str {
    match mode {
        DisplayMode::Pictures => "control pictures",
        DisplayMode::Ansi => "ANSI color",
        DisplayMode::Hidden => "hidden",
    }
}

/// One drawn terminal column produced from a logical line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayCell {
    pub ch: String,
    pub col: usize,
    pub source_end: usize,
    pub syntax: Style,
    pub ansi: Option<Style>,
}

/// Code-point range `[start, end)` within a line's character array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CharRange {
    pub start: usize,
    pub end: usize,
}

pub type SpanStyler = fn(&Span) -> Style;

/// Text carrier accepted by column-mapping helpers (`Line`, `str`, `String`).
pub trait LineText {
    fn line_text(&self) -> &str;
}

impl LineText for str {
    fn line_text(&self) -> &str {
        self
    }
}

impl LineText for String {
    fn line_text(&self) -> &str {
        self.as_str()
    }
}

impl LineText for Line {
    fn line_text(&self) -> &str {
        self.text.as_str()
    }
}

impl<T: LineText + ?Sized> LineText for &T {
    fn line_text(&self) -> &str {
        (*self).line_text()
    }
}

#[derive(Debug, Clone)]
struct SourcePoint {
    cp: char,
    col: usize,
    index: usize,
    syntax: Style,
}

fn source_points(line: &Line, styler: impl Fn(&Span) -> Style) -> Vec<SourcePoint> {
    let mut out = Vec::new();
    let mut index = 0usize;
    for span in &line.spans {
        let syntax = styler(span);
        for (offset, cp) in span.text.chars().enumerate() {
            out.push(SourcePoint {
                cp,
                col: span.col + offset,
                index,
                syntax,
            });
            index += cp.len_utf8();
        }
    }
    out
}

#[inline]
fn is_printable_ascii(text: &str) -> bool {
    text.as_bytes()
        .iter()
        .all(|&b| (0x20..=0x7e).contains(&b))
}

/// Display column that source column `col` lands on.
pub fn display_column_of<T: LineText + ?Sized>(line: &T, mode: DisplayMode, col: usize) -> usize {
    let text = line.line_text();
    if is_printable_ascii(text) {
        return col.min(text.len());
    }
    if mode == DisplayMode::Pictures && text_layout(text) == Layout::Narrow {
        return col.min(cp_len(text));
    }
    let index = byte_index_of_char(text, col);
    let mut column = 0usize;
    visit_display_cell_sources(text, mode, |_start, end, _drawn, _continued| {
        if end > index {
            return false;
        }
        column += 1;
        true
    });
    column
}

fn byte_index_of_char(text: &str, col: usize) -> usize {
    if col == 0 {
        return 0;
    }
    text.char_indices()
        .nth(col)
        .map_or(text.len(), |(idx, _)| idx)
}

/// Source code-point column represented at `display_col`.
pub fn source_column_of<T: LineText + ?Sized>(
    line: &T,
    mode: DisplayMode,
    display_col: usize,
) -> usize {
    let text = line.line_text();
    if is_printable_ascii(text) {
        return display_col.min(text.len());
    }
    if mode == DisplayMode::Pictures && text_layout(text) == Layout::Narrow {
        return display_col.min(cp_len(text));
    }
    let mut column = 0usize;
    let mut start = text.len();
    visit_display_cell_sources(text, mode, |cell_start, _end, _drawn, _continued| {
        if column < display_col {
            column += 1;
            return true;
        }
        column += 1;
        start = cell_start;
        false
    });
    if column == 0 {
        0
    } else {
        cp_len(&text[..start])
    }
}

/// Number of terminal columns `line` occupies in `mode`.
pub fn display_width<T: LineText + ?Sized>(line: &T, mode: DisplayMode) -> usize {
    let text = line.line_text();
    if is_printable_ascii(text) {
        return text.len();
    }
    let layout = text_layout(text);
    if layout == Layout::Narrow && mode == DisplayMode::Pictures {
        return cp_len(text);
    }
    if layout != Layout::Joined && (mode == DisplayMode::Pictures || !has_non_printable(text)) {
        return text.chars().map(code_point_columns).sum();
    }
    let mut width = 0usize;
    visit_display_cell_sources(text, mode, |_start, _end, _drawn, _continued| {
        width += 1;
        true
    });
    width
}

/// Visit the UTF-8 byte range `[start, end)` in `text` for each visible display cell.
pub fn visit_display_cell_sources(
    text: &str,
    mode: DisplayMode,
    mut visit: impl FnMut(usize, usize, Option<&str>, bool) -> bool,
) -> bool {
    let layout = text_layout(text);
    if layout == Layout::Narrow {
        return visit_code_point_cells(
            text,
            mode,
            |start, end, drawn| visit(start, end, drawn, false),
            true,
        );
    }
    if layout == Layout::Wide && !has_non_printable(text) {
        for (i, ch) in text.char_indices() {
            let end = i + ch.len_utf8();
            let cols = code_point_columns(ch);
            for column in 0..cols {
                if !visit(i, end, None, column > 0) {
                    return false;
                }
            }
        }
        return true;
    }
    for cell in joined_cells(text, mode, layout) {
        if !visit(cell.start, cell.end, cell.drawn.as_deref(), cell.continued) {
            return false;
        }
    }
    true
}

struct VisitedCell {
    start: usize,
    end: usize,
    drawn: Option<String>,
    continued: bool,
}

trait GlyphPart {
    fn glyph_str(&self) -> &str;
}

struct CellPart {
    start: usize,
    end: usize,
    ch: String,
}

impl GlyphPart for CellPart {
    fn glyph_str(&self) -> &str {
        self.ch.as_str()
    }
}

impl GlyphPart for DisplayCell {
    fn glyph_str(&self) -> &str {
        self.ch.as_str()
    }
}

fn joined_cells(text: &str, mode: DisplayMode, layout: Layout) -> Vec<VisitedCell> {
    let mut parts: Vec<CellPart> = Vec::new();
    let mut overstruck: Vec<bool> = Vec::new();
    visit_code_point_cells(
        text,
        mode,
        |start, end, drawn| {
            overstruck.push(drawn.is_some());
            let ch = match drawn {
                Some(d) => d.to_owned(),
                None => cell_glyph(text, start, mode),
            };
            parts.push(CellPart { start, end, ch });
            true
        },
        false,
    );
    let mut cells = Vec::new();
    let mut i = 0usize;
    for (length, columns) in character_spans(&parts, layout) {
        let start = parts[i].start;
        let end = parts[i + length - 1].end;
        let drawn = if length == 1 && overstruck[i] {
            Some(parts[i].ch.clone())
        } else {
            None
        };
        let tab = parts[i].ch == "\t";
        for column in 0..columns {
            cells.push(VisitedCell {
                start,
                end,
                drawn: drawn.clone(),
                continued: column > 0 && !tab,
            });
        }
        i += length;
    }
    cells
}

fn cell_glyph(text: &str, start: usize, mode: DisplayMode) -> String {
    let cp = text[start..].chars().next().unwrap_or('\0');
    if mode == DisplayMode::Ansi && cp == '\t' {
        return "\t".to_owned();
    }
    if mode == DisplayMode::Hidden && is_non_printable_char(cp) {
        "…".to_owned()
    } else {
        glyph_for(cp).to_string()
    }
}

fn character_spans<P: GlyphPart>(parts: &[P], layout: Layout) -> Vec<(usize, usize)> {
    let characters: Vec<String> = if layout == Layout::Wide {
        parts.iter().map(|p| p.glyph_str().to_owned()).collect()
    } else {
        joined_characters(parts)
    };
    let mut spans = Vec::with_capacity(characters.len());
    let mut column = 0usize;
    let mut i = 0usize;
    for ch in &characters {
        let mut length = 0usize;
        let mut bytes = 0usize;
        while bytes < ch.len() {
            bytes += parts[i + length].glyph_str().len();
            length += 1;
        }
        let columns = if ch == "\t" {
            tab_width_at(column)
        } else {
            character_columns(ch).max(1)
        };
        spans.push((length, columns));
        column += columns;
        i += length;
    }
    spans
}

fn joined_characters<P: GlyphPart>(parts: &[P]) -> Vec<String> {
    let joins = |idx: usize| -> bool {
        parts
            .get(idx)
            .and_then(|p| p.glyph_str().chars().next())
            .is_some_and(|c| code_point_columns(c) == 0)
    };
    let mut characters = Vec::new();
    let mut i = 0usize;
    while i < parts.len() {
        if !joins(i) && !joins(i + 1) {
            characters.push(parts[i].glyph_str().to_owned());
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while joins(end) || (end < parts.len() && joins(end - 1)) {
            end += 1;
        }
        let mut text = String::new();
        for part in &parts[i..end] {
            text.push_str(part.glyph_str());
        }
        for cluster in graphemes(&text) {
            characters.push(cluster.to_owned());
        }
        i = end;
    }
    characters
}

fn character_columns(cluster: &str) -> usize {
    let mut chars = cluster.chars();
    if let (Some(first), None) = (chars.next(), chars.next()) {
        let cols = code_point_columns(first);
        if cols > 0 {
            return cols;
        }
    }
    char_columns(cluster)
}

fn join_characters(cells: Vec<DisplayCell>, layout: Layout) -> Vec<DisplayCell> {
    let spans = character_spans(&cells, layout);
    let mut out = Vec::with_capacity(cells.len());
    let mut i = 0usize;
    for (length, columns) in spans {
        if cells[i].ch == "\t" {
            let mut blank = cells[i].clone();
            blank.ch = " ".to_owned();
            for _ in 0..columns {
                out.push(blank.clone());
            }
            i += length;
            continue;
        }
        let first = &cells[i];
        let last = &cells[i + length - 1];
        let mut ch = first.ch.clone();
        for part in &cells[i + 1..i + length] {
            ch.push_str(&part.ch);
        }
        let zero = character_columns(&ch) == 0;
        let cell = if length == 1 && !zero {
            first.clone()
        } else {
            DisplayCell {
                ch: if zero { format!(" {ch}") } else { ch },
                col: first.col,
                source_end: last.source_end,
                syntax: first.syntax,
                ansi: first.ansi,
            }
        };
        out.push(cell.clone());
        for _ in 1..columns {
            let mut cont = cell.clone();
            cont.ch = String::new();
            out.push(cont);
        }
        i += length;
    }
    out
}

/// Whether any character drawn for `text` in `mode` occupies more than one column.
pub fn has_wide_character(text: &str, mode: DisplayMode) -> bool {
    let layout = text_layout(text);
    if layout == Layout::Narrow {
        return false;
    }
    if layout == Layout::Wide && !text.contains('\x08') {
        return true;
    }
    let mut wide = false;
    visit_display_cell_sources(text, mode, |_start, _end, _drawn, continued| {
        wide = continued;
        !wide
    });
    wide
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Narrow,
    Wide,
    Joined,
}

fn text_layout(text: &str) -> Layout {
    let mut layout = Layout::Narrow;
    for ch in text.chars() {
        if (ch as u32) < 0x300 {
            continue;
        }
        let cols = code_point_columns(ch);
        if cols == 0 {
            return Layout::Joined;
        }
        if cols > 1 {
            layout = Layout::Wide;
        }
    }
    layout
}

fn is_paired(ch: char) -> bool {
    let c = ch as u32;
    (0x1f1e6..=0x1f1ff).contains(&c)
        || (0x1100..=0x11ff).contains(&c)
        || (0xa960..=0xa97f).contains(&c)
        || (0xd7b0..=0xd7ff).contains(&c)
}

fn is_single_grapheme(a: char, b: char) -> bool {
    let mut buf = [0u8; 8];
    let n1 = a.encode_utf8(&mut buf).len();
    let n2 = b.encode_utf8(&mut buf[n1..]).len();
    let s = std::str::from_utf8(&buf[..n1 + n2]).unwrap_or("");
    let mut iter = s.graphemes(true);
    iter.next().is_some() && iter.next().is_none()
}

fn code_point_columns(ch: char) -> usize {
    if (ch as u32) < 0x300 {
        return 1;
    }
    let joins = is_paired(ch)
        || is_single_grapheme('a', ch)
        || is_single_grapheme(ch, 'a')
        || is_single_grapheme('\u{ac00}', ch)
        || is_single_grapheme(ch, '\u{ac00}');
    if joins {
        0
    } else {
        let mut buf = [0u8; 4];
        char_columns(ch.encode_utf8(&mut buf))
    }
}

fn visit_code_point_cells(
    text: &str,
    mode: DisplayMode,
    mut visit: impl FnMut(usize, usize, Option<&str>) -> bool,
    expand_tabs: bool,
) -> bool {
    let mut width = 0usize;
    let overstrikes = mode == DisplayMode::Ansi && text.contains('\x08');
    let mut i = 0usize;
    while i < text.len() {
        if mode != DisplayMode::Pictures
            && let Some(seq) = match_text_csi(text, i)
            && (mode == DisplayMode::Hidden || seq.final_byte == b'm')
        {
            i = seq.end;
            continue;
        }

        if overstrikes && let Some(ov) = match_overstrike(text, i) {
            let mut buf = [0u8; 4];
            let drawn = ov.ch.encode_utf8(&mut buf);
            if !visit(i, ov.end, Some(drawn)) {
                return false;
            }
            width += 1;
            i = ov.end;
            continue;
        }

        let ch = text[i..].chars().next().unwrap_or('\0');
        let end = i + ch.len_utf8();
        if mode != DisplayMode::Hidden || !is_non_printable_char(ch) {
            let cells = if mode == DisplayMode::Ansi && ch == '\t' && expand_tabs {
                tab_width_at(width)
            } else {
                1
            };
            for _ in 0..cells {
                if !visit(i, end, None) {
                    return false;
                }
                width += 1;
            }
            i = end;
            continue;
        }

        let mut run_end = end;
        while run_end < text.len() && match_text_csi(text, run_end).is_none() {
            let next = text[run_end..].chars().next().unwrap_or(' ');
            if !is_non_printable_char(next) {
                break;
            }
            run_end += next.len_utf8();
        }
        if !visit(i, run_end, None) {
            return false;
        }
        width += 1;
        i = run_end;
    }
    true
}

/// The characters `mode` draws for `text`, each with the source code-point range that
/// draws it, or `None` when they are the characters of `text` itself.
///
/// Escape sequences that `mode` hides are removed, and overstrikes that it draws as one
/// character are replaced by that character. Every other character is kept as it is.
pub fn searchable_text(text: &str, mode: DisplayMode) -> Option<(String, Vec<CharRange>)> {
    let interprets = |b: &u8| *b == 0x1b || (mode == DisplayMode::Ansi && *b == 0x08);
    if mode == DisplayMode::Pictures || !text.as_bytes().iter().any(interprets) {
        return None;
    }
    let mut shown = String::with_capacity(text.len());
    let mut sources = Vec::with_capacity(text.len());
    let mut byte = 0usize;
    let mut col = 0usize;
    visit_code_point_cells(
        text,
        mode,
        |start, end, drawn| {
            col += cp_len(&text[byte..start]);
            let first = col;
            col += cp_len(&text[start..end]);
            byte = end;
            match drawn {
                Some(d) => {
                    shown.push_str(d);
                    sources.push(CharRange { start: first, end: col });
                }
                None => {
                    shown.push_str(&text[start..end]);
                    sources.extend((first..col).map(|c| CharRange { start: c, end: c + 1 }));
                }
            }
            true
        },
        false,
    );
    Some((shown, sources))
}

fn tab_width_at(col: usize) -> usize {
    TAB_STOP - (col % TAB_STOP)
}

/// Expand `line` into drawn terminal cells using the default editor palette.
pub fn display_line(line: &Line, mode: DisplayMode) -> Vec<DisplayCell> {
    display_line_with(line, mode, span_style)
}

/// Expand `line` into drawn terminal cells using a custom span styler.
pub fn display_line_with(
    line: &Line,
    mode: DisplayMode,
    styler: impl Fn(&Span) -> Style,
) -> Vec<DisplayCell> {
    let layout = text_layout(&line.text);
    let cells = code_point_cells(line, mode, styler, layout == Layout::Narrow);
    if layout == Layout::Narrow {
        cells
    } else {
        join_characters(cells, layout)
    }
}

fn code_point_cells(
    line: &Line,
    mode: DisplayMode,
    styler: impl Fn(&Span) -> Style,
    expand_tabs: bool,
) -> Vec<DisplayCell> {
    let src = source_points(line, styler);
    match mode {
        DisplayMode::Pictures => src
            .into_iter()
            .map(|s| DisplayCell {
                ch: glyph_for(s.cp).to_string(),
                col: s.col,
                source_end: s.col + 1,
                syntax: s.syntax,
                ansi: None,
            })
            .collect(),
        DisplayMode::Ansi => display_ansi(&line.text, &src, expand_tabs),
        DisplayMode::Hidden => display_hidden(&src),
    }
}

fn display_ansi(text: &str, src: &[SourcePoint], expand_tabs: bool) -> Vec<DisplayCell> {
    let mut cells = Vec::with_capacity(src.len());
    let overstrikes = text.contains('\x08');
    let mut active = Style::default();
    let mut i = 0usize;
    while i < src.len() {
        if let Some(seq) = match_csi(src, i)
            && seq.final_ch == 'm'
        {
            active = apply_sgr(active, &seq.params);
            i += seq.len;
            continue;
        }
        let s = &src[i];
        if overstrikes && let Some(ov) = match_overstrike(text, s.index) {
            let syntax = src[i + ov.ch_offset].syntax;
            let colored = has_style(active);
            let mut style = if colored { active } else { syntax };
            if ov.bold {
                style.bold = true;
            }
            if ov.underline {
                style.underline = true;
            }
            cells.push(DisplayCell {
                ch: ov.ch.to_string(),
                col: s.col,
                source_end: s.col + ov.len,
                syntax,
                ansi: if colored || ov.bold || ov.underline {
                    Some(style)
                } else {
                    None
                },
            });
            i += ov.len;
            continue;
        }
        let tab = s.cp == '\t';
        let ch = if tab {
            if expand_tabs {
                " ".to_owned()
            } else {
                "\t".to_owned()
            }
        } else {
            glyph_for(s.cp).to_string()
        };
        let cell = DisplayCell {
            ch,
            col: s.col,
            source_end: s.col + 1,
            syntax: s.syntax,
            ansi: if has_style(active) {
                Some(active)
            } else {
                None
            },
        };
        let count = if tab && expand_tabs {
            tab_width_at(cells.len())
        } else {
            1
        };
        for _ in 0..count {
            cells.push(cell.clone());
        }
        i += 1;
    }
    cells
}

struct OverstrikeMatch {
    end: usize,
    len: usize,
    ch: char,
    ch_offset: usize,
    bold: bool,
    underline: bool,
}

fn match_overstrike(text: &str, start: usize) -> Option<OverstrikeMatch> {
    let first = text[start..].chars().next()?;
    let mut end = start + first.len_utf8();
    if text.as_bytes().get(end) != Some(&0x08) || is_non_printable_char(first) {
        return None;
    }
    let mut ch = first;
    let mut struck = vec![first];
    let mut ch_offset = 0usize;
    let mut len = 1usize;
    while text.as_bytes().get(end) == Some(&0x08) {
        let Some(next) = text[end + 1..].chars().next() else {
            break;
        };
        if is_non_printable_char(next) {
            break;
        }
        struck.push(next);
        if next != '_' {
            ch = next;
            ch_offset = len + 1;
        }
        end += 1 + next.len_utf8();
        len += 2;
    }
    if len == 1 {
        return None;
    }
    let bold = struck.iter().filter(|&&c| c == ch).count() > 1;
    let underline = ch != '_' && struck.contains(&'_');
    Some(OverstrikeMatch {
        end,
        len,
        ch,
        ch_offset,
        bold,
        underline,
    })
}

fn display_hidden(src: &[SourcePoint]) -> Vec<DisplayCell> {
    let mut cells = Vec::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        if let Some(seq) = match_csi(src, i) {
            i += seq.len;
            continue;
        }
        let s = &src[i];
        if !is_non_printable_char(s.cp) {
            cells.push(DisplayCell {
                ch: s.cp.to_string(),
                col: s.col,
                source_end: s.col + 1,
                syntax: s.syntax,
                ansi: None,
            });
            i += 1;
            continue;
        }
        let start = s.col;
        let syntax = s.syntax;
        let mut j = i;
        while j < src.len() && is_non_printable_char(src[j].cp) && match_csi(src, j).is_none() {
            j += 1;
        }
        cells.push(DisplayCell {
            ch: "…".to_owned(),
            col: start,
            source_end: src[j - 1].col + 1,
            syntax,
            ansi: None,
        });
        i = j;
    }
    cells
}

fn contains_non_printable(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if (0x20..=0x7e).contains(&b) {
            i += 1;
            continue;
        }
        if b < 0x20 || b == 0x7f {
            return true;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        if is_non_printable_char(ch) {
            return true;
        }
        i += ch.len_utf8();
    }
    false
}

/// Whether `text` contains any C0, DEL, or C1 control character.
pub fn has_non_printable(text: &str) -> bool {
    contains_non_printable(text)
}

/// Whether `text` draws in `mode` identically to `DisplayMode::Pictures`.
pub fn draws_as_pictures(text: &str, mode: DisplayMode) -> bool {
    if mode == DisplayMode::Pictures {
        return true;
    }
    let mut next = 0usize;
    let ok = visit_code_point_cells(
        text,
        mode,
        |start, end, _drawn| {
            let Some(ch) = text[start..].chars().next() else {
                return false;
            };
            let redrawn = match mode {
                DisplayMode::Ansi => ch == '\t',
                DisplayMode::Hidden => is_non_printable_char(ch),
                DisplayMode::Pictures => false,
            };
            let alike = start == next && end == start + ch.len_utf8() && !redrawn;
            next = end;
            alike
        },
        true,
    );
    ok && next == text.len()
}

/// Code-point bounds `[start, end)` in `chars` of the reader-visible character at `col`.
pub fn character_at(chars: &[char], col: usize) -> CharRange {
    if col >= chars.len() {
        return CharRange {
            start: chars.len(),
            end: chars.len(),
        };
    }
    let joins = |idx: usize| -> bool { chars.get(idx).is_some_and(|&c| code_point_columns(c) == 0) };
    let mut from = col;
    while from > 0 && (joins(from - 1) || joins(from)) {
        from -= 1;
    }
    let mut to = col + 1;
    while to < chars.len() && (joins(to - 1) || joins(to)) {
        to += 1;
    }
    if to - from == 1 {
        return CharRange {
            start: col,
            end: col + 1,
        };
    }
    let shown: String = chars[from..to].iter().map(|&c| glyph_for(c)).collect();
    let target_byte: usize = chars[from..col]
        .iter()
        .map(|&c| glyph_for(c).len_utf8())
        .sum();
    let (g_start, g_end) = grapheme_at(&shown, target_byte);
    let first = from + shown[..g_start].chars().count();
    CharRange {
        start: first,
        end: first + shown[g_start..g_end].chars().count(),
    }
}

/// Truncate `text` to `max` display columns with `…`, keeping whole characters.
pub fn truncate(text: &str, max: usize, drop_tail: bool) -> String {
    let mut chars = drawn_characters(text);
    let mut widths: Vec<usize> = chars
        .iter()
        .map(|ch| char_columns(&show_controls(ch)).max(1))
        .collect();
    let total: usize = widths.iter().sum();
    if total <= max {
        return text.to_owned();
    }
    if max <= 1 {
        return "…".to_owned();
    }
    if !drop_tail {
        chars.reverse();
        widths.reverse();
    }
    let mut kept = 0usize;
    let mut used = 0usize;
    while kept < chars.len() && used + widths[kept] < max {
        used += widths[kept];
        kept += 1;
    }
    let mut part = chars;
    part.truncate(kept);
    if drop_tail {
        let mut out = part.concat();
        out.push('…');
        out
    } else {
        part.reverse();
        let mut out = String::from("…");
        out.push_str(&part.concat());
        out
    }
}

/// Reader-visible characters of `text` after control-picture substitution, each holding
/// the verbatim slice of `text` that produced it.
pub fn drawn_characters(text: &str) -> Vec<String> {
    crate::tasklog::drawn_characters(text)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

struct CsiMatch {
    len: usize,
    final_ch: char,
    params: String,
}

struct TextCsiMatch {
    end: usize,
    final_byte: u8,
}

fn match_text_csi(text: &str, start: usize) -> Option<TextCsiMatch> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&0x1b) || bytes.get(start + 1) != Some(&b'[') {
        return None;
    }
    let mut i = start + 2;
    while i < bytes.len() && (0x30..=0x3f).contains(&bytes[i]) {
        i += 1;
    }
    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
        i += 1;
    }
    let &final_byte = bytes.get(i)?;
    if (0x40..=0x7e).contains(&final_byte) {
        Some(TextCsiMatch {
            end: i + 1,
            final_byte,
        })
    } else {
        None
    }
}

fn match_csi(src: &[SourcePoint], i: usize) -> Option<CsiMatch> {
    if src.get(i).map(|s| s.cp) != Some('\x1b') || src.get(i + 1).map(|s| s.cp) != Some('[') {
        return None;
    }
    let mut j = i + 2;
    let mut params = String::new();
    while j < src.len() && (0x30..=0x3f).contains(&(src[j].cp as u32)) {
        params.push(src[j].cp);
        j += 1;
    }
    while j < src.len() && (0x20..=0x2f).contains(&(src[j].cp as u32)) {
        j += 1;
    }
    if j < src.len() && (0x40..=0x7e).contains(&(src[j].cp as u32)) {
        Some(CsiMatch {
            len: j - i + 1,
            final_ch: src[j].cp,
            params,
        })
    } else {
        None
    }
}

fn has_style(style: Style) -> bool {
    style.fg.is_some()
        || style.bg.is_some()
        || style.bold
        || style.dim
        || style.italic
        || style.underline
        || style.strikethrough
}

const ANSI_16: [Rgb; 16] = [
    [0, 0, 0],
    [205, 49, 49],
    [13, 188, 121],
    [229, 229, 16],
    [36, 114, 200],
    [188, 63, 188],
    [17, 168, 205],
    [229, 229, 229],
    [102, 102, 102],
    [241, 76, 76],
    [35, 209, 139],
    [245, 245, 67],
    [59, 142, 234],
    [214, 112, 214],
    [41, 184, 219],
    [255, 255, 255],
];

fn parse_sgr_param(param: &str) -> Option<i32> {
    if param.is_empty() {
        return Some(0);
    }
    let digits_end = param
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits_end == 0 {
        None
    } else {
        param[..digits_end].parse::<i32>().ok()
    }
}

/// Fold an SGR parameter string into `prev`. Empty parameters and `0` reset the style.
pub fn apply_sgr(prev: Style, params: &str) -> Style {
    let raw = if params.is_empty() { "0" } else { params };
    let codes: Vec<Option<i32>> = raw.split(';').map(parse_sgr_param).collect();
    let mut st = prev;
    let mut k = 0usize;
    while k < codes.len() {
        if let Some(n) = codes[k] {
            match n {
                0 => st = Style::default(),
                1 => st.bold = true,
                2 => st.dim = true,
                3 => st.italic = true,
                4 => st.underline = true,
                22 => {
                    st.bold = false;
                    st.dim = false;
                }
                23 => st.italic = false,
                24 => st.underline = false,
                30..=37 => st.fg = Some(ANSI_16[(n - 30) as usize]),
                39 => st.fg = None,
                40..=47 => st.bg = Some(ANSI_16[(n - 40) as usize]),
                49 => st.bg = None,
                90..=97 => st.fg = Some(ANSI_16[(n - 90 + 8) as usize]),
                100..=107 => st.bg = Some(ANSI_16[(n - 100 + 8) as usize]),
                38 | 48 => {
                    if let Some((rgb, consumed)) = extended_color(&codes, k) {
                        if n == 38 {
                            st.fg = Some(rgb);
                        } else {
                            st.bg = Some(rgb);
                        }
                        k += consumed;
                    }
                }
                _ => {}
            }
        }
        k += 1;
    }
    st
}

fn extended_color(codes: &[Option<i32>], k: usize) -> Option<(Rgb, usize)> {
    let kind = (*codes.get(k + 1)?)?;
    if kind == 5 && codes.len() > k + 2 {
        let idx = codes[k + 2].unwrap_or(0);
        return Some((xterm256(clamp_byte(idx)), 2));
    }
    if kind == 2 && codes.len() > k + 4 {
        let r = clamp_byte(codes[k + 2].unwrap_or(0));
        let g = clamp_byte(codes[k + 3].unwrap_or(0));
        let b = clamp_byte(codes[k + 4].unwrap_or(0));
        return Some(([r, g, b], 4));
    }
    None
}

fn clamp_byte(n: i32) -> u8 {
    n.clamp(0, 255) as u8
}

/// Map a 256-color xterm palette index to RGB.
pub fn xterm256(index: u8) -> Rgb {
    if index < 16 {
        return ANSI_16[usize::from(index)];
    }
    if index < 232 {
        let c = index - 16;
        let r = c / 36;
        let g = (c % 36) / 6;
        let b = c % 6;
        let step = |v: u8| if v == 0 { 0 } else { v * 40 + 55 };
        return [step(r), step(g), step(b)];
    }
    let v = (index - 232) * 10 + 8;
    [v, v, v]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Span, TokenClass};

    fn ln(text: &str) -> Line {
        Line::plain(text)
    }

    fn glyphs(text: &str, mode: DisplayMode) -> String {
        display_line(&ln(text), mode)
            .into_iter()
            .map(|c| c.ch)
            .collect()
    }

    #[test]
    fn display_width_matches_rendered_cell_count() {
        let samples = [
            "",
            "plain ASCII",
            "😀x",
            "a\x1b[31mb",
            "a\x1b[2Jb",
            "a\x01\x02b",
            "a\x01\x1b[2J\x02b",
            "a\x1b[",
            "\x1b[0 qx",
            "a\tb\t\tc",
            "\x1b[31mab\tc",
            "N\x08NA\x08AM\x08ME\x08E",
            "_\x08f_\x08d\t\x1b[31mx\x08y",
            "😀\x08😀\x08",
            "漢字",
            "e\u{0301}x",
            "\u{0301}x",
            "👍🏽a",
            "🇯🇵",
            "a\x1b[31m\u{0301}b",
            "漢\t字",
        ];
        for mode in DISPLAY_MODES {
            for text in samples {
                assert_eq!(
                    display_width(&ln(text), mode),
                    display_line(&ln(text), mode).len(),
                    "{mode:?}: {text:?}"
                );
            }
        }
    }

    #[test]
    fn display_modes_and_labels() {
        assert_eq!(DISPLAY_MODES[0], DisplayMode::Ansi);
        assert_eq!(DISPLAY_MODES.len(), 3);
        assert_eq!(display_mode_label(DisplayMode::Pictures), "control pictures");
        assert_eq!(display_mode_label(DisplayMode::Ansi), "ANSI color");
        assert_eq!(display_mode_label(DisplayMode::Hidden), "hidden");
        assert_eq!(DisplayMode::from_name("ansi"), Some(DisplayMode::Ansi));
        assert_eq!(DisplayMode::from_name("bogus"), None);
    }

    #[test]
    fn pictures_mode_control_codes_wide_and_combining() {
        assert_eq!(glyphs("a\x0bb", DisplayMode::Pictures), "a␋b");
        assert_eq!(glyphs("a\tb", DisplayMode::Pictures), "a␉b");
        assert_eq!(glyphs("a\rb", DisplayMode::Pictures), "a␍b");
        assert_eq!(glyphs("a\x1bb", DisplayMode::Pictures), "a␛b");
        assert_eq!(glyphs("\x1b[31mx", DisplayMode::Pictures), "␛[31mx");

        let wide = display_line(&ln("a漢b"), DisplayMode::Pictures);
        let projected: Vec<(&str, usize, usize)> = wide
            .iter()
            .map(|c| (c.ch.as_str(), c.col, c.source_end))
            .collect();
        assert_eq!(
            projected,
            vec![("a", 0, 1), ("漢", 1, 2), ("", 1, 2), ("b", 2, 3)]
        );
        assert_eq!(display_width("a漢b", DisplayMode::Pictures), 4);

        let joined = display_line(&ln("e\u{0301}\u{0302}x👍🏽"), DisplayMode::Pictures);
        let projected_joined: Vec<(&str, usize, usize)> = joined
            .iter()
            .map(|c| (c.ch.as_str(), c.col, c.source_end))
            .collect();
        assert_eq!(
            projected_joined,
            vec![
                ("e\u{0301}\u{0302}", 0, 3),
                ("x", 3, 4),
                ("👍🏽", 4, 6),
                ("", 4, 6),
            ]
        );

        assert_eq!(glyphs("\u{0301}x", DisplayMode::Pictures), " \u{0301}x");
        assert_eq!(
            display_line(&ln("a\u{2028}\u{0308}"), DisplayMode::Pictures)
                .into_iter()
                .map(|c| c.ch)
                .collect::<Vec<_>>(),
            vec!["a", "\u{2028}", " \u{0308}"]
        );
    }

    #[test]
    fn joining_matches_uax29_graphemes_across_scripts() {
        for cp in [
            '\u{0301}',
            '\u{0e33}',
            '\u{0eb3}',
            '\u{ff9e}',
            '\u{ff9f}',
            '\u{0600}',
            '\u{113d1}',
        ] {
            for text in [format!("a{cp}"), format!("{cp}a")] {
                let drawn = display_line(&ln(&text), DisplayMode::Pictures)
                    .into_iter()
                    .filter(|c| !c.ch.is_empty())
                    .count();
                assert_eq!(drawn, graphemes(&text).len(), "{text:?}");
            }
        }
        assert_eq!(display_line(&ln("a\u{102b}"), DisplayMode::Pictures).len(), 2);
        let kirat = "\u{ac00}\u{16d63}";
        assert_eq!(graphemes(kirat).len(), 1);
        assert_eq!(
            display_line(&ln(kirat), DisplayMode::Pictures)
                .into_iter()
                .filter(|c| !c.ch.is_empty())
                .count(),
            1
        );
    }

    #[test]
    fn ansi_colors_tabs_and_overstrikes() {
        let cells = display_line(&ln("a\x1b[31mb"), DisplayMode::Ansi);
        assert_eq!(cells.len(), 2);
        assert_eq!(cells[0].ansi, None);
        assert_eq!(cells[1].ansi.and_then(|s| s.fg), Some([205, 49, 49]));
        assert_eq!((cells[0].col, cells[1].col), (0, 6));

        let joined_across_ansi = display_line(&ln("a\x1b[31m\u{0301}b"), DisplayMode::Ansi);
        assert_eq!(
            joined_across_ansi.iter().map(|c| c.ch.as_str()).collect::<Vec<_>>(),
            vec!["a\u{0301}", "b"]
        );
        assert_eq!(joined_across_ansi[1].ansi.and_then(|s| s.fg), Some([205, 49, 49]));

        for reset in ["\x1b[0m", "\x1b[m"] {
            let line = format!("\x1b[31ma{reset}b");
            let c = display_line(&ln(&line), DisplayMode::Ansi);
            assert_eq!(c[0].ansi.and_then(|s| s.fg), Some([205, 49, 49]));
            assert_eq!(c[1].ansi, None);
        }

        assert_eq!(glyphs("\x1b[2Jx", DisplayMode::Ansi), "␛[2Jx");
        assert_eq!(
            display_line(&ln("\x1b[38;5;196mx"), DisplayMode::Ansi)[0]
                .ansi
                .and_then(|s| s.fg),
            Some([255, 0, 0])
        );
        assert_eq!(
            display_line(&ln("\x1b[38;2;10;20;30mx"), DisplayMode::Ansi)[0]
                .ansi
                .and_then(|s| s.fg),
            Some([10, 20, 30])
        );

        assert_eq!(glyphs("\tx", DisplayMode::Ansi), "    x");
        assert_eq!(glyphs("a\tx", DisplayMode::Ansi), "a   x");
        assert_eq!(glyphs("abcd\tx", DisplayMode::Ansi), "abcd    x");
        assert_eq!(glyphs("\x1b[31mab\tx", DisplayMode::Ansi), "ab  x");
        for text in ["漢\tx", "e\u{0301}\tx", "👍🏽\tx"] {
            let c = display_line(&ln(text), DisplayMode::Ansi);
            assert_eq!(c.iter().position(|cell| cell.ch == "x"), Some(4));
            assert_eq!(display_width(text, DisplayMode::Ansi), 5);
        }

        let bold = display_line(&ln("aN\x08NA\x08Ab"), DisplayMode::Ansi);
        assert_eq!(bold[1].ch, "N");
        assert_eq!((bold[1].col, bold[1].source_end), (1, 4));
        assert_eq!(bold[1].ansi.map(|s| (s.bold, s.underline)), Some((true, false)));

        for text in ["_\x08f", "f\x08_"] {
            let c = display_line(&ln(text), DisplayMode::Ansi);
            assert_eq!(c.len(), 1);
            assert_eq!(c[0].ch, "f");
            assert_eq!(c[0].ansi.map(|s| (s.bold, s.underline)), Some((false, true)));
        }

        let combo = display_line(&ln("_\x08X\x08X\x08Xy"), DisplayMode::Ansi);
        assert_eq!(combo[0].ch, "X");
        assert_eq!(combo[0].ansi.map(|s| (s.bold, s.underline)), Some((true, true)));
        assert_eq!((combo[0].col, combo[0].source_end), (0, 7));

        let emoji_ov = display_line(&ln("😀\x08😀"), DisplayMode::Ansi);
        assert_eq!(emoji_ov.len(), 2);
        assert_eq!((emoji_ov[0].ch.as_str(), emoji_ov[1].ch.as_str()), ("😀", ""));
        assert!(emoji_ov[0].ansi.unwrap().bold && emoji_ov[1].ansi.unwrap().bold);

        let multi_span = Line::with_spans(
            "_\x08f",
            vec![
                Span::simple(0, "_\x08", TokenClass::Punctuation),
                Span::simple(2, "f", TokenClass::Keyword),
            ],
        );
        let kw = Style {
            fg: Some([1, 2, 3]),
            ..Style::default()
        };
        let styled = display_line_with(&multi_span, DisplayMode::Ansi, |s| {
            if s.cls == TokenClass::Keyword {
                kw
            } else {
                Style::default()
            }
        });
        assert_eq!(styled[0].syntax, kw);
        assert_eq!(
            styled[0].ansi,
            Some(Style {
                underline: true,
                ..kw
            })
        );
    }

    #[test]
    fn hidden_mode_and_column_mappings() {
        assert_eq!(glyphs("a\x1b[31mb", DisplayMode::Hidden), "ab");
        assert_eq!(glyphs("a\x1b[2Jb", DisplayMode::Hidden), "ab");
        assert_eq!(glyphs("\x1b[?25hx", DisplayMode::Hidden), "x");
        assert_eq!(glyphs("\x1b[0 qx", DisplayMode::Hidden), "x");
        assert_eq!(glyphs("a\x1b[", DisplayMode::Hidden), "a…[");

        let collapsed = display_line(&ln("a\x01\x02\x03b"), DisplayMode::Hidden);
        assert_eq!(collapsed[1].ch, "…");
        assert_eq!((collapsed[1].col, collapsed[1].source_end), (1, 4));
        assert_eq!(collapsed[2].col, 4);

        let mixed = ln("a漢e\u{0301}b");
        let disp_cols: Vec<usize> = (0..=5)
            .map(|col| display_column_of(&mixed, DisplayMode::Pictures, col))
            .collect();
        assert_eq!(disp_cols, vec![0, 1, 3, 3, 4, 5]);
        let src_cols: Vec<usize> = (0..=5)
            .map(|col| source_column_of(&mixed, DisplayMode::Pictures, col))
            .collect();
        assert_eq!(src_cols, vec![0, 1, 1, 2, 4, 5]);

        let ansi_line = ln("a\x1b[31mb");
        assert_eq!(display_column_of(&ansi_line, DisplayMode::Ansi, 3), 1);
        assert_eq!(display_column_of(&ansi_line, DisplayMode::Ansi, 6), 1);
        assert_eq!(source_column_of(&ansi_line, DisplayMode::Ansi, 1), 6);
        assert_eq!(source_column_of(&ln("\x1b[31m"), DisplayMode::Ansi, 0), 0);

        assert_eq!(display_column_of("abc", DisplayMode::Pictures, 99), 3);
        assert_eq!(display_column_of("é\x07z", DisplayMode::Pictures, 2), 2);
        assert_eq!(display_column_of("é\x07z", DisplayMode::Pictures, 99), 3);
        assert_ne!(display_column_of("é\x07z", DisplayMode::Pictures, 99), 99);
    }

    #[test]
    fn truncate_drawn_characters_and_character_at() {
        assert_eq!(truncate("漢字かな", 8, true), "漢字かな");
        assert_eq!(truncate("漢字かな", 6, true), "漢字…");
        assert_eq!(truncate("漢字かな", 6, false), "…かな");
        assert_eq!(truncate("a\tb\tc\td", 4, true), "a\tb…");
        assert_eq!(truncate("e\u{0301}e\u{0301}e\u{0301}", 2, true), "e\u{0301}…");
        assert_eq!(truncate("abc", 1, true), "…");
        assert_eq!(truncate("a\u{200b}b", 3, true), "a\u{200b}b");
        assert_eq!(truncate("a\u{200b}bc", 3, true), "a\u{200b}…");

        assert_eq!(
            drawn_characters("\x01\u{0301}z"),
            vec!["\x01\u{0301}".to_owned(), "z".to_owned()]
        );
        let cps: Vec<char> = "\x01\x02\u{0301}z".chars().collect();
        assert_eq!(character_at(&cps, 1), CharRange { start: 1, end: 3 });
        assert_eq!(character_at(&cps, 2), CharRange { start: 1, end: 3 });
    }

    #[test]
    fn wide_detection_sgr_and_draws_as_pictures() {
        assert!(has_wide_character("a漢", DisplayMode::Pictures));
        assert!(!has_wide_character("e\u{0301}x", DisplayMode::Pictures));
        assert!(!has_wide_character("漢\x08x", DisplayMode::Ansi));
        assert!(has_wide_character("漢\x08x", DisplayMode::Pictures));

        assert!(draws_as_pictures("plain", DisplayMode::Ansi));
        assert!(draws_as_pictures("bell\x07", DisplayMode::Ansi));
        assert!(!draws_as_pictures("bell\x07", DisplayMode::Hidden));
        assert!(!draws_as_pictures("abc\td", DisplayMode::Ansi));
        assert!(!draws_as_pictures("\x1b[mx", DisplayMode::Ansi));
        assert!(draws_as_pictures("\x1b[2Jx", DisplayMode::Ansi));
        assert!(!draws_as_pictures("N\x08N", DisplayMode::Ansi));

        assert_eq!(xterm256(1), [205, 49, 49]);
        assert_eq!(xterm256(16), [0, 0, 0]);
        assert_eq!(xterm256(231), [255, 255, 255]);
        assert_eq!(xterm256(232), [8, 8, 8]);
        assert_eq!(xterm256(255), [238, 238, 238]);

        let s = apply_sgr(Style::default(), "1;2;3;4;33;45");
        assert!(s.bold && s.dim && s.italic && s.underline);
        assert_eq!(s.fg, Some([229, 229, 16]));
        assert_eq!(s.bg, Some([188, 63, 188]));
        let cleared = apply_sgr(s, "22;23;24;39;49");
        assert_eq!(cleared, Style::default());
        assert_eq!(apply_sgr(Style::default(), "38").fg, None);
        assert_eq!(apply_sgr(Style::default(), "48;5;21").bg, Some([0, 0, 255]));
        assert_eq!(apply_sgr(Style::default(), "48;2;9;8;7").bg, Some([9, 8, 7]));
    }

    #[test]
    fn has_non_printable_matches_char_predicate() {
        let line_samples = [
            "",
            "clean ASCII 0123456789 !@#$%^&*()_+-=[]{}|;:',.<>/?~",
            "tab\there",
            "trailing\t",
            "\x1b[31mred\x1b[0m",
            "\x1b[2Jclear-screen",
            "N\x08NA\x08A",
            "_\x08u",
            "bell\x07and\x00nul",
            "del\x7fhere",
            "c1-start\u{0080}end",
            "c1-end\u{009f}end",
            "nbsp\u{00a0}latin1-é-ü",
            "漢字と😀とe\u{0301}",
            "漢字\tafter-wide",
            "漢字\u{0085}nel",
        ];
        for sample in line_samples {
            assert_eq!(
                has_non_printable(sample),
                sample.chars().any(is_non_printable_char),
                "has_non_printable({sample:?})"
            );
        }
        assert!(has_non_printable("first\nsecond"));
        assert!(!has_non_printable("plain ascii ~"));
        assert!(has_non_printable("multi-byte prefix 漢字\u{0090}suffix"));
        assert!(!has_non_printable("multi-byte printable 漢字\u{00a0}😀"));
    }
}
