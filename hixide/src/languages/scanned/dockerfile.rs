use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{
    RecoloringHighlighter, classes_from_lines, lines_from_classes,
};
use crate::languages::scanned::common::next_char_boundary;
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, lookup_language_by_name,
    lookup_language_for_source, shebang_words,
};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn is_instruction(name: &str) -> bool {
    matches!(
        name,
        "ADD"
            | "ARG"
            | "CMD"
            | "COPY"
            | "ENTRYPOINT"
            | "ENV"
            | "EXPOSE"
            | "FROM"
            | "HEALTHCHECK"
            | "LABEL"
            | "MAINTAINER"
            | "ONBUILD"
            | "RUN"
            | "SHELL"
            | "STOPSIGNAL"
            | "USER"
            | "VOLUME"
            | "WORKDIR"
    )
}

fn is_not_trigger(name: &str) -> bool {
    matches!(name, "FROM" | "MAINTAINER" | "ONBUILD")
}

fn is_flagged(name: &str) -> bool {
    matches!(name, "ADD" | "COPY" | "FROM" | "HEALTHCHECK" | "RUN")
}

fn directive_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?i)([ \t]*#[ \t]*)(syntax|escape|check)([ \t]*)=([ \t]*)(\S(?:.*\S)?)[ \t\r]*\z")
            .unwrap()
    })
}

fn heredoc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(\d*)(<<-?)(\s*)([^<]*)\z").unwrap())
}

fn modifier_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(?::?[-+?]|##?|%%?|//?)").unwrap())
}

fn is_posix_shell_name(shell: &str) -> bool {
    if let Some(shell_lang) = lookup_language_by_name("shell") {
        let rules = shell_lang.metadata().interpreters;
        if !rules.is_empty() {
            return rules
                .iter()
                .any(|rule| rule.0.len() == 1 && rule.0[0].matches(shell));
        }
    }
    matches!(shell, "sh" | "bash" | "dash" | "ash")
}

fn script_shebang_is_shell(script: &str) -> bool {
    let resolved = lookup_language_for_source(None, script);
    if resolved.id() != "plain-text" {
        return resolved.id() == "shell";
    }
    shebang_words(script)
        .and_then(|words| words.first().cloned())
        .is_some_and(|w| is_posix_shell_name(&w))
}

#[derive(Clone, Copy)]
struct Range {
    start: usize,
    end: usize,
}

struct JsonString {
    start: usize,
    end: usize,
    value: String,
}

struct Marker {
    start: usize,
    operator: Range,
    word: Range,
    delimiter: String,
    quoted: bool,
    strips_tabs: bool,
}

struct Body {
    start: usize,
    end: usize,
    terminator: Option<Range>,
}

struct Word {
    end: usize,
    equals: Option<usize>,
}

struct Stage {
    start: usize,
    end: usize,
    label: String,
    name: Option<String>,
    name_offset: Option<usize>,
    children: Vec<TreeEntry>,
}

struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    classes: Vec<Option<TokenClass>>,
    entries: Vec<TreeEntry>,
    gap: Vec<bool>,
    shell: Vec<Range>,
    escape: u8,
    posix: bool,
    seen: bool,
    stage: Option<Stage>,
    stage_shells: HashMap<String, bool>,
}

impl<'a> Scanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let mut s = Self {
            text,
            bytes: text.as_bytes(),
            classes: vec![None; text.len()],
            entries: Vec::new(),
            gap: vec![false; text.len()],
            shell: Vec::new(),
            escape: b'\\',
            posix: true,
            seen: false,
            stage: None,
            stage_shells: HashMap::new(),
        };
        let mut at = s.directives();
        while at < s.bytes.len() {
            let line_end = s.line_end(at);
            let first = s.blank_end(at, line_end);
            if first == line_end {
                at = line_end + 1;
            } else if s.bytes[first] == b'#' {
                s.classes[first..line_end].fill(Some(TokenClass::Comment));
                at = line_end + 1;
            } else {
                let end = s.logical_end(first);
                let after = s.instruction(first, end);
                if let Some(ref mut st) = s.stage {
                    st.end = after;
                }
                at = after + 1;
            }
        }
        s.close_stage();
        s.color_shell();
        (s.classes, s.entries)
    }

    fn directives(&mut self) -> usize {
        let mut at = 0usize;
        while at < self.bytes.len() {
            let line_end = self.line_end(at);
            let Some(caps) = directive_re().captures(&self.text[at..line_end]) else {
                break;
            };
            let hash = caps.get(1).unwrap().as_str();
            let key = caps.get(2).unwrap().as_str();
            let before_eq = caps.get(3).unwrap().as_str();
            let after_eq = caps.get(4).unwrap().as_str();
            let value = caps.get(5).unwrap().as_str();

            let key_start = at + hash.len();
            let equals = key_start + key.len() + before_eq.len();
            let value_start = equals + 1 + after_eq.len();

            self.classes[at..line_end].fill(Some(TokenClass::Comment));
            self.classes[key_start..key_start + key.len()].fill(Some(TokenClass::Keyword));
            self.classes[equals] = Some(TokenClass::Operator);
            self.classes[value_start..value_start + value.len()].fill(Some(TokenClass::String));
            if key.eq_ignore_ascii_case("escape") && matches!(value, "\\" | "`") {
                self.escape = value.as_bytes()[0];
            }
            at = line_end + 1;
        }
        at
    }

    fn line_end(&self, at: usize) -> usize {
        self.bytes[at..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(self.bytes.len(), |rel| at + rel)
    }

    fn blank_end(&self, mut at: usize, end: usize) -> usize {
        while at < end && matches!(self.bytes[at], b' ' | b'\t' | b'\r') {
            at += 1;
        }
        at
    }

    fn blank(&self, at: usize) -> bool {
        !self.gap[at]
            && self.text[at..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
    }

    fn space(&self, mut at: usize, end: usize) -> usize {
        while at < end {
            if self.gap[at] {
                at += 1;
            } else if self.blank(at) {
                at = next_char_boundary(self.text, at).min(end);
            } else {
                break;
            }
        }
        at
    }

    fn logical_end(&mut self, start: usize) -> usize {
        let mut line = start;
        loop {
            let line_end = self.line_end(line);
            let Some(esc) = self.continuation(line, line_end) else {
                return line_end;
            };
            let mut next = line_end + 1;
            let mut join_end = line_end;
            while next < self.bytes.len() {
                let next_end = self.line_end(next);
                let first = self.blank_end(next, next_end);
                if first < next_end && self.bytes[first] != b'#' {
                    break;
                }
                self.classes[first..next_end].fill(Some(TokenClass::Comment));
                join_end = next_end;
                next = next_end + 1;
            }
            if next >= self.bytes.len() {
                self.gap[esc..line_end].fill(true);
                return line_end;
            }
            self.gap[esc..join_end + 1].fill(true);
            line = next;
        }
    }

    fn continuation(&self, start: usize, end: usize) -> Option<usize> {
        let mut at = end;
        while at > start && matches!(self.bytes[at - 1], b' ' | b'\t' | b'\r') {
            at -= 1;
        }
        if at <= start {
            return None;
        }
        let esc = at - 1;
        (self.bytes[esc] == self.escape && (esc == start || self.bytes[esc - 1] != self.escape))
            .then_some(esc)
    }

    fn letters(&self, mut at: usize, end: usize) -> (String, usize) {
        let mut word = String::new();
        while at < end {
            if self.gap[at] {
                at += 1;
                continue;
            }
            if !self.bytes[at].is_ascii_alphabetic() {
                break;
            }
            word.push(char::from(self.bytes[at]));
            at += 1;
        }
        (word, at)
    }

    fn offsets(&self, start: usize, end: usize) -> Vec<usize> {
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        for at in start..end {
            if !self.gap[at] {
                out.push(at);
            }
        }
        out
    }

    fn joined(&self, start: usize, end: usize) -> String {
        let offsets = self.offsets(start, end);
        self.bytes_to_string(&offsets)
    }

    fn bytes_to_string(&self, offsets: &[usize]) -> String {
        let raw: Vec<u8> = offsets.iter().map(|&at| self.bytes[at]).collect();
        String::from_utf8_lossy(&raw).into_owned()
    }

    fn name_end(&self, start: usize, end: usize) -> usize {
        #[derive(Clone, Copy)]
        enum Kind {
            Digit,
            Ident,
        }
        let mut kind: Option<Kind> = None;
        let mut name_end = start;
        let mut at = start;
        while at < end {
            if self.gap[at] {
                at += 1;
                continue;
            }
            let b = self.bytes[at];
            let k = match kind {
                Some(k) => k,
                None => {
                    if b.is_ascii_digit() {
                        kind = Some(Kind::Digit);
                        Kind::Digit
                    } else if b.is_ascii_alphabetic() || b == b'_' {
                        kind = Some(Kind::Ident);
                        Kind::Ident
                    } else {
                        break;
                    }
                }
            };
            let ok = match k {
                Kind::Digit => b.is_ascii_digit(),
                Kind::Ident => b.is_ascii_alphanumeric() || b == b'_',
            };
            if !ok {
                break;
            }
            name_end = at + 1;
            at += 1;
        }
        name_end
    }

    fn paint(&mut self, cls: TokenClass, start: usize, end: usize) {
        for at in start..end {
            if !self.gap[at] {
                self.classes[at] = Some(cls);
            }
        }
    }

    fn instruction(&mut self, mut start: usize, end: usize) -> usize {
        let mut nested = false;
        loop {
            let (word, word_end) = self.letters(start, end);
            let name = word.to_ascii_uppercase();
            let mut at = word_end;
            let seen = self.seen;
            self.seen = true;
            if !is_instruction(&name)
                || (nested && is_not_trigger(&name))
                || (at < end && !self.blank(at))
            {
                if !seen {
                    self.shell.push(Range { start, end });
                }
                return end;
            }
            self.paint(TokenClass::Keyword, start, at);
            at = self.space(at, end);
            if is_flagged(&name) {
                at = self.flags(at, end);
            }
            match name.as_str() {
                "ONBUILD" => {
                    nested = true;
                    start = at;
                    continue;
                }
                "FROM" => {
                    self.from(start, at, end);
                    return end;
                }
                "RUN" => return self.run_cmd(at, end),
                "CMD" | "ENTRYPOINT" => {
                    self.command(at, end);
                    return end;
                }
                "HEALTHCHECK" => {
                    let (opt_word, opt_end) = self.letters(at, end);
                    let kw = opt_word.to_ascii_uppercase();
                    if kw == "CMD" || kw == "NONE" {
                        self.paint(TokenClass::Keyword, at, opt_end);
                        if kw == "CMD" {
                            let cmd_at = self.space(opt_end, end);
                            self.command(cmd_at, end);
                        }
                    }
                    return end;
                }
                "SHELL" => {
                    if let Some(arr) = self.exec(at, end) {
                        let cleaned: Vec<String> = arr
                            .iter()
                            .map(|js| {
                                let base = js
                                    .value
                                    .rsplit(['/', '\\'])
                                    .next()
                                    .unwrap_or(&js.value);
                                if base.len() >= 4
                                    && base[base.len() - 4..].eq_ignore_ascii_case(".exe")
                                {
                                    base[..base.len() - 4].to_owned()
                                } else {
                                    base.to_owned()
                                }
                            })
                            .collect();
                        let prog = cleaned.first().map(String::as_str);
                        let arg = cleaned.get(1).map(String::as_str);
                        let shell = if prog == Some("env") { arg } else { prog };
                        if let Some(sh) = shell
                            && !nested
                        {
                            self.posix = is_posix_shell_name(sh);
                        }
                    }
                    return end;
                }
                "ENV" | "LABEL" | "ARG" => {
                    self.pairs(start, at, end, &name, nested);
                    return end;
                }
                "ADD" | "COPY" | "VOLUME" => {
                    let is_exec = self.exec(at, end).is_some();
                    self.words(at, end, true, false);
                    return if is_exec || name == "VOLUME" {
                        end
                    } else {
                        self.files(at, end)
                    };
                }
                "EXPOSE" => {
                    for i in at..end {
                        if !self.gap[i] && self.bytes[i].is_ascii_digit() {
                            self.classes[i] = Some(TokenClass::Number);
                        }
                    }
                    self.words(at, end, true, false);
                    return end;
                }
                _ => {
                    self.words(at, end, name != "MAINTAINER", false);
                    return end;
                }
            }
        }
    }

    fn flags(&mut self, mut at: usize, end: usize) -> usize {
        while at + 2 <= end && self.text[at..end].starts_with("--") {
            let word = self.word(at, end);
            let equals = word.equals.unwrap_or(word.end);
            self.paint(TokenClass::Parameter, at, equals);
            if let Some(eq) = word.equals {
                self.classes[eq] = Some(TokenClass::Operator);
                self.words(eq + 1, word.end, true, false);
            }
            at = self.space(word.end, end);
        }
        at
    }

    fn word(&self, mut at: usize, end: usize) -> Word {
        let mut quote: Option<u8> = None;
        let mut equals: Option<usize> = None;
        while at < end {
            if self.gap[at] {
                at += 1;
                continue;
            }
            if quote.is_none() && self.blank(at) {
                break;
            }
            let b = self.bytes[at];
            if b == self.escape && quote != Some(b'\'') {
                at = next_char_boundary(self.text, at + 1).min(end);
                continue;
            }
            if Some(b) == quote {
                quote = None;
            } else if quote.is_none() && (b == b'"' || b == b'\'') {
                quote = Some(b);
            } else if quote.is_none() && b == b'=' && equals.is_none() {
                equals = Some(at);
            }
            at = next_char_boundary(self.text, at).min(end);
        }
        Word {
            end: at.min(end),
            equals,
        }
    }

    fn from(&mut self, start: usize, at: usize, end: usize) {
        let image = self.word(at, end);
        self.paint(TokenClass::TypeName, at, image.end);
        self.words(at, image.end, true, false);
        let mut next = self.space(image.end, end);
        let mut name: Option<String> = None;
        let mut name_offset: Option<usize> = None;
        let as_word = self.word(next, end);
        if self.joined(next, as_word.end).eq_ignore_ascii_case("as") {
            self.paint(TokenClass::Keyword, next, as_word.end);
            next = self.space(as_word.end, end);
            let stage = self.word(next, end);
            if stage.end > next {
                self.paint(TokenClass::FunctionName, next, stage.end);
                name = Some(self.joined(next, stage.end));
                name_offset = Some(next);
            }
        }
        self.close_stage();
        let base = self.joined(at, image.end);
        self.posix = self
            .stage_shells
            .get(&base.to_ascii_lowercase())
            .copied()
            .unwrap_or(true);
        let label = match &name {
            Some(n) => n.clone(),
            None => {
                let stripped = strip_sha256_digest(&base);
                if stripped.is_empty() {
                    "FROM".to_owned()
                } else {
                    stripped.to_owned()
                }
            }
        };
        self.stage = Some(Stage {
            start,
            end,
            label,
            name,
            name_offset,
            children: Vec::new(),
        });
    }

    fn close_stage(&mut self) {
        let Some(stage) = self.stage.take() else {
            return;
        };
        if let Some(ref name) = stage.name {
            self.stage_shells
                .insert(name.to_ascii_lowercase(), self.posix);
        }
        self.entries.push(TreeEntry {
            entry: LocatedEntry {
                kind: StructureKind::Class,
                label: stage.label,
                name: stage.name,
                name_offset: stage.name_offset,
                start_offset: stage.start,
                end_offset: stage.end,
                ast_kind: "stage".to_owned(),
                meta: None,
            },
            children: stage.children,
        });
    }

    fn pairs(&mut self, start: usize, mut at: usize, end: usize, instruction: &str, nested: bool) {
        at = self.space(at, end);
        while at < end {
            let word = self.word(at, end);
            let name_end = word.equals.unwrap_or(word.end);
            self.paint(TokenClass::PropertyName, at, name_end);
            let name = self.joined(at, name_end);
            if !nested && instruction != "LABEL" && is_c_ident(&name) {
                let entry = TreeEntry {
                    entry: LocatedEntry {
                        kind: StructureKind::Variable,
                        label: format!("{instruction} {name}"),
                        name: Some(name),
                        name_offset: Some(at),
                        start_offset: start,
                        end_offset: end,
                        ast_kind: instruction.to_owned(),
                        meta: None,
                    },
                    children: Vec::new(),
                };
                if let Some(ref mut st) = self.stage {
                    st.children.push(entry);
                } else {
                    self.entries.push(entry);
                }
            }
            if let Some(eq) = word.equals {
                self.classes[eq] = Some(TokenClass::Operator);
                self.words(eq + 1, word.end, true, false);
            } else if instruction != "ARG" {
                let rest_at = self.space(word.end, end);
                self.words(rest_at, end, true, false);
                return;
            }
            at = self.space(word.end, end);
        }
    }

    fn words(&mut self, start: usize, end: usize, expand: bool, heredoc: bool) {
        let esc = if heredoc { b'\\' } else { self.escape };
        let mut quote: Option<u8> = None;
        let mut open = 0usize;
        let mut at = start;
        while at < end {
            if self.gap[at] {
                at += 1;
                continue;
            }
            let b = self.bytes[at];
            if b == esc && quote != Some(b'\'') {
                let esc_end = if at + 1 < end {
                    next_char_boundary(self.text, at + 1).min(end)
                } else {
                    end
                };
                if quote.is_some() {
                    self.paint(TokenClass::String, at, esc_end);
                }
                at = esc_end;
                continue;
            }
            if Some(b) == quote {
                self.classes[at] = Some(TokenClass::String);
                quote = None;
                at += 1;
                continue;
            }
            if !heredoc && quote.is_none() && (b == b'"' || b == b'\'') {
                self.classes[at] = Some(TokenClass::String);
                quote = Some(b);
                at += 1;
                continue;
            }
            if expand && quote != Some(b'\'') && b == b'$' {
                let braced = at + 1 < end && self.bytes[at + 1] == b'{';
                let name_start = at + if braced { 2 } else { 1 };
                let name_end = self.name_end(name_start, end);
                if name_end == name_start {
                    if quote.is_some() {
                        self.classes[at] = Some(TokenClass::String);
                    }
                    at += 1;
                    continue;
                }
                self.classes[at] = Some(TokenClass::Punctuation);
                if braced {
                    self.classes[at + 1] = Some(TokenClass::Punctuation);
                    open += 1;
                }
                self.paint(TokenClass::PropertyName, name_start, name_end);
                let mut next_at = name_end;
                if braced
                    && let Some(m) = modifier_re().find(&self.text[name_end..end])
                {
                    let mod_end = name_end + m.end();
                    self.classes[name_end..mod_end].fill(Some(TokenClass::Operator));
                    next_at = mod_end;
                }
                at = next_at;
                continue;
            }
            if open > 0 && b == b'}' {
                self.classes[at] = Some(TokenClass::Punctuation);
                open -= 1;
                at += 1;
                continue;
            }
            let next = next_char_boundary(self.text, at).min(end);
            if quote.is_some() {
                self.classes[at..next].fill(Some(TokenClass::String));
            }
            at = next;
        }
    }

    fn exec(&mut self, at: usize, end: usize) -> Option<Vec<JsonString>> {
        if at >= end || self.bytes[at] != b'[' {
            return None;
        }
        let mut strings: Vec<JsonString> = Vec::new();
        let mut commas: Vec<usize> = Vec::new();
        let json_space = |mut i: usize| -> usize {
            while i < end
                && (self.gap[i] || matches!(self.bytes[i], b' ' | b'\t' | b'\r' | b'\n'))
            {
                i += 1;
            }
            i
        };
        let mut i = json_space(at + 1);
        while i < end && self.bytes[i] != b']' {
            if !strings.is_empty() {
                if self.bytes[i] != b',' {
                    return None;
                }
                commas.push(i);
                i = json_space(i + 1);
            }
            if i >= end || self.bytes[i] != b'"' {
                return None;
            }
            let mut close = i + 1;
            while close < end && (self.gap[close] || self.bytes[close] != b'"') {
                if !self.gap[close] && self.bytes[close] == b'\\' {
                    close = if close + 1 < end {
                        next_char_boundary(self.text, close + 1).min(end)
                    } else {
                        end
                    };
                } else {
                    close = next_char_boundary(self.text, close).min(end);
                }
            }
            if close >= end {
                return None;
            }
            let literal = self.joined(i, close + 1);
            let value: String = serde_json::from_str(&literal).ok()?;
            strings.push(JsonString {
                start: i,
                end: close + 1,
                value,
            });
            i = json_space(close + 1);
        }
        if i >= end || json_space(i + 1) < end {
            return None;
        }
        self.classes[at] = Some(TokenClass::Bracket);
        self.classes[i] = Some(TokenClass::Bracket);
        for comma in commas {
            self.classes[comma] = Some(TokenClass::Punctuation);
        }
        for s in &strings {
            self.paint(TokenClass::String, s.start, s.end);
        }
        Some(strings)
    }

    fn command(&mut self, at: usize, end: usize) {
        if self.exec(at, end).is_some() || !self.posix {
            return;
        }
        self.shell.push(Range { start: at, end });
    }

    fn run_cmd(&mut self, at: usize, end: usize) -> usize {
        if self.exec(at, end).is_some() {
            return end;
        }
        let markers = self.markers(at, end);
        let bodies = self.bodies(&markers, end);
        let last = last_end(&bodies, end);
        if markers.len() != 1
            || markers[0].start != at
            || self.space(markers[0].word.end, end) < end
        {
            if self.posix {
                self.shell.push(Range {
                    start: at,
                    end: last,
                });
            } else {
                self.heredocs(&markers, &bodies, false);
            }
            return last;
        }
        let only = &markers[0];
        self.heredocs(&markers, &[], false);
        let Some(body) = bodies.first() else {
            return last;
        };
        let content = &self.text[body.start..body.end];
        let owned_stripped: String;
        let script: &str = if only.strips_tabs {
            owned_stripped = content
                .split('\n')
                .map(|l| l.trim_start_matches('\t'))
                .collect::<Vec<_>>()
                .join("\n");
            &owned_stripped
        } else {
            content
        };
        let is_shell = if script.starts_with("#!") {
            script_shebang_is_shell(script)
        } else {
            self.posix
        };
        if is_shell {
            self.shell.push(Range {
                start: body.start,
                end: body.end,
            });
        } else {
            self.classes[body.start..body.end].fill(Some(TokenClass::String));
        }
        if let Some(term) = body.terminator {
            self.classes[term.start..term.end].fill(Some(TokenClass::String));
        }
        last
    }

    fn files(&mut self, at: usize, end: usize) -> usize {
        let markers = self.markers(at, end);
        let bodies = self.bodies(&markers, end);
        self.heredocs(&markers, &bodies, true);
        last_end(&bodies, end)
    }

    fn heredocs(&mut self, markers: &[Marker], bodies: &[Body], expand: bool) {
        for m in markers {
            self.paint(TokenClass::Operator, m.operator.start, m.operator.end);
            self.paint(TokenClass::String, m.word.start, m.word.end);
        }
        for (index, body) in bodies.iter().enumerate() {
            let fill_end = body.terminator.map_or(body.end, |t| t.end);
            self.classes[body.start..fill_end].fill(Some(TokenClass::String));
            if expand && !markers[index].quoted {
                self.words(body.start, body.end, true, true);
            }
        }
    }

    fn markers(&self, mut at: usize, end: usize) -> Vec<Marker> {
        let mut out = Vec::new();
        at = self.space(at, end);
        while at < end {
            let mut word_end = self.word(at, end).end;
            let first_joined = self.joined(at, word_end);
            if let Some(prefix) = first_joined.strip_suffix("<<")
                && prefix.bytes().all(|b| b.is_ascii_digit())
            {
                let next = self.space(word_end, end);
                if next < end {
                    word_end = self.word(next, end).end;
                }
            }
            let offsets = self.offsets(at, word_end);
            let joined = self.bytes_to_string(&offsets);
            if let Some(caps) = heredoc_re().captures(&joined) {
                let raw_delim = caps.get(4).unwrap().as_str();
                if !raw_delim.is_empty() {
                    let digits = caps.get(1).unwrap().as_str();
                    let op = caps.get(2).unwrap().as_str();
                    let blanks = caps.get(3).unwrap().as_str();
                    let word_start = offsets[digits.len() + op.len() + blanks.len()];
                    let (delimiter, quoted) = unquote_heredoc_delim(raw_delim);
                    out.push(Marker {
                        start: at,
                        operator: Range {
                            start: offsets[digits.len()],
                            end: word_start,
                        },
                        word: Range {
                            start: word_start,
                            end: word_end,
                        },
                        delimiter,
                        quoted,
                        strips_tabs: op == "<<-",
                    });
                }
            }
            at = self.space(word_end, end);
        }
        out
    }

    fn bodies(&self, markers: &[Marker], end: usize) -> Vec<Body> {
        let mut bodies = Vec::new();
        let mut line = end + 1;
        for m in markers {
            if line >= self.bytes.len() {
                break;
            }
            let start = line;
            let mut terminator: Option<Range> = None;
            while line < self.bytes.len() {
                let line_end = self.line_end(line);
                let mut content = &self.text[line..line_end];
                content = content.strip_suffix('\r').unwrap_or(content);
                if m.strips_tabs {
                    content = content.trim_start_matches('\t');
                }
                if content == m.delimiter {
                    terminator = Some(Range {
                        start: line,
                        end: line_end,
                    });
                    line = line_end + 1;
                    break;
                }
                line = line_end + 1;
            }
            bodies.push(Body {
                start,
                end: terminator.map_or(self.bytes.len(), |t| t.start),
                terminator,
            });
        }
        bodies
    }

    fn color_shell(&mut self) {
        let Some(shell_lang) = lookup_language_by_name("shell") else {
            return;
        };
        for r in &self.shell {
            let offsets = self.offsets(r.start, r.end);
            if offsets.is_empty() {
                continue;
            }
            let joined = self.bytes_to_string(&offsets);
            let lines = shell_lang.highlight_lines(&joined, None, false);
            let shell_classes = classes_from_lines(&lines);
            for (idx, &src_off) in offsets.iter().enumerate() {
                if let Some(Some(cls)) = shell_classes.get(idx) {
                    self.classes[src_off] = Some(*cls);
                }
            }
        }
    }
}

fn strip_sha256_digest(base: &str) -> &str {
    if let Some((prefix, digest)) = base.rsplit_once("@sha256:")
        && !digest.is_empty()
        && digest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        prefix
    } else {
        base
    }
}

fn is_c_ident(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn unquote_heredoc_delim(raw: &str) -> (String, bool) {
    let mut delim = String::with_capacity(raw.len());
    let mut quoted = false;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(esc) = chars.next() {
                delim.push(esc);
            }
        } else if c == '"' || c == '\'' {
            quoted = true;
        } else {
            delim.push(c);
        }
    }
    (delim, quoted)
}

fn last_end(bodies: &[Body], end: usize) -> usize {
    match bodies.last() {
        None => end,
        Some(b) => b.terminator.map_or(b.end, |t| t.end),
    }
}

pub fn dockerfile_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::run(text).0)
}

pub fn dockerfile_document(text: &str) -> Document {
    let (classes, entries) = Scanner::run(text);
    scanned_document(text, &classes, &entries)
}

pub struct DockerfileLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[".dockerfile", ".containerfile"],
    filenames: &["Dockerfile", "dockerfile", "Containerfile", "containerfile"],
    filename_patterns: &[
        concat!(
            r"(?i)^(?:Dockerfile|Containerfile)",
            r"(?:\..{1,7}",
            r"|\..*(?:[^e].{7}|e[^r].{6}|er[^i].{5}|eri[^g].{4}|erig[^n].{3}|erign[^o].{2}|erigno[^r].|erignor[^e])",
            r"|(?:\.|\..*[^kn]|\..{0,2}k|\.(?:[^d].{2}|d[^o].|do[^c])k|\..*(?:[^.].{3}|\.[^d].{2}|\.d[^o].|\.do[^c])k",
            r"|\..{0,5}n|\.(?:[^c].{5}|c[^o].{4}|co[^n].{3}|con[^t].{2}|cont[^a].|conta[^i])n",
            r"|\..*(?:[^.].{6}|\.[^c].{5}|\.c[^o].{4}|\.co[^n].{3}|\.con[^t].{2}|\.cont[^a].|\.conta[^i])n)erignore)$",
        ),
    ],
    aliases: &["docker", "containerfile"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for DockerfileLanguage {
    fn id(&self) -> &str {
        "dockerfile"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &META
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        dockerfile_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        dockerfile_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, dockerfile_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn dockerfile_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(DockerfileLanguage)).clone()
}
