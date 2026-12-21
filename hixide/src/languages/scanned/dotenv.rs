use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::evidence::first_content_line_offset;
use crate::languages::scanned::common::{next_char_boundary, prev_char_boundary};
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, SharedExtension,
};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    classes: Vec<Option<TokenClass>>,
    entries: Vec<TreeEntry>,
    at: usize,
}

impl<'a> Scanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let mut s = Self {
            text,
            bytes: text.as_bytes(),
            classes: vec![None; text.len()],
            entries: Vec::new(),
            at: 0,
        };
        while s.skip_space() < s.bytes.len() {
            s.line();
        }
        (s.classes, s.entries)
    }

    fn skip_space(&mut self) -> usize {
        while self.at < self.bytes.len() {
            let ch = self.text[self.at..].chars().next().unwrap_or('\n');
            if ch != '\n' && ch.is_whitespace() {
                self.at += ch.len_utf8();
            } else {
                break;
            }
        }
        self.at
    }

    fn try_export(&mut self) {
        if !self.text[self.at..].starts_with("export") {
            return;
        }
        let mut pos = self.at + "export".len();
        let ws_start = pos;
        while pos < self.bytes.len() {
            let ch = self.text[pos..].chars().next().unwrap_or('\n');
            if ch != '\n' && ch.is_whitespace() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        if pos == ws_start {
            return;
        }
        if let Some(next_ch) = self.text[pos..].chars().next()
            && !next_ch.is_whitespace()
            && next_ch != '#'
            && next_ch != '='
        {
            self.classes[self.at..pos].fill(Some(TokenClass::StorageKeyword));
            self.at = pos;
        }
    }

    fn mark_name(&mut self) {
        let start = self.at;
        while self.at < self.bytes.len() {
            let ch = self.text[self.at..].chars().next().unwrap_or(' ');
            if ch.is_whitespace() || ch == '=' {
                break;
            }
            self.at += ch.len_utf8();
        }
        self.classes[start..self.at].fill(Some(TokenClass::PropertyName));
    }

    fn mark_ref_name(&mut self) -> bool {
        let start = self.at;
        if self
            .bytes
            .get(self.at)
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        {
            self.at += 1;
            while self
                .bytes
                .get(self.at)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                self.at += 1;
            }
            self.classes[start..self.at].fill(Some(TokenClass::PropertyName));
            true
        } else {
            false
        }
    }

    fn mark_ref_operator(&mut self) {
        let start = self.at;
        let has_colon = self.bytes.get(self.at) == Some(&b':');
        let op_pos = self.at + usize::from(has_colon);
        if self
            .bytes
            .get(op_pos)
            .is_some_and(|b| matches!(*b, b'-' | b'+' | b'?' | b'='))
        {
            self.at = op_pos + 1;
            self.classes[start..self.at].fill(Some(TokenClass::Operator));
        }
    }

    fn line(&mut self) {
        let start = self.at;
        if self.bytes[start] == b'\n' {
            self.at += 1;
            return;
        }
        if self.bytes[start] == b'#' {
            self.comment();
            return;
        }
        self.try_export();
        let name_offset = self.at;
        self.mark_name();
        let name = self.text[name_offset..self.at].to_owned();
        self.skip_space();
        if self.bytes.get(self.at) != Some(&b'=') {
            self.rest();
            return;
        }
        self.classes[self.at] = Some(TokenClass::Operator);
        self.at += 1;
        self.skip_space();
        match self.bytes.get(self.at).copied() {
            Some(q @ (b'"' | b'\'')) => self.quoted(q),
            _ => self.unquoted(),
        }
        if !name.is_empty() {
            self.entries.push(TreeEntry {
                entry: LocatedEntry {
                    kind: StructureKind::Variable,
                    label: name.clone(),
                    name: Some(name),
                    name_offset: Some(name_offset),
                    start_offset: start,
                    end_offset: self.at,
                    ast_kind: "assignment".to_owned(),
                    meta: None,
                },
                children: Vec::new(),
            });
        }
        self.rest();
    }

    fn quoted(&mut self, quote: u8) {
        let start = self.at;
        let double = quote == b'"';
        self.classes[self.at] = Some(TokenClass::String);
        self.at += 1;
        while self.at < self.bytes.len() {
            let b = self.bytes[self.at];
            if b == quote {
                self.classes[self.at] = Some(TokenClass::String);
                self.at += 1;
                return;
            }
            if double && b == b'$' && self.reference(true) {
                continue;
            }
            let next = if double && b == b'\\' && self.at + 1 < self.bytes.len() {
                next_char_boundary(self.text, self.at + 1)
            } else {
                next_char_boundary(self.text, self.at)
            };
            self.classes[self.at..next].fill(Some(TokenClass::String));
            self.at = next;
        }
        self.classes[start..].fill(None);
        self.at = start;
        self.unquoted();
    }

    fn unquoted(&mut self) {
        let start = self.at;
        while self.at < self.bytes.len() && self.bytes[self.at] != b'\n' {
            if self.starts_comment() {
                break;
            }
            if self.bytes[self.at] == b'$' && self.reference(false) {
                continue;
            }
            let next = next_char_boundary(self.text, self.at);
            self.classes[self.at..next].fill(Some(TokenClass::String));
            self.at = next;
        }
        while start < self.at {
            let prev = prev_char_boundary(self.text, self.at);
            let ch = self.text[prev..self.at].chars().next().unwrap_or('x');
            if ch.is_whitespace() {
                self.classes[prev..self.at].fill(None);
                self.at = prev;
            } else {
                break;
            }
        }
    }

    fn reference(&mut self, quoted: bool) -> bool {
        let mut depth = 0usize;
        loop {
            let start = self.at;
            if self.bytes.get(start) == Some(&b'$') && self.bytes.get(start + 1) == Some(&b'$') {
                self.at = start + 2;
                self.classes[start..self.at].fill(Some(TokenClass::String));
            } else if self.bytes.get(start) == Some(&b'$')
                && self.bytes.get(start + 1) == Some(&b'{')
            {
                self.at = start + 2;
                self.classes[start..self.at].fill(Some(TokenClass::Punctuation));
                self.mark_ref_name();
                self.mark_ref_operator();
                depth += 1;
            } else if self.bytes.get(start) == Some(&b'$') {
                self.at = start + 1;
                if self.mark_ref_name() {
                    self.classes[start] = Some(TokenClass::Punctuation);
                } else if depth == 0 {
                    self.at = start;
                    return false;
                } else {
                    self.classes[start] = Some(TokenClass::String);
                }
            } else if depth == 0 {
                self.at = start;
                return false;
            } else {
                let closes = self.bytes[start] == b'}';
                let escape = quoted
                    && self.bytes[start] == b'\\'
                    && start + 1 < self.bytes.len()
                    && self.bytes[start + 1] != b'\n';
                let next = if escape {
                    next_char_boundary(self.text, start + 1)
                } else {
                    next_char_boundary(self.text, start)
                };
                let cls = if closes {
                    TokenClass::Punctuation
                } else {
                    TokenClass::String
                };
                self.classes[start..next].fill(Some(cls));
                self.at = next;
                if closes {
                    depth -= 1;
                }
            }

            let cont = depth > 0
                && self.at < self.bytes.len()
                && self.bytes[self.at] != b'\n'
                && if quoted {
                    self.bytes[self.at] != b'"'
                } else {
                    !self.starts_comment()
                };
            if !cont {
                break;
            }
        }
        true
    }

    fn rest(&mut self) {
        while self.skip_space() < self.bytes.len() && self.bytes[self.at] != b'\n' {
            if self.starts_comment() {
                self.comment();
                return;
            }
            let next = next_char_boundary(self.text, self.at);
            self.classes[self.at..next].fill(Some(TokenClass::String));
            self.at = next;
        }
    }

    fn starts_comment(&self) -> bool {
        if self.bytes.get(self.at) != Some(&b'#') || self.at == 0 {
            return false;
        }
        let prev = prev_char_boundary(self.text, self.at);
        self.text[prev..self.at]
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
    }

    fn comment(&mut self) {
        let start = self.at;
        let end = self.bytes[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(self.bytes.len(), |rel| start + rel);
        self.at = end;
        self.classes[start..end].fill(Some(TokenClass::Comment));
    }
}

pub fn dotenv_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::run(text).0)
}

pub fn dotenv_document(text: &str) -> Document {
    let (classes, entries) = Scanner::run(text);
    scanned_document(text, &classes, &entries)
}

fn is_dotenv_content(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\A[^\S\n]*(?:export[^\S\n]+)?[A-Za-z_][A-Za-z0-9_.-]*[^\S\n]*=").unwrap()
    });
    let Some(at) = first_content_line_offset(text, "#") else {
        return false;
    };
    re.is_match(&text[at..])
}

pub struct DotenvLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[],
    filenames: &[],
    filename_patterns: &[
        r"(?i)^\.env(?:\..+)?$",
        r"(?i)(?:^|[._-])env\.(?:example|sample|template|dist)$",
    ],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[SharedExtension {
        extension: ".env",
        content: is_dotenv_content,
    }],
};

impl Language for DotenvLanguage {
    fn id(&self) -> &str {
        "dotenv"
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
        dotenv_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        dotenv_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, dotenv_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn dotenv_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(DotenvLanguage)).clone()
}
