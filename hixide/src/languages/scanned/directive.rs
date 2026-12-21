use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::evidence::first_content_line_offset;
use crate::languages::scanned::common::{
    ArenaEntry, build_tree_entries, next_char_boundary, prev_char_boundary,
};
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{
    Highlighter, HunkStructureContext, InterpreterRule, Language, LanguageMetadata,
    SharedExtension, WordMatcher,
};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[a-z_][A-Za-z0-9_]*(?: [a-z_][A-Za-z0-9_]*)*:").unwrap())
}

fn match_key_colon(text: &str, at: usize) -> Option<usize> {
    let m = key_re().find(&text[at..])?;
    let colon_end = at + m.end();
    if colon_end >= text.len()
        || text[colon_end..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
    {
        Some(colon_end)
    } else {
        None
    }
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"\A(?:[$%]\{[^}\s;>]*\}?|[^\s;,{}()\[\]"'])(?:[$%]\{[^}\s;>]*\}?|[^\s;,{}()\[\]])*"#,
        )
        .unwrap()
    })
}

fn tag_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"\A(?:[$%]\{[^}\s;>]*\}?|[^\s;,{}()\[\]"'>])(?:[$%]\{[^}\s;>]*\}?|[^\s;,{}()\[\]>])*"#,
        )
        .unwrap()
    })
}

fn variable_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[$%]\{[^}\s;>]*\}?|\$[A-Za-z0-9_]+").unwrap())
}

fn number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A[+-]?\d+(?:\.\d+)?(?:[kKmMgGtT]i?[bB]?|[smhdwy]|ms|us|%)?\z").unwrap()
    })
}

fn is_boolean(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "on" | "off" | "yes" | "no" | "true" | "false"
    )
}

fn section_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"\A</?[^\s>]*(?:"(?:[^"\\\n]|\\.)*"?|'(?:[^'\\\n]|\\.)*'?|[^>"'\n])*>?"#)
            .unwrap()
    })
}

fn list_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"\A(?:(?:[^;{}#"',\n]|"[^"\n]*"|'[^'\n]*')*,(?:[^;{}#"'\n]|"[^"\n]*"|'[^'\n]*')*(?:[}#\n]|\z)|[^\S\n]*(?:[^\s;{}#"']|"[^"\n]*"|'[^'\n]*')(?:[^;{}#"'\n]|"[^"\n]*"|'[^'\n]*')*\})"#,
        )
        .unwrap()
    })
}

fn line_end_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[^\S\n]*(?:\n|\z)").unwrap())
}

fn ends_with_semicolon_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r";[^\S\n]*(?:\}[^\S\n]*)*\z").unwrap())
}

fn is_word_break(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | ',' | '{' | '}' | '(' | ')' | '[' | ']')
}

fn code_before_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut prev_char: Option<char> = None;
    while i < bytes.len() {
        let ch = line[i..].chars().next().unwrap_or('\0');
        if ch == '"' || ch == '\'' {
            if prev_char.is_none_or(is_word_break) {
                let q = bytes[i];
                i += 1;
                let mut last_ch = ch;
                while i < bytes.len() {
                    let c = line[i..].chars().next().unwrap_or('\0');
                    if bytes[i] == q {
                        last_ch = c;
                        i += 1;
                        break;
                    }
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        let next_i = next_char_boundary(line, i + 1);
                        last_ch = line[i + 1..next_i].chars().next().unwrap_or('\\');
                        i = next_i;
                    } else {
                        last_ch = c;
                        i += c.len_utf8();
                    }
                }
                prev_char = Some(last_ch);
            } else {
                prev_char = Some(ch);
                i += 1;
            }
        } else if ch == '#' {
            if prev_char.is_none_or(|p| p.is_whitespace() || matches!(p, ';' | '{' | '}')) {
                return &line[..i];
            }
            prev_char = Some('#');
            i += 1;
        } else {
            prev_char = Some(ch);
            i += ch.len_utf8();
        }
    }
    line
}

fn ends_statements_with_semicolons(text: &str) -> bool {
    let mut semicolons = 0usize;
    let mut others = 0usize;
    for line in text.split('\n') {
        let statement = code_before_comment(line).trim();
        if statement.is_empty() {
            continue;
        }
        if ends_with_semicolon_re().is_match(statement) {
            semicolons += 1;
        } else if !(statement.starts_with('}')
            || statement.starts_with('<')
            || statement.ends_with('{')
            || statement.ends_with('}'))
        {
            others += 1;
        }
    }
    semicolons > 0 && semicolons >= others
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

struct OpenItem {
    id: usize,
    closer: String,
}

struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    classes: Vec<Option<TokenClass>>,
    arena: Vec<ArenaEntry>,
    roots: Vec<usize>,
    semicolons: bool,
    open: Vec<OpenItem>,
    open_counts: HashMap<String, usize>,
    netdata_entry: Option<usize>,
    last_end: usize,
    statement: Option<usize>,
    indent: usize,
    continued: bool,
    quote: Option<u8>,
    previous: Option<usize>,
    lists: usize,
    line_first: usize,
    in_tag: bool,
}

impl<'a> Scanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let semicolons = ends_statements_with_semicolons(text);
        let mut s = Self {
            text,
            bytes: text.as_bytes(),
            classes: vec![None; text.len()],
            arena: Vec::new(),
            roots: Vec::new(),
            semicolons,
            open: Vec::new(),
            open_counts: HashMap::new(),
            netdata_entry: None,
            last_end: 0,
            statement: None,
            indent: 0,
            continued: false,
            quote: None,
            previous: None,
            lists: 0,
            line_first: 0,
            in_tag: false,
        };
        let mut start = 0usize;
        loop {
            let feed = s.bytes[start..].iter().position(|&b| b == b'\n');
            let next = feed.map_or(s.bytes.len(), |rel| start + rel);
            let line_end = if feed.is_some() && next > start && s.bytes[next - 1] == b'\r' {
                next - 1
            } else {
                next
            };
            s.line(start, line_end);
            if feed.is_none() {
                break;
            }
            start = next + 1;
        }
        for item in &s.open {
            s.arena[item.id].entry.end_offset = s.last_end;
        }
        if let Some(eid) = s.netdata_entry {
            s.arena[eid].entry.end_offset = s.last_end;
        }
        let entries = build_tree_entries(&s.arena, &s.roots);
        (s.classes, entries)
    }

    fn mark(&mut self, cls: TokenClass, from: usize, to: usize) {
        self.classes[from..to].fill(Some(cls));
    }

    fn line(&mut self, start: usize, end: usize) {
        let mut at = start;
        if let Some(q) = self.quote {
            at = self.string(q, at, end);
        } else {
            while at < end && (self.bytes[at] == b' ' || self.bytes[at] == b'\t') {
                at += 1;
            }
            if at == end {
                self.continued = false;
                return;
            }
            if self.bytes[at] == b'#' && !self.continued {
                self.mark(TokenClass::Comment, at, end);
                return;
            }
            self.line_first = at;
            let indent = at - start;
            let continues = self.continued
                || self.lists > 0
                || (self.semicolons
                    && indent > self.indent
                    && self.bytes[at] != b'<'
                    && match_key_colon(self.text, at).is_none());
            if self.statement.is_some() && !continues {
                self.previous = self.statement.take();
            }
            if self.statement.is_none() {
                self.indent = indent;
            }
        }
        while at < end {
            at = self.token(at, end);
        }
        self.continued = end > start
            && self.bytes[end - 1] == b'\\'
            && self.classes[end - 1] != Some(TokenClass::Comment);
        self.last_end = end;
    }

    fn token(&mut self, at: usize, end: usize) -> usize {
        let ch = self.text[at..end].chars().next().unwrap_or('\0');
        if ch.is_whitespace() {
            return at + ch.len_utf8();
        }
        let previous = self.previous.take();
        let b = self.bytes[at];
        if b == b'#' && self.semicolons {
            let before_ok = if at == self.line_first {
                true
            } else {
                let prev_idx = prev_char_boundary(self.text, at);
                self.text[prev_idx..at]
                    .chars()
                    .next()
                    .is_some_and(|p| p.is_whitespace() || matches!(p, ';' | '{' | '}'))
            };
            if before_ok {
                self.mark(TokenClass::Comment, at, end);
                return end;
            }
        }
        if b == b';' && self.semicolons && !self.in_tag {
            self.classes[at] = Some(TokenClass::Punctuation);
            self.statement = None;
            return at + 1;
        }
        if b == b'{' || b == b'}' {
            self.classes[at] = Some(TokenClass::Bracket);
            let delimits = !self.in_tag
                && (self.semicolons
                    || if b == b'{' {
                        line_end_re().is_match(&self.text[at + 1..])
                    } else {
                        at == self.line_first
                    });
            if b == b'{' && !self.in_tag && self.follows_equals(at) {
                self.lists += 1;
                self.statement.get_or_insert(at);
            } else if b == b'}' && !self.in_tag && self.lists > 0 {
                self.lists -= 1;
            } else if !delimits {
                self.statement.get_or_insert(at);
            } else if b == b'{' && list_re().is_match(&self.text[at + 1..]) {
                self.lists += 1;
            } else if b == b'{' {
                self.open_block(at, previous);
            } else {
                self.statement = None;
                self.close("{", at + 1);
            }
            return at + 1;
        }
        if matches!(b, b'(' | b')' | b'[' | b']' | b',' | b';') {
            self.classes[at] = Some(match b {
                b',' => TokenClass::Punctuation,
                b';' => TokenClass::Plain,
                _ => TokenClass::Bracket,
            });
            self.statement.get_or_insert(at);
            return at + 1;
        }
        let first = self.statement.is_none();
        self.statement.get_or_insert(at);
        if first && b == b'<' && !self.in_tag {
            return self.section(at, end);
        }
        if first
            && !self.in_tag
            && let Some(colon) = match_key_colon(self.text, at)
        {
            return self.key(at, colon, end);
        }
        if b == b'"' || b == b'\'' {
            return self.string(b, at + 1, end);
        }
        let pat = if self.in_tag {
            tag_word_re()
        } else {
            word_re()
        };
        let matched_len = pat
            .find(&self.text[at..end])
            .map_or_else(|| ch.len_utf8(), |m| m.end());
        let stop = (at + matched_len).min(end);
        let word = &self.text[at..stop];
        let cls = if first && !self.in_tag {
            TokenClass::Keyword
        } else if number_re().is_match(word) {
            TokenClass::Number
        } else if is_boolean(word) {
            TokenClass::Boolean
        } else {
            TokenClass::Plain
        };
        self.mark(cls, at, stop);
        self.variables(at, stop);
        stop
    }

    fn follows_equals(&self, at: usize) -> bool {
        let mut before = at;
        while before > 0 && matches!(self.bytes[before - 1], b' ' | b'\t') {
            before -= 1;
        }
        before > 0 && self.bytes[before - 1] == b'='
    }

    fn string(&mut self, quote: u8, at: usize, end: usize) -> usize {
        let mut pos = at;
        while pos < end && self.bytes[pos] != quote && self.bytes[pos] != b'\n' {
            if self.bytes[pos] == b'\\' && pos + 1 < end && self.bytes[pos + 1] != b'\n' {
                pos = next_char_boundary(self.text, pos + 1).min(end);
            } else {
                pos = next_char_boundary(self.text, pos).min(end);
            }
        }
        let closed = pos < end && self.bytes[pos] == quote;
        let stop = if closed { pos + 1 } else { end };
        let start = if self.quote.is_none() { at - 1 } else { at };
        self.mark(TokenClass::String, start, stop);
        self.variables(start, stop);
        self.quote = if closed || !self.semicolons || self.in_tag {
            None
        } else {
            Some(quote)
        };
        stop
    }

    fn variables(&mut self, from: usize, to: usize) {
        for m in variable_re().find_iter(&self.text[from..to]) {
            self.mark(TokenClass::PropertyName, from + m.start(), from + m.end());
        }
    }

    fn key(&mut self, at: usize, colon: usize, end: usize) -> usize {
        self.mark(TokenClass::Keyword, at, colon - 1);
        self.classes[colon - 1] = Some(TokenClass::Punctuation);
        let key = &self.text[at..colon - 1];
        if !matches!(key, "alarm" | "template") || !self.open.is_empty() {
            return colon;
        }
        let raw_rest = &self.text[colon..end];
        let trimmed = raw_rest.trim();
        if let Some(eid) = self.netdata_entry {
            self.arena[eid].entry.end_offset = self.last_end;
        }
        let (label, name, name_offset) = if trimmed.is_empty() {
            (format!("{key}:"), None, None)
        } else {
            let rel = raw_rest.find(trimmed).unwrap_or(0);
            (
                format!("{key}: {trimmed}"),
                Some(trimmed.to_owned()),
                Some(colon + rel),
            )
        };
        let id = self.arena.len();
        self.arena.push(ArenaEntry {
            entry: LocatedEntry {
                kind: StructureKind::Object,
                label,
                name,
                name_offset,
                start_offset: at,
                end_offset: end,
                ast_kind: key.to_owned(),
                meta: None,
            },
            children: Vec::new(),
        });
        self.roots.push(id);
        self.netdata_entry = Some(id);
        colon
    }

    fn section(&mut self, at: usize, end: usize) -> usize {
        let stop = section_re()
            .find(&self.text[at..end])
            .map_or(end, |m| at + m.end());
        let closing = self.bytes.get(at + 1) == Some(&b'/');
        let name_start = at + if closing { 2 } else { 1 };
        let mut args_start = name_start;
        while args_start < stop {
            let ch = self.text[args_start..stop].chars().next().unwrap_or('>');
            if ch.is_whitespace() || ch == '/' || ch == '>' {
                break;
            }
            args_start += ch.len_utf8();
        }
        let tag = self.text[name_start..args_start].to_ascii_lowercase();
        let args_end = stop - usize::from(stop > at && self.bytes[stop - 1] == b'>');
        self.mark(TokenClass::Punctuation, at, stop);
        self.mark(TokenClass::TypeName, name_start, args_start);
        self.in_tag = true;
        let mut next = args_start;
        while next < args_end {
            next = self.token(next, args_end);
        }
        self.in_tag = false;
        self.statement = None;
        if closing {
            self.close(&tag, stop);
            return stop;
        }
        let arg_name = self.text[args_start..args_end].trim();
        let id = self.add_entry(LocatedEntry {
            kind: StructureKind::Object,
            label: collapse_ws(&self.text[at..stop]),
            name: (!arg_name.is_empty()).then(|| arg_name.to_owned()),
            name_offset: None,
            start_offset: at,
            end_offset: stop,
            ast_kind: "section".to_owned(),
            meta: None,
        });
        self.push_open(id, tag);
        stop
    }

    fn open_block(&mut self, at: usize, previous: Option<usize>) {
        static STRIP_BRACKETS: OnceLock<Regex> = OnceLock::new();
        let strip_re =
            STRIP_BRACKETS.get_or_init(|| Regex::new(r"\[[^\[\]]*\]|\([^()]*\)").unwrap());

        let start = self.statement.or(previous).unwrap_or(at);
        let stmt = &self.text[start..at];
        let words: Vec<&str> = stmt.split_whitespace().collect();
        let stripped = strip_re.replace_all(stmt, " ");
        let names: Vec<&str> = stripped.split_whitespace().collect();
        self.statement = None;
        let label = if words.is_empty() {
            "{".to_owned()
        } else {
            words.join(" ")
        };
        let name = (names.len() > 1).then(|| (*names.last().unwrap()).to_owned());
        let id = self.add_entry(LocatedEntry {
            kind: StructureKind::Object,
            label,
            name,
            name_offset: None,
            start_offset: start,
            end_offset: at + 1,
            ast_kind: "block".to_owned(),
            meta: None,
        });
        self.push_open(id, "{".to_owned());
    }

    fn add_entry(&mut self, entry: LocatedEntry) -> usize {
        let id = self.arena.len();
        self.arena.push(ArenaEntry {
            entry,
            children: Vec::new(),
        });
        if let Some(parent_id) = self.open.last().map(|o| o.id).or(self.netdata_entry) {
            self.arena[parent_id].children.push(id);
        } else {
            self.roots.push(id);
        }
        id
    }

    fn push_open(&mut self, id: usize, closer: String) {
        *self.open_counts.entry(closer.clone()).or_insert(0) += 1;
        self.open.push(OpenItem { id, closer });
    }

    fn close(&mut self, closer: &str, end: usize) {
        if self.open_counts.get(closer).copied().unwrap_or(0) == 0 {
            return;
        }
        while let Some(item) = self.open.pop() {
            if let Some(cnt) = self.open_counts.get_mut(&item.closer) {
                *cnt = cnt.saturating_sub(1);
            }
            self.arena[item.id].entry.end_offset = end;
            if item.closer == closer {
                return;
            }
        }
    }
}

pub fn directive_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::run(text).0)
}

pub fn directive_document(text: &str) -> Document {
    let (classes, entries) = Scanner::run(text);
    scanned_document(text, &classes, &entries)
}

fn is_directive_conf(text: &str) -> bool {
    if text.starts_with("#!") {
        return false;
    }
    static BRANCH_RE: OnceLock<Regex> = OnceLock::new();
    static ASSIGN_HEAD_RE: OnceLock<Regex> = OnceLock::new();
    let branch_re = BRANCH_RE.get_or_init(|| {
        Regex::new(
            r"\A(?:(?:alarm|template)[^\S\n]*:|<(?i:(?:Directory|Files|Location|VirtualHost|IfModule|IfDefine|IfVersion|IfFile|IfDirective|IfSection|If|ElseIf|Else|Proxy|Macro|Limit|LimitExcept|RequireAll|RequireAny|RequireNone)(?:Match)?)\b|[ugm]!?[^\S\n]+[^\s#=])",
        )
        .unwrap()
    });
    let assign_head_re = ASSIGN_HEAD_RE.get_or_init(|| Regex::new(r"\A[^\s=]*[^\S\n]*=").unwrap());

    let Some(line_start) = first_content_line_offset(text, "#;") else {
        return false;
    };
    let mut first = line_start;
    while first < text.len() {
        let ch = text[first..].chars().next().unwrap_or('\n');
        if ch != '\n' && ch.is_whitespace() {
            first += ch.len_utf8();
        } else {
            break;
        }
    }
    let rest = &text[first..];
    if branch_re.is_match(rest) {
        return true;
    }
    if !rest.as_bytes().first().is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_') {
        return false;
    }
    if assign_head_re.is_match(rest) {
        return false;
    }
    // Reject `[^\s;]*:\s` at `rest`.
    let mut p = 0usize;
    while p < rest.len() {
        let ch = rest[p..].chars().next().unwrap_or(' ');
        if ch.is_whitespace() || ch == ';' {
            break;
        }
        p += ch.len_utf8();
    }
    if p > 0
        && rest.as_bytes()[p - 1] == b':'
        && rest[p..].chars().next().is_some_and(char::is_whitespace)
    {
        return false;
    }
    // Check `[A-Za-z_][^\n#]*?(?:;|(?<![$%])\{)`.
    let bytes = rest.as_bytes();
    for i in 1..bytes.len() {
        match bytes[i] {
            b'\n' | b'#' => return false,
            b';' => return true,
            b'{' if !matches!(bytes[i - 1], b'$' | b'%') => return true,
            _ => {}
        }
    }
    false
}

pub struct DirectiveLanguage;

static INTERPRETERS: [InterpreterRule; 1] = [InterpreterRule(&[WordMatcher::Exact("nft")])];

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[".nft"],
    filenames: &[".htaccess", "nftables.conf"],
    filename_patterns: &[r"(?i)^(?:nginx|httpd|apache2?)(?:[-_.][A-Za-z0-9_.-]*)?\.conf$"],
    aliases: &[
        "nginx",
        "apache",
        "apacheconf",
        "nftables",
        "nft",
        "netdata",
        "sysusers",
    ],
    interpreters: &INTERPRETERS,
    signatures: &[],
    shared_extensions: &[SharedExtension {
        extension: ".conf",
        content: is_directive_conf,
    }],
};

impl Language for DirectiveLanguage {
    fn id(&self) -> &str {
        "directive"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &META
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        directive_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        directive_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, directive_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn directive_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(DirectiveLanguage)).clone()
}
