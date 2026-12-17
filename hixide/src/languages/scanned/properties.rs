use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::scanned::common::next_char_boundary;
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    classes: Vec<Option<TokenClass>>,
    entries: Vec<TreeEntry>,
    at: usize,
}

impl<'a> Scanner<'a> {
    fn scan_all(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let mut s = Self {
            text,
            bytes: text.as_bytes(),
            classes: vec![None; text.len()],
            entries: Vec::new(),
            at: 0,
        };
        while s.space() < s.bytes.len() {
            s.logical_line();
        }
        (s.classes, s.entries)
    }

    fn space(&mut self) -> usize {
        while self.at < self.bytes.len() && matches!(self.bytes[self.at], b' ' | b'\t' | 0x0c) {
            self.at += 1;
        }
        self.at
    }

    fn line_end_len(&self, at: usize) -> usize {
        match self.bytes.get(at) {
            Some(b'\n') => 1,
            Some(b'\r') if self.bytes.get(at + 1) == Some(&b'\n') => 2,
            _ => 0,
        }
    }

    fn logical_line(&mut self) {
        let start = self.at;
        let blank = self.line_end_len(start);
        if blank > 0 {
            self.at += blank;
            return;
        }
        let first = self.bytes[start];
        if first == b'#' || first == b'!' {
            let end = self.bytes[start..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(self.bytes.len(), |rel| start + rel);
            self.at = end;
            self.classes[start..end].fill(Some(TokenClass::Comment));
            return;
        }
        let key = self.run(TokenClass::PropertyName, true);
        self.space();
        if matches!(self.bytes.get(self.at), Some(b'=' | b':')) {
            self.classes[self.at] = Some(TokenClass::Operator);
            self.at += 1;
            self.space();
        }
        self.run(TokenClass::String, false);
        if !key.is_empty() {
            self.entries.push(TreeEntry {
                entry: LocatedEntry {
                    kind: StructureKind::Variable,
                    label: key.clone(),
                    name: Some(key),
                    name_offset: Some(start),
                    start_offset: start,
                    end_offset: self.at,
                    ast_kind: "property".to_owned(),
                    meta: None,
                },
                children: Vec::new(),
            });
        }
    }

    fn run(&mut self, cls: TokenClass, is_key: bool) -> String {
        let mut segment = self.at;
        let mut joined = String::new();
        while self.at < self.bytes.len() {
            let b = self.bytes[self.at];
            if self.line_end_len(self.at) > 0
                || (is_key && matches!(b, b'=' | b':' | b' ' | b'\t' | 0x0c))
            {
                break;
            }
            if b != b'\\' {
                self.at = next_char_boundary(self.text, self.at);
                continue;
            }
            let le = self.line_end_len(self.at + 1);
            if le == 0 && self.at + 1 < self.bytes.len() {
                self.at = next_char_boundary(self.text, self.at + 1);
                continue;
            }
            self.classes[segment..self.at].fill(Some(cls));
            joined.push_str(&self.text[segment..self.at]);
            self.classes[self.at] = Some(TokenClass::Punctuation);
            self.at += 1;
            if le == 0 {
                return joined;
            }
            self.at += le;
            segment = self.space();
        }
        self.classes[segment..self.at].fill(Some(cls));
        joined.push_str(&self.text[segment..self.at]);
        joined
    }
}

pub fn properties_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::scan_all(text).0)
}

pub fn properties_document(text: &str) -> Document {
    let (classes, entries) = Scanner::scan_all(text);
    scanned_document(text, &classes, &entries)
}

pub struct PropertiesLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[".properties"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["java-properties"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for PropertiesLanguage {
    fn id(&self) -> &str {
        "properties"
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
        properties_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        properties_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, properties_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn properties_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(PropertiesLanguage)).clone()
}
