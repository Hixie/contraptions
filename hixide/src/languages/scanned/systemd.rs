use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::evidence::first_content_line_offset;
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, SharedExtension,
};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn skip_hspace(s: &str, mut from: usize) -> usize {
    let bytes = s.as_bytes();
    while from < bytes.len() && (bytes[from] == b' ' || bytes[from] == b'\t') {
        from += 1;
    }
    from
}

fn space_before(s: &str, from: usize, to: usize) -> usize {
    let bytes = s.as_bytes();
    let mut end = to;
    while end > from && (bytes[end - 1] == b' ' || bytes[end - 1] == b'\t') {
        end -= 1;
    }
    end
}

fn ends_in_escape(s: &str, start: usize, end: usize) -> bool {
    let bytes = s.as_bytes();
    let mut bs = end;
    while bs > start && bytes[bs - 1] == b'\\' {
        bs -= 1;
    }
    (end - bs) % 2 == 1
}

fn is_boolean(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "yes" | "y" | "true" | "t" | "on" | "no" | "n" | "false" | "f" | "off"
    )
}

fn is_unit_suffix(u: &str) -> bool {
    matches!(
        u,
        "usec"
            | "us"
            | "µs"
            | "μs"
            | "nsec"
            | "ns"
            | "msec"
            | "ms"
            | "seconds"
            | "second"
            | "sec"
            | "s"
            | "minutes"
            | "minute"
            | "min"
            | "m"
            | "hours"
            | "hour"
            | "hr"
            | "h"
            | "days"
            | "day"
            | "d"
            | "weeks"
            | "week"
            | "w"
            | "months"
            | "month"
            | "M"
            | "years"
            | "year"
            | "y"
            | "K"
            | "G"
            | "T"
            | "P"
            | "E"
            | "B"
    )
}

fn is_unit_letter(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == 'µ' || ch == 'μ'
}

fn is_number(value: &str) -> bool {
    if value == "infinity" {
        return true;
    }
    let bytes = value.as_bytes();
    let first = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    if first == bytes.len() {
        return false;
    }
    let mut at = first;
    while at < bytes.len() {
        let num_start = skip_hspace(value, at);
        if at > first && bytes.get(num_start) == Some(&b'.') {
            return false;
        }
        let mut p = num_start;
        if bytes.get(p) == Some(&b'.') {
            p += 1;
            let frac_start = p;
            while p < bytes.len() && bytes[p].is_ascii_digit() {
                p += 1;
            }
            if p == frac_start {
                return false;
            }
        } else if bytes.get(p).is_some_and(u8::is_ascii_digit) {
            while p < bytes.len() && bytes[p].is_ascii_digit() {
                p += 1;
            }
            if bytes.get(p) == Some(&b'.') {
                let dot = p;
                p += 1;
                let frac_start = p;
                while p < bytes.len() && bytes[p].is_ascii_digit() {
                    p += 1;
                }
                if p == frac_start {
                    p = dot;
                }
            }
        } else {
            return false;
        }

        let unit_start = skip_hspace(value, p);
        if bytes.get(unit_start) == Some(&b'%') {
            if value[unit_start + 1..].chars().next().is_some_and(is_unit_letter) {
                return false;
            }
            at = unit_start + 1;
        } else if value[unit_start..].chars().next().is_some_and(is_unit_letter) {
            let mut unit_end = unit_start;
            for ch in value[unit_start..].chars() {
                if is_unit_letter(ch) {
                    unit_end += ch.len_utf8();
                } else {
                    break;
                }
            }
            if !is_unit_suffix(&value[unit_start..unit_end]) {
                return false;
            }
            at = unit_end;
        } else {
            at = unit_start;
        }
    }
    true
}

fn is_command_key(name: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\AExec(?:Start|Stop|Reload|Condition)(?:Pre|Post)?\z").unwrap()
    });
    re.is_match(name)
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?s)(?:\\.?|[^ \t"'\\]|"(?:[^"\\]|\\.)*"?|'(?:[^'\\]|\\.)*'?)+"#).unwrap()
    })
}

fn variable_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$(?:\$|\{([^}:]*)\}|[A-Za-z_][A-Za-z0-9_]*)").unwrap())
}

struct Segment {
    start: usize,
    end: usize,
    base: usize,
}

struct Scanner<'a> {
    text: &'a str,
    classes: Vec<Option<TokenClass>>,
    entries: Vec<TreeEntry>,
    section_idx: Option<usize>,
    segments: Vec<Segment>,
}

impl<'a> Scanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let mut s = Self {
            text,
            classes: vec![None; text.len()],
            entries: Vec::new(),
            section_idx: None,
            segments: Vec::new(),
        };
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut start = 0usize;
        while start <= len {
            let mut end = start;
            while end < len && bytes[end] != b'\n' && bytes[end] != b'\r' {
                end += 1;
            }
            let indent = skip_hspace(text, start);
            if indent < end && (bytes[indent] == b'#' || bytes[indent] == b';') {
                s.classes[indent..end].fill(Some(TokenClass::Comment));
            } else if ends_in_escape(text, start, end) {
                s.classes[end - 1] = Some(TokenClass::Punctuation);
                s.add_segment(start, end - 1);
            } else if indent < end || !s.segments.is_empty() {
                s.add_segment(start, end);
                s.logical_line();
            }
            if end >= len {
                break;
            }
            let pair = if bytes[end] == b'\n' { b'\r' } else { b'\n' };
            start = end + if bytes.get(end + 1) == Some(&pair) { 2 } else { 1 };
        }
        if !s.segments.is_empty() {
            s.logical_line();
        }
        (s.classes, s.entries)
    }

    fn add_segment(&mut self, start: usize, end: usize) {
        let base = self
            .segments
            .last()
            .map_or(0, |last| last.base + (last.end - last.start) + 1);
        self.segments.push(Segment { start, end, base });
    }

    fn segment_at(&self, at: usize) -> usize {
        let mut low = 0usize;
        let mut high = self.segments.len() - 1;
        while low < high {
            let mid = (low + high).div_ceil(2);
            if self.segments[mid].base <= at {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        low
    }

    fn mark(&mut self, cls: TokenClass, from: usize, to: usize) {
        if from >= to {
            return;
        }
        let mut idx = self.segment_at(from);
        while idx < self.segments.len() && self.segments[idx].base < to {
            let seg = &self.segments[idx];
            let low = from.max(seg.base) - seg.base;
            let high = (to - seg.base).min(seg.end - seg.start);
            if low < high {
                self.classes[seg.start + low..seg.start + high].fill(Some(cls));
            }
            idx += 1;
        }
    }

    fn offset(&self, at: usize) -> usize {
        let seg = &self.segments[self.segment_at(at)];
        seg.start + (at - seg.base).min(seg.end - seg.start)
    }

    fn logical_line(&mut self) {
        let owned: String;
        let line: &str = if self.segments.len() == 1 {
            &self.text[self.segments[0].start..self.segments[0].end]
        } else {
            let mut buf = String::new();
            for (i, seg) in self.segments.iter().enumerate() {
                if i > 0 {
                    buf.push(' ');
                }
                buf.push_str(&self.text[seg.start..seg.end]);
            }
            owned = buf;
            &owned
        };
        let indent = skip_hspace(line, 0);
        if line.as_bytes().get(indent) == Some(&b'[') {
            self.section_header(line, indent);
        } else if indent < line.len() {
            self.key_line(line, indent);
        }
        self.segments.clear();
    }

    fn section_header(&mut self, line: &str, indent: usize) {
        let close = line.rfind(']');
        let name_end = match close {
            Some(c) if c > indent => c,
            _ => space_before(line, indent + 1, line.len()),
        };
        self.mark(TokenClass::Bracket, indent, indent + 1);
        self.mark(TokenClass::InterfaceName, indent + 1, name_end);
        if let Some(c) = close
            && c >= name_end
        {
            self.mark(TokenClass::Bracket, name_end, c + 1);
        }
        let name = line[indent + 1..name_end].to_owned();
        let idx = self.entries.len();
        self.entries.push(TreeEntry {
            entry: LocatedEntry {
                kind: StructureKind::Object,
                label: format!("[{name}]"),
                name: Some(name),
                name_offset: Some(self.offset(indent + 1)),
                start_offset: self.offset(indent),
                end_offset: self.offset(line.len()),
                ast_kind: "section".to_owned(),
                meta: None,
            },
            children: Vec::new(),
        });
        self.section_idx = Some(idx);
    }

    fn key_line(&mut self, line: &str, indent: usize) {
        let Some(rel_eq) = line[indent..].find('=') else {
            return;
        };
        let equals = indent + rel_eq;
        let name_end = space_before(line, indent, equals);
        let name = &line[indent..name_end];
        self.mark(TokenClass::PropertyName, indent, indent + name.len());
        self.mark(TokenClass::Operator, equals, equals + 1);
        let start = skip_hspace(line, equals + 1);
        let end = space_before(line, start, line.len());
        if is_command_key(name) {
            self.command_line(line, start, end);
        } else {
            let value = &line[start..end];
            let cls = if is_boolean(value) {
                TokenClass::Boolean
            } else if is_number(value) {
                TokenClass::Number
            } else {
                TokenClass::String
            };
            self.mark(cls, start, end);
        }
        let val_bytes = &line.as_bytes()[start..end];
        let mut i = 0usize;
        while i + 1 < val_bytes.len() {
            if val_bytes[i] == b'%'
                && (val_bytes[i + 1].is_ascii_alphabetic() || val_bytes[i + 1] == b'%')
            {
                let at = start + i;
                let escaped = val_bytes[i + 1] == b'%';
                self.mark(TokenClass::Punctuation, at, at + 1);
                self.mark(
                    if escaped {
                        TokenClass::Punctuation
                    } else {
                        TokenClass::PropertyName
                    },
                    at + 1,
                    at + 2,
                );
                i += 2;
            } else {
                i += 1;
            }
        }

        let line_end = self.offset(line.len());
        if let Some(sec_idx) = self.section_idx {
            self.entries[sec_idx].entry.end_offset = line_end;
        }
        if name.is_empty() {
            return;
        }
        let key_entry = TreeEntry {
            entry: LocatedEntry {
                kind: StructureKind::Variable,
                label: name.to_owned(),
                name: Some(name.to_owned()),
                name_offset: Some(self.offset(indent)),
                start_offset: self.offset(indent),
                end_offset: line_end,
                ast_kind: "key".to_owned(),
                meta: None,
            },
            children: Vec::new(),
        };
        if let Some(sec_idx) = self.section_idx {
            self.entries[sec_idx].children.push(key_entry);
        } else {
            self.entries.push(key_entry);
        }
    }

    fn command_line(&mut self, line: &str, start: usize, end: usize) {
        let mut program = true;
        let mut expands = true;
        for m in word_re().find_iter(&line[start..end]) {
            let word = m.as_str();
            let at = start + m.start();
            if word == ";" {
                self.mark(TokenClass::Punctuation, at, at + 1);
                program = true;
            } else if program {
                let quote = usize::from(word.starts_with('"') || word.starts_with('\''));
                let mut prefix_end = at + quote;
                while prefix_end < at + word.len()
                    && matches!(
                        line.as_bytes()[prefix_end],
                        b'@' | b':' | b'+' | b'!' | b'|' | b'-'
                    )
                {
                    prefix_end += 1;
                }
                self.mark(TokenClass::CallName, at, at + word.len());
                self.mark(TokenClass::Operator, at + quote, prefix_end);
                expands = !line[at..prefix_end].contains(':');
                program = false;
            } else {
                self.mark(TokenClass::String, at, at + word.len());
                if expands && word.contains('$') {
                    self.variables(word, at);
                }
            }
        }
    }

    fn variables(&mut self, word: &str, at: usize) {
        let unquoted: String = word.chars().filter(|&c| c != '"' && c != '\'').collect();
        for caps in variable_re().captures_iter(word) {
            let m0 = caps.get(0).unwrap();
            let text = m0.as_str();
            let from = at + m0.start();
            if text == "$$" {
                self.mark(TokenClass::Punctuation, from, from + 2);
            } else if let Some(braced) = caps.get(1) {
                let close = from + 2 + braced.as_str().len();
                self.mark(TokenClass::Punctuation, from, from + 2);
                self.mark(TokenClass::PropertyName, from + 2, close);
                self.mark(TokenClass::Punctuation, close, from + text.len());
            } else if unquoted == text {
                self.mark(TokenClass::Punctuation, from, from + 1);
                self.mark(TokenClass::PropertyName, from + 1, from + text.len());
            }
        }
    }
}

pub fn systemd_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::run(text).0)
}

pub fn systemd_document(text: &str) -> Document {
    let (classes, entries) = Scanner::run(text);
    scanned_document(text, &classes, &entries)
}

fn is_systemd_unit_conf(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"\A[ \t]*\[(?:Unit|Install|Service|Socket|Timer|Mount|Automount|Swap|Path|Slice|Scope)\]",
        )
        .unwrap()
    });
    let Some(at) = first_content_line_offset(text, "#;") else {
        return false;
    };
    re.is_match(&text[at..])
}

pub struct SystemdLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[
        ".service",
        ".socket",
        ".timer",
        ".target",
        ".mount",
        ".automount",
        ".swap",
        ".path",
        ".slice",
    ],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["systemd-unit"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[SharedExtension {
        extension: ".conf",
        content: is_systemd_unit_conf,
    }],
};

impl Language for SystemdLanguage {
    fn id(&self) -> &str {
        "systemd"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        systemd_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        systemd_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, systemd_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn systemd_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(SystemdLanguage)).clone()
}
