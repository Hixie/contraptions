use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::scanned::common::{ArenaEntry, build_tree_entries, next_char_boundary};
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Id,
    Quoted,
    Html,
    Numeral,
    Keyword,
    Edge,
    Symbol,
}

struct Token<'a> {
    kind: TokenKind,
    text: &'a str,
    start: usize,
    end: usize,
    keyword: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Graph,
    Attribute,
    Value,
    Port,
    Node,
}

impl Role {
    fn class(self) -> TokenClass {
        match self {
            Self::Graph => TokenClass::InterfaceName,
            Self::Attribute | Self::Port => TokenClass::PropertyName,
            Self::Value => TokenClass::String,
            Self::Node => TokenClass::Identifier,
        }
    }
}

fn match_keyword(word: &str) -> Option<&'static str> {
    match word.to_ascii_lowercase().as_str() {
        "strict" => Some("strict"),
        "graph" => Some("graph"),
        "digraph" => Some("digraph"),
        "subgraph" => Some("subgraph"),
        "node" => Some("node"),
        "edge" => Some("edge"),
        _ => None,
    }
}

fn is_dot_id_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || (ch as u32) >= 0x80
}

fn is_dot_id_continue(ch: char) -> bool {
    is_dot_id_start(ch) || ch.is_ascii_digit()
}

fn html_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            depth += 1;
        } else if bytes[i] == b'>' {
            depth -= 1;
            if depth == 0 {
                return i + 1;
            }
        }
        i = next_char_boundary(text, i);
    }
    bytes.len()
}

fn match_numeral(bytes: &[u8], start: usize) -> Option<usize> {
    let mut at = start;
    if bytes.get(at) == Some(&b'-') {
        at += 1;
    }
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        let d_start = at;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
        (at > d_start).then_some(at)
    } else if bytes.get(at).is_some_and(u8::is_ascii_digit) {
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
        if bytes.get(at) == Some(&b'.') {
            at += 1;
            while at < bytes.len() && bytes[at].is_ascii_digit() {
                at += 1;
            }
        }
        Some(at)
    } else {
        None
    }
}

fn tokenize<'a>(text: &'a str, classes: &mut [Option<TokenClass>]) -> Vec<Token<'a>> {
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut at = 0usize;
    while at < bytes.len() {
        let ch = text[at..].chars().next().unwrap_or('\0');
        if ch.is_whitespace() {
            at += ch.len_utf8();
            continue;
        }
        if text[at..].starts_with("//") || bytes[at] == b'#' {
            let end = bytes[at..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |rel| at + rel);
            classes[at..end].fill(Some(TokenClass::Comment));
            at = end;
            continue;
        }
        if text[at..].starts_with("/*") {
            let end = text[at + 2..]
                .find("*/")
                .map_or(bytes.len(), |rel| at + 2 + rel + 2);
            classes[at..end].fill(Some(TokenClass::Comment));
            at = end;
            continue;
        }
        if bytes[at] == b'"' {
            let mut end = at + 1;
            while end < bytes.len() {
                if bytes[end] == b'"' {
                    end += 1;
                    break;
                }
                if bytes[end] == b'\\' && end + 1 < bytes.len() {
                    end = next_char_boundary(text, end + 1);
                } else {
                    end = next_char_boundary(text, end);
                }
            }
            tokens.push(Token {
                kind: TokenKind::Quoted,
                text: &text[at..end],
                start: at,
                end,
                keyword: None,
            });
            at = end;
            continue;
        }
        if text[at..].starts_with("->") || text[at..].starts_with("--") {
            let end = at + 2;
            tokens.push(Token {
                kind: TokenKind::Edge,
                text: &text[at..end],
                start: at,
                end,
                keyword: None,
            });
            at = end;
            continue;
        }
        if let Some(end) = match_numeral(bytes, at) {
            tokens.push(Token {
                kind: TokenKind::Numeral,
                text: &text[at..end],
                start: at,
                end,
                keyword: None,
            });
            at = end;
            continue;
        }
        if is_dot_id_start(ch) {
            let mut end = at + ch.len_utf8();
            while end < bytes.len() {
                let c = text[end..].chars().next().unwrap_or('\0');
                if !is_dot_id_continue(c) {
                    break;
                }
                end += c.len_utf8();
            }
            let word = &text[at..end];
            if let Some(kw) = match_keyword(word) {
                tokens.push(Token {
                    kind: TokenKind::Keyword,
                    text: word,
                    start: at,
                    end,
                    keyword: Some(kw),
                });
            } else {
                tokens.push(Token {
                    kind: TokenKind::Id,
                    text: word,
                    start: at,
                    end,
                    keyword: None,
                });
            }
            at = end;
            continue;
        }
        if bytes[at] == b'<' {
            let end = html_end(text, at);
            tokens.push(Token {
                kind: TokenKind::Html,
                text: &text[at..end],
                start: at,
                end,
                keyword: None,
            });
            at = end;
            continue;
        }
        let end = at + ch.len_utf8();
        tokens.push(Token {
            kind: TokenKind::Symbol,
            text: &text[at..end],
            start: at,
            end,
            keyword: None,
        });
        at = end;
    }
    tokens
}

fn one_line(s: &str) -> String {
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

fn is_id(tok: Option<&Token<'_>>) -> bool {
    tok.is_some_and(|t| {
        !matches!(
            t.kind,
            TokenKind::Edge | TokenKind::Symbol | TokenKind::Keyword
        )
    })
}

fn is_symbol(tok: Option<&Token<'_>>, sym: &str) -> bool {
    tok.is_some_and(|t| t.kind == TokenKind::Symbol && t.text == sym)
}

struct BlockFrame {
    opened: Option<usize>,
    container: Option<usize>,
}

struct Scanner<'a> {
    classes: Vec<Option<TokenClass>>,
    tokens: Vec<Token<'a>>,
    arena: Vec<ArenaEntry>,
    roots: Vec<usize>,
    blocks: Vec<BlockFrame>,
    text_end: usize,
    in_attributes: bool,
    attribute_open: Option<usize>,
    last_role: Role,
    node_id: Option<usize>,
    node_continues: Option<usize>,
    in_edge: bool,
}

impl<'a> Scanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let mut classes = vec![None; text.len()];
        let tokens = tokenize(text, &mut classes);
        let mut s = Self {
            classes,
            tokens,
            arena: Vec::new(),
            roots: Vec::new(),
            blocks: Vec::new(),
            text_end: text.len(),
            in_attributes: false,
            attribute_open: None,
            last_role: Role::Node,
            node_id: None,
            node_continues: None,
            in_edge: false,
        };
        for index in 0..s.tokens.len() {
            s.token(index);
        }
        let entries = build_tree_entries(&s.arena, &s.roots);
        (s.classes, entries)
    }

    fn mark(&mut self, cls: TokenClass, index: usize) {
        let tok = &self.tokens[index];
        self.classes[tok.start..tok.end].fill(Some(cls));
    }

    fn parent(&self) -> Option<usize> {
        self.blocks.last().and_then(|b| b.container)
    }

    fn push_entry(&mut self, entry: LocatedEntry) -> usize {
        let id = self.arena.len();
        self.arena.push(ArenaEntry {
            entry,
            children: Vec::new(),
        });
        if let Some(p) = self.parent() {
            self.arena[p].children.push(id);
        } else {
            self.roots.push(id);
        }
        id
    }

    fn token(&mut self, index: usize) {
        match self.tokens[index].kind {
            TokenKind::Edge => self.mark(TokenClass::Operator, index),
            TokenKind::Symbol => self.symbol(index),
            TokenKind::Keyword => self.keyword(index),
            TokenKind::Id | TokenKind::Quoted | TokenKind::Html | TokenKind::Numeral => {
                self.id(index);
            }
        }
    }

    fn symbol(&mut self, index: usize) {
        let sym = self.tokens[index].text;
        let tok_end = self.tokens[index].end;
        match sym {
            "{" => {
                self.mark(TokenClass::Bracket, index);
                self.in_attributes = false;
                self.open(index);
            }
            "}" => {
                self.mark(TokenClass::Bracket, index);
                self.in_attributes = false;
                if let Some(frame) = self.blocks.pop()
                    && let Some(id) = frame.opened
                {
                    self.arena[id].entry.end_offset = tok_end;
                }
            }
            "[" => {
                self.mark(TokenClass::Bracket, index);
                if !self.in_attributes {
                    self.attribute_open = Some(index);
                }
                self.in_attributes = true;
            }
            "]" => {
                self.mark(TokenClass::Bracket, index);
                if !self.in_attributes {
                    return;
                }
                self.in_attributes = false;
                if let Some(nid) = self.node_id
                    && self.attribute_open == self.node_continues
                {
                    self.arena[nid].entry.end_offset = tok_end;
                    self.node_continues = Some(index + 1);
                }
            }
            "=" | "+" => self.mark(TokenClass::Operator, index),
            ";" | "," | ":" => self.mark(TokenClass::Punctuation, index),
            _ => {}
        }
    }

    fn open(&mut self, index: usize) {
        if index == 0 {
            self.blocks.push(BlockFrame {
                opened: None,
                container: self.parent(),
            });
            return;
        }
        let mut first_opt: Option<usize> = Some(index - 1);
        let mut name: Option<String> = None;
        let mut name_offset: Option<usize> = None;

        if let Some(f) = first_opt
            && is_id(self.tokens.get(f))
        {
            let start = self.id_start(f);
            name = Some(self.source(start, f));
            name_offset = Some(self.tokens[start].start);
            first_opt = start.checked_sub(1);
        }

        let keyword = first_opt.and_then(|f| self.graph_keyword(f));
        let (Some(mut first), Some(kw)) = (first_opt, keyword) else {
            self.blocks.push(BlockFrame {
                opened: None,
                container: self.parent(),
            });
            return;
        };

        if first > 0 && self.tokens[first - 1].keyword == Some("strict") {
            first -= 1;
        }
        let entry = LocatedEntry {
            kind: StructureKind::Object,
            label: one_line(&self.source(first, index - 1)),
            name,
            name_offset,
            start_offset: self.tokens[first].start,
            end_offset: self.text_end,
            ast_kind: kw.to_owned(),
            meta: None,
        };
        let id = self.push_entry(entry);
        self.blocks.push(BlockFrame {
            opened: Some(id),
            container: Some(id),
        });
    }

    fn graph_keyword(&self, index: usize) -> Option<&'static str> {
        let kw = self.tokens.get(index)?.keyword?;
        if kw == "digraph"
            || kw == "subgraph"
            || (kw == "graph" && !is_symbol(self.tokens.get(index + 1), "["))
        {
            Some(kw)
        } else {
            None
        }
    }

    fn keyword(&mut self, index: usize) {
        let cls = if self.tokens[index].keyword == Some("strict")
            || self.graph_keyword(index).is_some()
        {
            TokenClass::StorageKeyword
        } else {
            TokenClass::Keyword
        };
        self.mark(cls, index);
    }

    fn id(&mut self, index: usize) {
        let role = self.role(index);
        self.last_role = role;
        let cls = if self.tokens[index].kind == TokenKind::Numeral && role == Role::Value {
            TokenClass::Number
        } else {
            role.class()
        };
        self.mark(cls, index);
        if role == Role::Node {
            self.node_statement(index);
        }
    }

    fn id_start(&self, mut index: usize) -> usize {
        while self.continues_id(index) {
            index -= 2;
        }
        index
    }

    fn continues_id(&self, index: usize) -> bool {
        index >= 2
            && self.tokens.get(index).is_some_and(|t| t.kind == TokenKind::Quoted)
            && is_symbol(self.tokens.get(index - 1), "+")
            && self.tokens[index - 2].kind == TokenKind::Quoted
    }

    fn id_end(&self, mut index: usize) -> usize {
        while self.continues_id(index + 2) {
            index += 2;
        }
        index
    }

    fn source(&self, first: usize, last: usize) -> String {
        let mut out = String::new();
        for (i, tok) in self.tokens[first..=last].iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(tok.text);
        }
        out
    }

    fn role(&self, index: usize) -> Role {
        if self.continues_id(index) {
            return self.last_role;
        }
        let previous = index.checked_sub(1).and_then(|i| self.tokens.get(i));
        let next = self.tokens.get(self.id_end(index) + 1);
        if index > 0 && self.graph_keyword(index - 1).is_some() {
            return Role::Graph;
        }
        if is_symbol(next, "=") {
            return Role::Attribute;
        }
        if is_symbol(previous, "=") {
            return Role::Value;
        }
        if self.in_attributes {
            return Role::Attribute;
        }
        if is_symbol(previous, ":") {
            return Role::Port;
        }
        Role::Node
    }

    fn node_statement(&mut self, index: usize) {
        if self.continues_id(index) {
            return;
        }
        let previous = index.checked_sub(1).and_then(|i| self.tokens.get(i));
        if previous.is_some_and(|t| t.kind == TokenKind::Edge) {
            self.in_edge = true;
            return;
        }
        let last = self.node_end(index);
        if !is_symbol(previous, ",") {
            let mut end = last;
            while is_symbol(self.tokens.get(end + 1), ",") && is_id(self.tokens.get(end + 2)) {
                end = self.node_end(end + 2);
            }
            self.in_edge = self
                .tokens
                .get(end + 1)
                .is_some_and(|t| t.kind == TokenKind::Edge);
        }
        if self.in_edge {
            return;
        }
        let name_end = self.id_end(index);
        let name = self.source(index, name_end);
        let start = self.tokens[index].start;
        let end_offset = self.tokens[last].end;
        let id = self.push_entry(LocatedEntry {
            kind: StructureKind::Variable,
            label: one_line(&name),
            name: Some(name),
            name_offset: Some(start),
            start_offset: start,
            end_offset,
            ast_kind: "node".to_owned(),
            meta: None,
        });
        self.node_id = Some(id);
        self.node_continues = Some(last + 1);
    }

    fn node_end(&self, index: usize) -> usize {
        let mut last = self.id_end(index);
        while is_symbol(self.tokens.get(last + 1), ":") && is_id(self.tokens.get(last + 2)) {
            last = self.id_end(last + 2);
        }
        last
    }
}

pub fn dot_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::run(text).0)
}

pub fn dot_document(text: &str) -> Document {
    let (classes, entries) = Scanner::run(text);
    scanned_document(text, &classes, &entries)
}

pub struct DotLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[".dot", ".gv"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["graphviz", "gv"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for DotLanguage {
    fn id(&self) -> &str {
        "dot"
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
        dot_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        dot_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, dot_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn dot_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(DotLanguage)).clone()
}
