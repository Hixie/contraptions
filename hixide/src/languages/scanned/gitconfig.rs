use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::scanned::common::next_char_boundary;
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r')
}

struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    classes: Vec<Option<TokenClass>>,
    entries: Vec<TreeEntry>,
    at: usize,
    section_idx: Option<usize>,
}

impl<'a> Scanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let mut s = Self {
            text,
            bytes: text.as_bytes(),
            classes: vec![None; text.len()],
            entries: Vec::new(),
            at: 0,
            section_idx: None,
        };
        while s.at < s.bytes.len() {
            s.line();
            s.next_line();
        }
        (s.classes, s.entries)
    }

    fn line_end(&self) -> usize {
        match self.bytes[self.at..].iter().position(|&b| b == b'\n') {
            None => self.bytes.len(),
            Some(rel) => {
                let feed = self.at + rel;
                if feed > self.at && self.bytes[feed - 1] == b'\r' {
                    feed - 1
                } else {
                    feed
                }
            }
        }
    }

    fn next_line(&mut self) {
        self.at = match self.bytes[self.at..].iter().position(|&b| b == b'\n') {
            None => self.bytes.len(),
            Some(rel) => self.at + rel + 1,
        };
    }

    fn at_line_end(&self) -> bool {
        self.at >= self.bytes.len()
            || self.bytes[self.at] == b'\n'
            || (self.bytes[self.at] == b'\r' && self.bytes.get(self.at + 1) == Some(&b'\n'))
    }

    fn skip_space(&mut self) {
        while !self.at_line_end() && is_space(self.bytes[self.at]) {
            self.at += 1;
        }
    }

    fn mark(&mut self, cls: TokenClass, end: usize) {
        self.classes[self.at..end].fill(Some(cls));
        self.at = end;
    }

    fn line(&mut self) {
        self.skip_space();
        while self.bytes.get(self.at) == Some(&b'[') {
            if !self.section_header() {
                return;
            }
        }
        if matches!(self.bytes.get(self.at), Some(b'#' | b';')) {
            let end = self.line_end();
            self.mark(TokenClass::Comment, end);
        } else {
            self.variable();
        }
    }

    fn variable(&mut self) {
        let start = self.at;
        if self
            .bytes
            .get(self.at)
            .is_some_and(|b| b.is_ascii_alphabetic())
        {
            self.at += 1;
            while self
                .bytes
                .get(self.at)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'-')
            {
                self.at += 1;
            }
        }
        let name = &self.text[start..self.at];
        while matches!(self.bytes.get(self.at), Some(b' ' | b'\t')) {
            self.at += 1;
        }
        let assigned = !name.is_empty() && self.bytes.get(self.at) == Some(&b'=');
        if !assigned && (name.is_empty() || !self.at_line_end()) {
            return;
        }
        self.classes[start..start + name.len()].fill(Some(TokenClass::PropertyName));
        if assigned {
            self.mark(TokenClass::Operator, self.at + 1);
            self.skip_space();
            if !self.value() {
                return;
            }
            if !self.at_line_end() {
                let end = self.line_end();
                self.mark(TokenClass::Comment, end);
            }
        }
        let var_entry = TreeEntry {
            entry: LocatedEntry {
                kind: StructureKind::Variable,
                label: name.to_owned(),
                name: Some(name.to_owned()),
                name_offset: Some(start),
                start_offset: start,
                end_offset: self.at,
                ast_kind: "variable".to_owned(),
                meta: None,
            },
            children: Vec::new(),
        };
        if let Some(sec_idx) = self.section_idx {
            self.entries[sec_idx].children.push(var_entry);
            self.entries[sec_idx].entry.end_offset = self.at;
        } else {
            self.entries.push(var_entry);
        }
    }

    fn value(&mut self) -> bool {
        let mut quoted = false;
        let mut end = self.at;
        while !self.at_line_end() {
            let run_start = self.at;
            while self.at < self.bytes.len()
                && !matches!(
                    self.bytes[self.at],
                    b'\\' | b'"' | b'#' | b';' | b' ' | b'\t' | b'\r' | b'\n'
                )
            {
                self.at = next_char_boundary(self.text, self.at);
            }
            if self.at > run_start {
                self.classes[run_start..self.at].fill(Some(TokenClass::String));
                end = self.at;
                continue;
            }
            let b = self.bytes[self.at];
            if b == b'\\' {
                self.at += 1;
                if self.at_line_end() {
                    self.classes[self.at - 1] = Some(TokenClass::Punctuation);
                    self.next_line();
                    end = self.at;
                    continue;
                }
                if !matches!(
                    self.bytes.get(self.at),
                    Some(b'n' | b't' | b'b' | b'\\' | b'"')
                ) {
                    return false;
                }
                self.classes[self.at - 1] = Some(TokenClass::String);
            } else if !quoted && (b == b'#' || b == b';') {
                break;
            } else if b == b'"' {
                quoted = !quoted;
            }
            let next = next_char_boundary(self.text, self.at);
            self.mark(TokenClass::String, next);
            if quoted || !is_space(b) {
                end = self.at;
            }
        }
        self.classes[end..self.at].fill(None);
        !quoted
    }

    fn section_header(&mut self) -> bool {
        let start = self.at;
        self.section_idx = None;
        self.mark(TokenClass::Bracket, start + 1);
        while self
            .bytes
            .get(self.at)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'-')
        {
            self.at += 1;
        }
        self.classes[start + 1..self.at].fill(Some(TokenClass::InterfaceName));
        let name_end = self.at;
        self.skip_space();
        let valid = if self.at == name_end {
            name_end > start + 1
        } else {
            self.subsection()
        } && self.bytes.get(self.at) == Some(&b']');
        if !valid {
            return false;
        }
        self.mark(TokenClass::Bracket, self.at + 1);
        let name = self.text[start + 1..self.at - 1].to_owned();
        let idx = self.entries.len();
        self.entries.push(TreeEntry {
            entry: LocatedEntry {
                kind: StructureKind::Object,
                label: format!("[{name}]"),
                name: Some(name),
                name_offset: Some(start + 1),
                start_offset: start,
                end_offset: self.at,
                ast_kind: "section".to_owned(),
                meta: None,
            },
            children: Vec::new(),
        });
        self.section_idx = Some(idx);
        self.skip_space();
        true
    }

    fn subsection(&mut self) -> bool {
        if self.bytes.get(self.at) != Some(&b'"') {
            return false;
        }
        let start = self.at;
        self.at += 1;
        while !self.at_line_end() && self.bytes[self.at] != b'"' {
            let was_backslash = self.bytes[self.at] == b'\\';
            self.at = next_char_boundary(self.text, self.at);
            if was_backslash && !self.at_line_end() {
                self.at = next_char_boundary(self.text, self.at);
            }
        }
        let closed = self.bytes.get(self.at) == Some(&b'"');
        let end = self.at + usize::from(closed);
        self.at = start;
        self.mark(TokenClass::String, end);
        closed
    }
}

pub fn git_config_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::run(text).0)
}

pub fn git_config_document(text: &str) -> Document {
    let (classes, entries) = Scanner::run(text);
    scanned_document(text, &classes, &entries)
}

pub struct GitConfigLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[".gitconfig"],
    filenames: &[".gitmodules", "gitconfig", "config.worktree", ".lfsconfig"],
    filename_patterns: &[],
    aliases: &["gitconfig", "gitmodules"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for GitConfigLanguage {
    fn id(&self) -> &str {
        "git-config"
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
        git_config_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        git_config_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, git_config_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn git_config_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(GitConfigLanguage)).clone()
}
