use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::scanned::common::{ArenaEntry, build_tree_entries, next_char_boundary};
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn pseudo_attr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"([^\s=?"']+)(\s*=\s*)("[^"]*"|'[^']*')"#).unwrap())
}

fn entity_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"&(?:#x[0-9A-Fa-f]+|#[0-9]+|[^\s<>&;"']+);"#).unwrap())
}

fn is_identifying_attr(name: &str) -> bool {
    match name.split_once(':') {
        None => name == "name" || name == "id",
        Some((prefix, local)) => {
            !prefix.is_empty() && !local.contains(':') && (local == "name" || local == "id")
        }
    }
}

fn is_xml_name_char(ch: char) -> bool {
    !ch.is_whitespace()
        && !matches!(
            ch,
            '<' | '>' | '/' | '=' | '?' | '!' | '"' | '\'' | '&' | ';' | '[' | ']'
        )
}

struct OpenElement {
    name: String,
    id: usize,
}

struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    classes: Vec<Option<TokenClass>>,
    arena: Vec<ArenaEntry>,
    roots: Vec<usize>,
    open: Vec<OpenElement>,
    decl_stack: Vec<usize>,
    at: usize,
}

impl<'a> Scanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let mut s = Self {
            text,
            bytes: text.as_bytes(),
            classes: vec![None; text.len()],
            arena: Vec::new(),
            roots: Vec::new(),
            open: Vec::new(),
            decl_stack: Vec::new(),
            at: 0,
        };
        s.scan();
        let trees = build_tree_entries(&s.arena, &s.roots);
        (s.classes, trees)
    }

    fn scan(&mut self) {
        while self.at < self.bytes.len() {
            if !self.decl_stack.is_empty() {
                self.declaration_step();
                continue;
            }
            let tag = self.bytes[self.at..]
                .iter()
                .position(|&b| b == b'<')
                .map(|rel| self.at + rel);
            let end = tag.unwrap_or(self.bytes.len());
            self.entities(self.at, end);
            self.at = end;
            if tag.is_some() {
                self.markup();
            }
        }
        let len = self.bytes.len();
        for open in self.open.drain(..) {
            self.arena[open.id].entry.end_offset = len;
        }
    }

    fn mark(&mut self, start: usize, end: usize, cls: TokenClass) {
        self.classes[start..end].fill(Some(cls));
    }

    fn entities(&mut self, start: usize, end: usize) {
        for m in entity_re().find_iter(&self.text[start..end]) {
            self.mark(start + m.start(), start + m.end(), TokenClass::Keyword);
        }
    }

    fn take(&mut self, token: &str, cls: TokenClass) -> bool {
        if !self.text[self.at..].starts_with(token) {
            return false;
        }
        let end = self.at + token.len();
        self.mark(self.at, end, cls);
        self.at = end;
        true
    }

    fn name(&mut self, cls: TokenClass) -> &'a str {
        let start = self.at;
        while self.at < self.bytes.len() {
            let ch = self.text[self.at..].chars().next().unwrap_or(' ');
            if !is_xml_name_char(ch) {
                break;
            }
            self.at += ch.len_utf8();
        }
        if self.at > start {
            self.mark(start, self.at, cls);
        }
        &self.text[start..self.at]
    }

    fn space(&mut self) {
        while self.at < self.bytes.len() {
            let ch = self.text[self.at..].chars().next().unwrap_or('x');
            if ch.is_whitespace() {
                self.at += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn region(&mut self, close: &str, cls: TokenClass) {
        let stop = self.text[self.at..]
            .find(close)
            .map_or(self.bytes.len(), |rel| self.at + rel);
        self.mark(self.at, stop, cls);
        self.at = stop;
        self.take(close, TokenClass::Punctuation);
    }

    fn quoted(&mut self) -> &'a str {
        let quote = self.bytes[self.at];
        let mut stop = self.at + 1;
        while stop < self.bytes.len() && self.bytes[stop] != quote && self.bytes[stop] != b'<' {
            stop = next_char_boundary(self.text, stop);
        }
        let value = &self.text[self.at + 1..stop];
        if self.bytes.get(stop) == Some(&quote) {
            stop += 1;
        }
        self.mark(self.at, stop, TokenClass::String);
        self.entities(self.at, stop);
        self.at = stop;
        value
    }

    fn markup(&mut self) {
        if self.take("<!--", TokenClass::Comment) {
            let stop = self.text[self.at..]
                .find("-->")
                .map_or(self.bytes.len(), |rel| self.at + rel + 3);
            self.mark(self.at, stop, TokenClass::Comment);
            self.at = stop;
        } else if self.take("<![CDATA[", TokenClass::Punctuation) {
            self.region("]]>", TokenClass::String);
        } else if self.take("<?", TokenClass::Punctuation) {
            self.instruction();
        } else if self.take("<!", TokenClass::Punctuation) {
            self.name(TokenClass::Keyword);
            self.decl_stack.push(0);
        } else if self.take("</", TokenClass::Punctuation) {
            let name = self.name(TokenClass::TypeName).to_owned();
            self.attributes();
            self.close(&name);
        } else {
            self.take("<", TokenClass::Punctuation);
            let start = self.at - 1;
            let name = self.name(TokenClass::TypeName).to_owned();
            if name.is_empty() {
                return;
            }
            let (self_closed, attr_label) = self.attributes();
            let label = match attr_label {
                None => name.clone(),
                Some(v) => format!("{name} {v}"),
            };
            let id = self.arena.len();
            self.arena.push(ArenaEntry {
                entry: LocatedEntry {
                    kind: StructureKind::Object,
                    label,
                    name: None,
                    name_offset: None,
                    start_offset: start,
                    end_offset: self.at,
                    ast_kind: "element".to_owned(),
                    meta: None,
                },
                children: Vec::new(),
            });
            if let Some(parent) = self.open.last() {
                self.arena[parent.id].children.push(id);
            } else {
                self.roots.push(id);
            }
            if !self_closed {
                self.open.push(OpenElement { name, id });
            }
        }
    }

    fn declaration_step(&mut self) {
        self.space();
        if self.at >= self.bytes.len() {
            self.decl_stack.clear();
            return;
        }
        let depth = *self.decl_stack.last().unwrap();
        let b = self.bytes[self.at];
        if depth == 0 && (b == b'>' || b == b'<') {
            self.take(">", TokenClass::Punctuation);
            self.decl_stack.pop();
            return;
        }
        if b == b'[' || b == b']' {
            if let Some(top) = self.decl_stack.last_mut() {
                *top = if b == b'[' {
                    *top + 1
                } else {
                    top.saturating_sub(1)
                };
            }
            let tok = if b == b'[' { "[" } else { "]" };
            self.take(tok, TokenClass::Bracket);
        } else if b == b'<' && depth > 0 {
            self.markup();
        } else if b == b'"' || b == b'\'' {
            self.quoted();
        } else if b == b'%' || b == b'&' {
            let end = self.bytes[self.at..]
                .iter()
                .position(|&x| x == b';')
                .map_or(self.at + 1, |rel| self.at + rel + 1);
            self.mark(self.at, end, TokenClass::Keyword);
            self.at = end;
        } else if self.name(TokenClass::Identifier).is_empty() && self.at < self.bytes.len() {
            self.at = next_char_boundary(self.text, self.at);
        }
    }

    fn attributes(&mut self) -> (bool, Option<String>) {
        let mut attribute = "";
        let mut label: Option<String> = None;
        loop {
            self.space();
            if self.at >= self.bytes.len() || self.bytes[self.at] == b'<' {
                return (false, label);
            }
            if self.take(">", TokenClass::Punctuation) {
                return (false, label);
            }
            if self.take("/>", TokenClass::Punctuation) {
                return (true, label);
            }
            if self.take("=", TokenClass::Operator) {
                continue;
            }
            if matches!(self.bytes[self.at], b'"' | b'\'') {
                let value = self.quoted();
                if label.is_none() && is_identifying_attr(attribute) {
                    label = Some(value.to_owned());
                }
                continue;
            }
            attribute = self.name(TokenClass::PropertyName);
            if attribute.is_empty() {
                self.at = next_char_boundary(self.text, self.at);
            }
        }
    }

    fn instruction(&mut self) {
        self.name(TokenClass::Keyword);
        let end = self.text[self.at..]
            .find("?>")
            .map_or(self.bytes.len(), |rel| self.at + rel);
        let base = self.at;
        let data = &self.text[base..end];
        for caps in pseudo_attr_re().captures_iter(data) {
            let m0 = caps.get(0).unwrap();
            let p1 = caps.get(1).unwrap().as_str();
            let p2 = caps.get(2).unwrap().as_str();
            let p3 = caps.get(3).unwrap().as_str();
            let mut at = base + m0.start();
            self.mark(at, at + p1.len(), TokenClass::PropertyName);
            at += p1.len();
            self.mark(at, at + p2.len(), TokenClass::Operator);
            at += p2.len();
            self.mark(at, at + p3.len(), TokenClass::String);
        }
        self.at = end;
        self.take("?>", TokenClass::Punctuation);
    }

    fn close(&mut self, name: &str) {
        let Some(index) = self.open.iter().rposition(|o| o.name == name) else {
            return;
        };
        let at = self.at;
        for open in self.open.drain(index..) {
            self.arena[open.id].entry.end_offset = at;
        }
    }
}

pub fn xml_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::run(text).0)
}

pub fn xml_document(text: &str) -> Document {
    let (classes, entries) = Scanner::run(text);
    scanned_document(text, &classes, &entries)
}

pub struct XmlLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[
        ".xml",
        ".svg",
        ".plist",
        ".entitlements",
        ".xcprivacy",
        ".xcworkspacedata",
    ],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["svg", "plist"],
    interpreters: &[],
    signatures: &["<?xml"],
    shared_extensions: &[],
};

impl Language for XmlLanguage {
    fn id(&self) -> &str {
        "xml"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &META
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        xml_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        xml_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, xml_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn xml_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(XmlLanguage)).clone()
}
