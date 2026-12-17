use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{
    RecoloringHighlighter, classes_from_lines, lines_from_classes,
};
use crate::languages::scanned::common::next_char_boundary;
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{
    Highlighter, HunkStructureContext, InterpreterRule, Language, LanguageMetadata, WordMatcher,
    lookup_language_by_name,
};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn is_conditional(w: &str) -> bool {
    matches!(w, "ifeq" | "ifneq" | "ifdef" | "ifndef" | "else" | "endif")
}

fn is_modifier(w: &str) -> bool {
    matches!(
        w,
        "export" | "unexport" | "override" | "private" | "undefine"
    )
}

fn is_include(w: &str) -> bool {
    matches!(
        w,
        "include" | "-include" | "sinclude" | "load" | "-load" | "vpath"
    )
}

fn is_directive(w: &str) -> bool {
    is_conditional(w) || is_modifier(w) || is_include(w) || matches!(w, "define" | "endef")
}

fn is_function(w: &str) -> bool {
    matches!(
        w,
        "abspath"
            | "addprefix"
            | "addsuffix"
            | "and"
            | "basename"
            | "call"
            | "dir"
            | "error"
            | "eval"
            | "file"
            | "filter"
            | "filter-out"
            | "findstring"
            | "firstword"
            | "flavor"
            | "foreach"
            | "guile"
            | "if"
            | "info"
            | "intcmp"
            | "join"
            | "lastword"
            | "let"
            | "notdir"
            | "or"
            | "origin"
            | "patsubst"
            | "realpath"
            | "shell"
            | "sort"
            | "strip"
            | "subst"
            | "suffix"
            | "value"
            | "warning"
            | "wildcard"
            | "word"
            | "wordlist"
            | "words"
    )
}

fn is_special_target(name: &str) -> bool {
    name.len() >= 2
        && name.starts_with('.')
        && name.as_bytes()[1..]
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b == b'_')
}

fn match_word(text: &str, at: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut pos = at;
    if bytes.get(pos) == Some(&b'-') {
        pos += 1;
    }
    let seg_start = pos;
    while pos < bytes.len() && bytes[pos].is_ascii_lowercase() {
        pos += 1;
    }
    if pos == seg_start {
        return None;
    }
    while bytes.get(pos) == Some(&b'-')
        && bytes.get(pos + 1).is_some_and(u8::is_ascii_lowercase)
    {
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_lowercase() {
            pos += 1;
        }
    }
    Some(&text[at..pos])
}

const COMMENTS: u32 = 1;
const COMMAS: u32 = 2;
const EQUALS: u32 = 4;
const CONDITIONAL: u32 = 8;
const RULE: u32 = 16;
const NAMES: u32 = 32;
const VARIABLE: u32 = 64;

#[derive(Clone, Copy)]
struct Mask {
    start: usize,
    end: usize,
    fill: u8,
}

#[derive(Clone, Copy)]
struct Separator {
    start: usize,
    end: usize,
    assignment: bool,
}

struct BodyRange {
    start: usize,
    end: usize,
    syntax: u32,
}

struct Reference {
    end: usize,
    body: Option<BodyRange>,
}

struct Frame {
    resume: usize,
    limit: usize,
    syntax: u32,
}

struct Script {
    start: usize,
    end: usize,
}

struct Target {
    name: String,
    offset: usize,
}

struct OpenRule {
    targets: Vec<Target>,
    start: usize,
    end: usize,
    script_idx: Option<usize>,
}

struct OpenDefine {
    start: usize,
    name: Option<String>,
    name_offset: usize,
}

struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    classes: Vec<Option<TokenClass>>,
    entries: Vec<TreeEntry>,
    shell: Vec<Script>,
    masks: Vec<Mask>,
    closes: Vec<usize>,
    one_shell: bool,
    prefix: char,
    in_rule: Option<bool>,
    open_rule: Option<OpenRule>,
    defines: usize,
    define_info: Option<OpenDefine>,
}

impl<'a> Scanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        static ONESHELL_RE: OnceLock<Regex> = OnceLock::new();
        let oneshell_re =
            ONESHELL_RE.get_or_init(|| Regex::new(r"(?m)^\.ONESHELL[ \t]*:").unwrap());
        let mut s = Self {
            text,
            bytes: text.as_bytes(),
            classes: vec![None; text.len()],
            entries: Vec::new(),
            shell: Vec::new(),
            masks: Vec::new(),
            closes: vec![0; text.len()],
            one_shell: oneshell_re.is_match(text),
            prefix: '\t',
            in_rule: None,
            open_rule: None,
            defines: 0,
            define_info: None,
        };
        let mut at = 0usize;
        while at < s.bytes.len() {
            let end = s.logical_end(at);
            s.match_references(at, end);
            s.line(at, end);
            if end >= s.bytes.len() {
                break;
            }
            at = end + 1;
        }
        s.close_rule();
        if s.defines > 0 {
            s.close_define(s.bytes.len());
        }
        s.color_shell();
        (s.classes, s.entries)
    }

    fn logical_end(&self, mut at: usize) -> usize {
        loop {
            let Some(rel) = self.bytes[at..].iter().position(|&b| b == b'\n') else {
                return self.bytes.len();
            };
            let end = at + rel;
            let mut backslashes = 0usize;
            let mut i = if end > at && self.bytes[end - 1] == b'\r' {
                end - 1
            } else {
                end
            };
            while i > at && self.bytes[i - 1] == b'\\' {
                backslashes += 1;
                i -= 1;
            }
            if backslashes.is_multiple_of(2) {
                return end;
            }
            at = end + 1;
        }
    }

    fn match_references(&mut self, start: usize, end: usize) {
        let mut open: Vec<(usize, u8)> = Vec::new();
        let mut depths: Vec<usize> = Vec::new();
        let mut i = start;
        while i < end {
            let b = self.bytes[i];
            if b == b'$' {
                if let Some(&next) = self.bytes.get(i + 1)
                    && i + 1 < end
                {
                    if next == b'(' || next == b'{' {
                        open.push((i, next));
                        depths.push(0);
                    }
                    if matches!(next, b'$' | b'(' | b'{') {
                        i += 2;
                        continue;
                    }
                }
                i += 1;
                continue;
            }
            if let Some(&(_, bracket)) = open.last() {
                let close_ch = if bracket == b'(' { b')' } else { b'}' };
                if b == bracket {
                    *depths.last_mut().unwrap() += 1;
                } else if b == close_ch {
                    let top_depth = depths.last_mut().unwrap();
                    if *top_depth > 0 {
                        *top_depth -= 1;
                    } else {
                        let (open_at, _) = open.pop().unwrap();
                        depths.pop();
                        self.closes[open_at] = i;
                    }
                }
            }
            i = next_char_boundary(self.text, i);
        }
    }

    fn escaped(&self, at: usize) -> bool {
        let mut i = at;
        while i > 0 && self.bytes[i - 1] == b'\\' {
            i -= 1;
        }
        (at - i) % 2 == 1
    }

    fn space(&self, mut at: usize, end: usize) -> usize {
        while at < end {
            let b = self.bytes[at];
            if b == b' ' || b == b'\t' {
                at += 1;
            } else if b == b'\\' {
                if self.bytes.get(at + 1) == Some(&b'\n') && at + 1 < end {
                    at += 2;
                } else if self.bytes.get(at + 1) == Some(&b'\r')
                    && self.bytes.get(at + 2) == Some(&b'\n')
                    && at + 2 < end
                {
                    at += 3;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        at.min(end)
    }

    fn trim_end(&self, start: usize, mut end: usize) -> usize {
        while end > start && matches!(self.bytes[end - 1], b' ' | b'\t' | b'\r') {
            end -= 1;
        }
        end
    }

    fn directive(&self, at: usize, end: usize) -> Option<&'a str> {
        let word = match_word(self.text, at)?;
        if at + word.len() > end || !is_directive(word) {
            return None;
        }
        let next = at + word.len();
        if next >= end {
            return Some(word);
        }
        let ch = self.text[next..end].chars().next().unwrap_or(' ');
        (ch.is_whitespace() || matches!(ch, '(' | '"' | '\'' | '#')).then_some(word)
    }

    fn starts_with_prefix(&self, at: usize, end: usize) -> bool {
        at < end && self.text[at..end].starts_with(self.prefix)
    }

    fn line(&mut self, start: usize, end: usize) {
        if self.defines > 0 {
            self.define_line(start, end);
            return;
        }
        if self.starts_with_prefix(start, end) && self.in_rule != Some(false) {
            self.recipe(start, end);
            return;
        }
        let mut at = self.space(start, end);
        if at == end {
            return;
        }
        if self.bytes[at] == b'#' {
            self.classes[at..end].fill(Some(TokenClass::Comment));
            self.hide_from_shell(start, end);
            return;
        }
        let separator = self.separator(at, end);
        let named = separator.is_some_and(|sep| {
            sep.assignment
                && !self.text[at..self.trim_end(at, sep.start)]
                    .chars()
                    .any(char::is_whitespace)
        });
        let mut word = if named {
            None
        } else {
            self.directive(at, end)
        };
        if let Some(w) = word
            && is_conditional(w)
        {
            let mut cur_w = Some(w);
            while let Some(cw) = cur_w
                && is_conditional(cw)
            {
                self.classes[at..at + cw.len()].fill(Some(TokenClass::ControlKeyword));
                at = self.space(at + cw.len(), end);
                cur_w = self.directive(at, end);
            }
            self.in_rule.get_or_insert(false);
            self.scan_text(at, end, COMMENTS | CONDITIONAL);
            self.hide_from_shell(start, end);
            return;
        }
        self.close_rule();
        self.in_rule = Some(false);
        let line_start = at;
        if !named {
            at = self.modifiers(at, end);
            word = self.directive(at, end);
        }
        if word == Some("endef") {
            let wlen = "endef".len();
            self.classes[at..at + wlen].fill(Some(TokenClass::StorageKeyword));
            self.scan_text(at + wlen, end, COMMENTS);
            return;
        }
        if word == Some("define") {
            let wlen = "define".len();
            self.classes[at..at + wlen].fill(Some(TokenClass::StorageKeyword));
            at = self.space(at + wlen, end);
            let sep = self.separator(at, end).filter(|s| s.assignment);
            if let Some(op) = sep {
                self.classes[op.start..op.end].fill(Some(TokenClass::Operator));
            }
            let name_end = self.trim_end(at, sep.map_or(end, |s| s.start));
            let name = self.name(at, name_end);
            self.defines = 1;
            self.define_info = Some(OpenDefine {
                start: line_start,
                name,
                name_offset: at,
            });
            return;
        }
        if let Some(w) = word
            && is_include(w)
        {
            self.classes[at..at + w.len()].fill(Some(TokenClass::Keyword));
            self.scan_text(at + w.len(), end, COMMENTS);
            return;
        }
        let statement = if at == line_start {
            separator
        } else {
            self.separator(at, end)
        };
        if let Some(stmt) = statement {
            if stmt.assignment {
                self.assignment(at, stmt, end, Some(line_start));
            } else {
                self.rule(at, stmt, end);
            }
        } else {
            let flags = if at == line_start {
                COMMENTS
            } else {
                COMMENTS | NAMES
            };
            self.scan_text(at, end, flags);
        }
    }

    fn hide_from_shell(&mut self, start: usize, end: usize) {
        self.masks.push(Mask {
            start,
            end,
            fill: b' ',
        });
    }

    fn modifiers(&mut self, mut at: usize, end: usize) -> usize {
        while let Some(word) = self.directive(at, end)
            && is_modifier(word)
        {
            self.classes[at..at + word.len()].fill(Some(TokenClass::StorageKeyword));
            at = self.space(at + word.len(), end);
        }
        at
    }

    fn separator(&self, from: usize, end: usize) -> Option<Separator> {
        let mut i = from;
        while i < end {
            let b = self.bytes[i];
            if b == b'$' {
                i = self.reference_end(i, end);
                continue;
            }
            if (b == b'#' || b == b';') && !self.escaped(i) {
                return None;
            }
            if (b == b'=' || b == b':') && self.escaped(i) {
                i += 1;
                continue;
            }
            if b == b'=' {
                let op = if i > from && matches!(self.bytes[i - 1], b'?' | b'+' | b'!') {
                    i - 1
                } else {
                    i
                };
                return Some(Separator {
                    start: op,
                    end: i + 1,
                    assignment: true,
                });
            }
            if b == b':' {
                let mut colons = i;
                while colons < end && self.bytes[colons] == b':' {
                    colons += 1;
                }
                if self.bytes.get(colons) == Some(&b'=') && colons < end {
                    return Some(Separator {
                        start: i,
                        end: colons + 1,
                        assignment: true,
                    });
                }
                let op = if i > from && self.bytes[i - 1] == b'&' {
                    i - 1
                } else {
                    i
                };
                return Some(Separator {
                    start: op,
                    end: colons,
                    assignment: false,
                });
            }
            i = next_char_boundary(self.text, i);
        }
        None
    }

    fn assignment(
        &mut self,
        at: usize,
        separator: Separator,
        end: usize,
        entry_start: Option<usize>,
    ) {
        let trimmed = self.trim_end(at, separator.start);
        let name = self.name(at, trimmed);
        self.classes[separator.start..separator.end].fill(Some(TokenClass::Operator));
        let value = self.space(separator.end, end);
        let value_end = self.scan_text(value, end, COMMENTS);
        if self.bytes[separator.start] == b'!' {
            self.shell.push(Script {
                start: value,
                end: value_end,
            });
        }
        let prefix_val = &self.text[value..value_end];
        if name.as_deref() == Some(".RECIPEPREFIX") && !prefix_val.contains('$') {
            self.prefix = prefix_val.chars().next().unwrap_or('\t');
        }
        if let (Some(n), Some(es)) = (name, entry_start) {
            self.entries.push(TreeEntry {
                entry: LocatedEntry {
                    kind: StructureKind::Variable,
                    label: n.clone(),
                    name: Some(n),
                    name_offset: Some(at),
                    start_offset: es,
                    end_offset: end,
                    ast_kind: "assignment".to_owned(),
                    meta: None,
                },
                children: Vec::new(),
            });
        }
    }

    fn name(&mut self, start: usize, end: usize) -> Option<String> {
        let text_stop = self.scan_text(start, end, COMMENTS | NAMES);
        let stop = self.trim_end(start, text_stop);
        let name = &self.text[start..stop];
        (!name.is_empty() && !name.contains('$')).then(|| name.to_owned())
    }

    fn rule(&mut self, at: usize, separator: Separator, end: usize) {
        let mut targets = Vec::new();
        let mut i = at;
        while i < separator.start {
            i = self.space(i, separator.start);
            let mut j = i;
            let mut plain = true;
            while j < separator.start {
                let ch = self.text[j..separator.start].chars().next().unwrap_or(' ');
                if ch.is_whitespace() {
                    break;
                }
                if ch == '\\' {
                    if matches!(self.bytes.get(j + 1), Some(b'\r' | b'\n')) {
                        break;
                    }
                    let esc_end = if j + 1 < separator.start {
                        next_char_boundary(self.text, j + 1).min(separator.start)
                    } else {
                        separator.start
                    };
                    self.classes[j..esc_end].fill(Some(TokenClass::FunctionName));
                    j = esc_end;
                } else if ch == '$' {
                    plain = false;
                    let ref_end = self.reference_end(j, separator.start);
                    self.scan_text(j, ref_end, 0);
                    j = ref_end;
                } else {
                    let next_j = j + ch.len_utf8();
                    self.classes[j..next_j].fill(Some(TokenClass::FunctionName));
                    j = next_j;
                }
            }
            let name = &self.text[i..j];
            if plain && !name.is_empty() && !is_special_target(name) {
                targets.push(Target {
                    name: name.to_owned(),
                    offset: i,
                });
            }
            i = j.max(next_char_boundary(self.text, i));
        }
        self.classes[separator.start..separator.end].fill(Some(TokenClass::Operator));
        if let Some(assign) = self.separator(separator.end, end).filter(|s| s.assignment) {
            let sp = self.space(separator.end, end);
            let name_pos = self.modifiers(sp, end);
            self.assignment(name_pos, assign, end, None);
            return;
        }
        self.in_rule = Some(true);
        self.open_rule = Some(OpenRule {
            targets,
            start: at,
            end,
            script_idx: None,
        });
        self.scan_text(separator.end, end, COMMENTS | RULE);
    }

    fn recipe(&mut self, start: usize, end: usize) {
        let prefix_len = self.prefix.len_utf8();
        let mut at = (start + prefix_len).min(end);
        while at < end && matches!(self.bytes[at], b'@' | b'-' | b'+' | b' ' | b'\t') {
            if !matches!(self.bytes[at], b' ' | b'\t') {
                self.classes[at] = Some(TokenClass::Operator);
            }
            at += 1;
        }
        self.masks.push(Mask {
            start,
            end: at,
            fill: b' ',
        });
        let mut search = at;
        while let Some(rel_nl) = self.bytes[search..end].iter().position(|&b| b == b'\n') {
            let line = search + rel_nl + 1;
            if line >= end {
                break;
            }
            if self.starts_with_prefix(line, end) {
                self.masks.push(Mask {
                    start: line,
                    end: line + prefix_len,
                    fill: b' ',
                });
            }
            search = line;
        }

        if self.one_shell
            && let Some(ref rule) = self.open_rule
            && let Some(s_idx) = rule.script_idx
        {
            self.shell[s_idx].end = end;
        } else {
            let s_idx = self.shell.len();
            self.shell.push(Script { start: at, end });
            if let Some(ref mut rule) = self.open_rule {
                rule.script_idx = Some(s_idx);
            }
        }
        self.scan_text(at, end, 0);
        if let Some(ref mut rule) = self.open_rule {
            rule.end = end;
        }
    }

    fn define_line(&mut self, start: usize, end: usize) {
        let at = self.space(start, end);
        let word = if self.starts_with_prefix(start, end) {
            None
        } else {
            self.directive(at, end)
        };
        if word != Some("define") && word != Some("endef") {
            self.scan_text(start, end, 0);
            return;
        }
        let w = word.unwrap();
        self.classes[at..at + w.len()].fill(Some(TokenClass::StorageKeyword));
        self.scan_text(at + w.len(), end, 0);
        if w == "define" {
            self.defines += 1;
        } else {
            self.defines -= 1;
        }
        if self.defines == 0 {
            self.close_define(end);
        }
    }

    fn close_define(&mut self, end: usize) {
        let Some(def) = self.define_info.take() else {
            return;
        };
        let Some(name) = def.name else {
            return;
        };
        self.entries.push(TreeEntry {
            entry: LocatedEntry {
                kind: StructureKind::Variable,
                label: format!("define {name}"),
                name: Some(name),
                name_offset: Some(def.name_offset),
                start_offset: def.start,
                end_offset: end,
                ast_kind: "define".to_owned(),
                meta: None,
            },
            children: Vec::new(),
        });
    }

    fn close_rule(&mut self) {
        let Some(rule) = self.open_rule.take() else {
            return;
        };
        for target in rule.targets {
            self.entries.push(TreeEntry {
                entry: LocatedEntry {
                    kind: StructureKind::Function,
                    label: target.name.clone(),
                    name: Some(target.name),
                    name_offset: Some(target.offset),
                    start_offset: rule.start,
                    end_offset: rule.end,
                    ast_kind: "rule".to_owned(),
                    meta: None,
                },
                children: Vec::new(),
            });
        }
    }

    fn scan_text(&mut self, start: usize, end: usize, syntax: u32) -> usize {
        let mut outer: Vec<Frame> = Vec::new();
        let mut limit = end;
        let mut flags = syntax;
        let mut i = start;
        loop {
            if i >= limit {
                let Some(frame) = outer.pop() else {
                    return end;
                };
                i = frame.resume;
                limit = frame.limit;
                flags = frame.syntax;
                continue;
            }
            let b = self.bytes[i];
            if b == b'$' {
                let r = self.reference(i, limit);
                if let Some(body) = r.body {
                    outer.push(Frame {
                        resume: r.end,
                        limit,
                        syntax: flags,
                    });
                    i = body.start;
                    limit = body.end;
                    flags = body.syntax;
                } else {
                    i = r.end;
                }
                continue;
            }
            if (flags & COMMENTS) != 0 && b == b'#' && !self.escaped(i) {
                self.classes[i..limit].fill(Some(TokenClass::Comment));
                return i;
            }
            let next_i = next_char_boundary(self.text, i);
            if (flags & VARIABLE) != 0 {
                let cls = if b == b':' {
                    TokenClass::Operator
                } else {
                    TokenClass::PropertyName
                };
                self.classes[i..next_i].fill(Some(cls));
                if b == b':' {
                    flags = EQUALS;
                }
            } else if (flags & (COMMAS | CONDITIONAL)) != 0 && b == b',' {
                self.classes[i] = Some(TokenClass::Punctuation);
            } else if (flags & EQUALS) != 0 && b == b'=' {
                self.classes[i] = Some(TokenClass::Operator);
            } else if (flags & RULE) != 0 && (b == b'|' || b == b':') {
                self.classes[i] = Some(TokenClass::Operator);
            } else if (flags & RULE) != 0 && b == b';' && !self.escaped(i) {
                self.classes[i] = Some(TokenClass::Punctuation);
                self.shell.push(Script {
                    start: i + 1,
                    end: limit,
                });
                flags = 0;
            } else if (flags & CONDITIONAL) != 0 && (b == b'(' || b == b')') {
                self.classes[i] = Some(TokenClass::Bracket);
            } else if (flags & CONDITIONAL) != 0 && (b == b'"' || b == b'\'') {
                let stop = self.bytes[i + 1..limit]
                    .iter()
                    .position(|&x| x == b)
                    .map_or(limit, |rel| i + 1 + rel);
                let resume = (stop + 1).min(limit);
                self.classes[i..resume].fill(Some(TokenClass::String));
                outer.push(Frame {
                    resume,
                    limit,
                    syntax: flags,
                });
                limit = stop;
                flags = 0;
            } else if (flags & NAMES) != 0 {
                let ch = self.text[i..next_i].chars().next().unwrap_or(' ');
                if !ch.is_whitespace() {
                    self.classes[i..next_i].fill(Some(TokenClass::PropertyName));
                }
            }
            i = next_i;
        }
    }

    fn closing(&self, at: usize, end: usize) -> Option<usize> {
        let close = self.closes[at];
        (close > 0 && close < end).then_some(close)
    }

    fn reference_end(&self, at: usize, end: usize) -> usize {
        if at + 1 >= end {
            return at + 1;
        }
        let next = self.text[at + 1..end].chars().next().unwrap_or(' ');
        if next.is_whitespace() {
            return at + 1;
        }
        if next != '(' && next != '{' {
            return at + 1 + next.len_utf8();
        }
        self.closing(at, end).map_or(end, |c| c + 1)
    }

    fn reference(&mut self, at: usize, end: usize) -> Reference {
        let ref_end = self.reference_end(at, end);
        if ref_end == at + 1 {
            return Reference {
                end: ref_end,
                body: None,
            };
        }
        let next = self.bytes[at + 1];
        self.classes[at] = Some(TokenClass::Punctuation);
        if next == b'$' {
            self.classes[at + 1] = Some(TokenClass::Punctuation);
            self.masks.push(Mask {
                start: at,
                end: at + 1,
                fill: b'_',
            });
            return Reference {
                end: ref_end,
                body: None,
            };
        }
        self.masks.push(Mask {
            start: at,
            end: ref_end,
            fill: b'_',
        });
        if next != b'(' && next != b'{' {
            self.classes[at + 1..ref_end].fill(Some(TokenClass::PropertyName));
            return Reference {
                end: ref_end,
                body: None,
            };
        }
        self.classes[at + 1] = Some(TokenClass::Bracket);
        let close = self.closing(at, end);
        if let Some(c) = close {
            self.classes[c] = Some(TokenClass::Bracket);
        }
        let body_end = close.unwrap_or(end);
        if let Some(name) = match_word(self.text, at + 2) {
            let args = at + 2 + name.len();
            if args < body_end
                && is_function(name)
                && self.text[args..body_end]
                    .chars()
                    .next()
                    .is_some_and(char::is_whitespace)
            {
                self.classes[at + 2..args].fill(Some(TokenClass::CallName));
                if name != "shell" {
                    return Reference {
                        end: ref_end,
                        body: Some(BodyRange {
                            start: args,
                            end: body_end,
                            syntax: COMMAS,
                        }),
                    };
                }
                let command = self.space(args, body_end);
                self.shell.push(Script {
                    start: command,
                    end: body_end,
                });
                return Reference {
                    end: ref_end,
                    body: Some(BodyRange {
                        start: command,
                        end: body_end,
                        syntax: 0,
                    }),
                };
            }
        }
        Reference {
            end: ref_end,
            body: Some(BodyRange {
                start: at + 2,
                end: body_end,
                syntax: VARIABLE,
            }),
        }
    }

    fn color_shell(&mut self) {
        let Some(shell_lang) = lookup_language_by_name("shell") else {
            return;
        };
        self.masks.sort_by_key(|m| m.start);
        for script in &self.shell {
            let start = script.start;
            let end = script.end;
            if start >= end {
                continue;
            }
            let mut view = self.bytes[start..end].to_vec();
            let mut masked = vec![false; view.len()];
            let mut covered = start;
            let mut m_idx = first_mask(&self.masks, start);
            while m_idx < self.masks.len() {
                let mask = self.masks[m_idx];
                if mask.start >= end {
                    break;
                }
                let from = mask.start.max(covered);
                let to = mask.end.min(end);
                covered = covered.max(mask.end);
                for i in from..to {
                    view[i - start] = mask.fill;
                    masked[i - start] = true;
                }
                m_idx += 1;
            }
            let Ok(view_str) = String::from_utf8(view) else {
                continue;
            };
            let lines = shell_lang.highlight_lines(&view_str, None, false);
            let shell_classes = classes_from_lines(&lines);
            for (i, is_masked) in masked.into_iter().enumerate() {
                if !is_masked
                    && let Some(Some(cls)) = shell_classes.get(i)
                {
                    self.classes[start + i] = Some(*cls);
                }
            }
        }
    }
}

fn first_mask(masks: &[Mask], start: usize) -> usize {
    let mut low = 0usize;
    let mut high = masks.len();
    while low < high {
        let mid = (low + high) / 2;
        if masks[mid].start < start {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    low
}

pub fn make_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::run(text).0)
}

pub fn make_document(text: &str) -> Document {
    let (classes, entries) = Scanner::run(text);
    scanned_document(text, &classes, &entries)
}

pub struct MakeLanguage;

static INTERPRETERS: [InterpreterRule; 2] = [
    InterpreterRule(&[WordMatcher::Exact("make")]),
    InterpreterRule(&[WordMatcher::Exact("gmake")]),
];

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[".mk"],
    filenames: &["Makefile", "makefile", "GNUmakefile"],
    filename_patterns: &[],
    aliases: &["makefile", "mk"],
    interpreters: &INTERPRETERS,
    signatures: &[],
    shared_extensions: &[],
};

impl Language for MakeLanguage {
    fn id(&self) -> &str {
        "make"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &META
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        make_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        make_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, make_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn make_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(MakeLanguage)).clone()
}
