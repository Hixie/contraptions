use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::scanned::common::next_char_boundary;
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn is_directive(word: &str) -> bool {
    matches!(
        word,
        "exclude"
            | "go"
            | "godebug"
            | "ignore"
            | "module"
            | "replace"
            | "require"
            | "retract"
            | "tool"
            | "toolchain"
            | "use"
    )
}

fn is_version(word: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\A(?:v|go)?\d+(?:\.\d+)*(?:[a-z]+\d+)?(?:[-+][A-Za-z0-9_.+-]*)?\z").unwrap()
    });
    re.is_match(word)
}

fn is_block_opening(text: &str, end: usize) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\A[^\S\n]*(?://|\n|\z|\)[^\S\n]*(?://|\n|\z))").unwrap()
    });
    re.is_match(&text[end..])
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

enum GoModTokenKind {
    Comment,
    String,
    Punctuation,
    Word,
    Newline,
    Space,
}

fn next_gomod_token(text: &str, at: usize) -> (GoModTokenKind, usize) {
    let bytes = text.as_bytes();
    let b = bytes[at];
    if b == b'\n' {
        return (GoModTokenKind::Newline, at + 1);
    }
    let ch = text[at..].chars().next().unwrap_or('\0');
    if ch.is_whitespace() {
        let mut pos = at + ch.len_utf8();
        while pos < bytes.len() {
            let c = text[pos..].chars().next().unwrap_or('\n');
            if c != '\n' && c.is_whitespace() {
                pos += c.len_utf8();
            } else {
                break;
            }
        }
        return (GoModTokenKind::Space, pos);
    }
    if text[at..].starts_with("//") {
        let end = bytes[at..]
            .iter()
            .position(|&x| x == b'\n')
            .map_or(bytes.len(), |rel| at + rel);
        return (GoModTokenKind::Comment, end);
    }
    if b == b'"' {
        let mut pos = at + 1;
        while pos < bytes.len() && bytes[pos] != b'\n' {
            if bytes[pos] == b'"' {
                pos += 1;
                break;
            }
            if bytes[pos] == b'\\' && pos + 1 < bytes.len() && bytes[pos + 1] != b'\n' {
                pos = next_char_boundary(text, pos + 1);
            } else {
                pos = next_char_boundary(text, pos);
            }
        }
        return (GoModTokenKind::String, pos);
    }
    if b == b'`' {
        let mut pos = at + 1;
        while pos < bytes.len() && bytes[pos] != b'\n' {
            if bytes[pos] == b'`' {
                pos += 1;
                break;
            }
            pos = next_char_boundary(text, pos);
        }
        return (GoModTokenKind::String, pos);
    }
    if matches!(b, b'(' | b')' | b'[' | b']' | b'{' | b'}' | b',') {
        return (GoModTokenKind::Punctuation, at + 1);
    }
    let mut pos = at + ch.len_utf8();
    while pos < bytes.len() {
        if text[pos..].starts_with("//") {
            break;
        }
        let c = text[pos..].chars().next().unwrap_or(' ');
        if c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ',') {
            break;
        }
        pos += c.len_utf8();
    }
    (GoModTokenKind::Word, pos)
}

struct ModToken<'a> {
    text: &'a str,
    at: usize,
}

struct ModScanner<'a> {
    text: &'a str,
    classes: Vec<Option<TokenClass>>,
    directives: Vec<TreeEntry>,
    block_idx: Option<usize>,
    tokens: Vec<ModToken<'a>>,
    declared: Option<ModToken<'a>>,
    line_end: usize,
}

impl<'a> ModScanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let mut s = Self {
            text,
            classes: vec![None; text.len()],
            directives: Vec::new(),
            block_idx: None,
            tokens: Vec::new(),
            declared: None,
            line_end: 0,
        };
        let mut at = 0usize;
        while at < text.len() {
            let (kind, end) = next_gomod_token(text, at);
            let tok = &text[at..end];
            let is_punct = matches!(kind, GoModTokenKind::Punctuation);
            let opens = is_punct
                && tok == "("
                && s.block_idx.is_none()
                && !s.tokens.is_empty()
                && is_block_opening(text, end);
            let closes = is_punct && tok == ")" && s.block_idx.is_some() && s.tokens.is_empty();
            match kind {
                GoModTokenKind::Newline => s.end_line(),
                GoModTokenKind::Comment => {
                    s.classes[at..end].fill(Some(TokenClass::Comment));
                }
                _ if opens || closes => {
                    s.classes[at] = Some(TokenClass::Bracket);
                    s.end_line();
                    if closes && let Some(bi) = s.block_idx {
                        s.directives[bi].entry.end_offset = end;
                    }
                    s.block_idx = if opens {
                        s.directives.len().checked_sub(1)
                    } else {
                        None
                    };
                }
                GoModTokenKind::Space => {}
                GoModTokenKind::String | GoModTokenKind::Punctuation | GoModTokenKind::Word => {
                    let declares = !is_punct && s.declares_module();
                    let cls = match kind {
                        GoModTokenKind::String => TokenClass::String,
                        GoModTokenKind::Punctuation if tok == "," => TokenClass::Punctuation,
                        GoModTokenKind::Punctuation => TokenClass::Bracket,
                        _ if declares => TokenClass::InterfaceName,
                        _ => s.word_class(tok),
                    };
                    s.classes[at..end].fill(Some(cls));
                    if declares {
                        s.declared = Some(if matches!(kind, GoModTokenKind::String) {
                            let inner_end = if tok.len() >= 2
                                && tok.as_bytes()[tok.len() - 1] == tok.as_bytes()[0]
                            {
                                tok.len() - 1
                            } else {
                                tok.len()
                            };
                            ModToken {
                                text: &tok[1..inner_end.max(1)],
                                at: at + 1,
                            }
                        } else {
                            ModToken { text: tok, at }
                        });
                    }
                    s.tokens.push(ModToken { text: tok, at });
                    s.line_end = end;
                }
            }
            at = end;
        }
        s.end_line();
        (s.classes, s.directives)
    }

    fn declares_module(&self) -> bool {
        match self.block_idx {
            None => self.tokens.len() == 1 && self.tokens[0].text == "module",
            Some(bi) => self.tokens.is_empty() && self.directives[bi].entry.label == "module",
        }
    }

    fn word_class(&self, word: &str) -> TokenClass {
        if word == "=>" {
            return TokenClass::Operator;
        }
        if self.block_idx.is_none() && self.tokens.is_empty() && is_directive(word) {
            return TokenClass::Keyword;
        }
        if is_version(word) {
            TokenClass::Number
        } else {
            TokenClass::Identifier
        }
    }

    fn end_line(&mut self) {
        let first_at = self.tokens.first().map(|t| t.at);
        self.tokens.clear();
        let declared = self.declared.take();
        let Some(start_offset) = first_at else {
            return;
        };
        let label = collapse_ws(&self.text[start_offset..self.line_end]);
        let entry = LocatedEntry {
            kind: StructureKind::Variable,
            label,
            name: declared.as_ref().map(|d| d.text.to_owned()),
            name_offset: declared.as_ref().map(|d| d.at),
            start_offset,
            end_offset: self.line_end,
            ast_kind: "line".to_owned(),
            meta: None,
        };
        if let Some(bi) = self.block_idx {
            self.directives[bi].children.push(TreeEntry {
                entry,
                children: Vec::new(),
            });
            self.directives[bi].entry.end_offset = self.line_end;
        } else {
            let mut dir_entry = entry;
            dir_entry.kind = StructureKind::Object;
            self.directives.push(TreeEntry {
                entry: dir_entry,
                children: Vec::new(),
            });
        }
    }
}

pub fn go_mod_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &ModScanner::run(text).0)
}

pub fn go_mod_document(text: &str) -> Document {
    let (classes, entries) = ModScanner::run(text);
    scanned_document(text, &classes, &entries)
}

fn scan_go_sum(text: &str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
    const WORD_CLASSES: [TokenClass; 3] = [
        TokenClass::Identifier,
        TokenClass::Number,
        TokenClass::String,
    ];
    const MODULE_FILE: &str = "/go.mod";

    let mut classes = vec![None; text.len()];
    let mut modules: Vec<TreeEntry> = Vec::new();
    let mut line_start = 0usize;

    for line in text.split('\n') {
        let mut first_word: Option<(&str, usize)> = None;
        let mut last_end: Option<usize> = None;
        let mut pos = 0usize;
        let mut word_idx = 0usize;
        while pos < line.len() {
            let ch = line[pos..].chars().next().unwrap_or(' ');
            if ch.is_whitespace() {
                pos += ch.len_utf8();
                continue;
            }
            let w_start = pos;
            pos += ch.len_utf8();
            while pos < line.len() {
                let c = line[pos..].chars().next().unwrap_or(' ');
                if c.is_whitespace() {
                    break;
                }
                pos += c.len_utf8();
            }
            let word = &line[w_start..pos];
            let at = line_start + w_start;
            let end = line_start + pos;
            let suffix = if word_idx == 1 && word.ends_with(MODULE_FILE) {
                MODULE_FILE.len()
            } else {
                0
            };
            let cls = WORD_CLASSES.get(word_idx).copied();
            classes[at..end - suffix].fill(cls);
            classes[end - suffix..end].fill(Some(TokenClass::Keyword));
            if first_word.is_none() {
                first_word = Some((word, at));
            }
            last_end = Some(end);
            word_idx += 1;
        }
        if let (Some((path, at)), Some(end)) = (first_word, last_end) {
            if let Some(last_mod) = modules.last_mut()
                && last_mod.entry.name.as_deref() == Some(path)
            {
                last_mod.entry.end_offset = end;
            } else {
                modules.push(TreeEntry {
                    entry: LocatedEntry {
                        kind: StructureKind::Variable,
                        label: path.to_owned(),
                        name: Some(path.to_owned()),
                        name_offset: Some(at),
                        start_offset: at,
                        end_offset: end,
                        ast_kind: "module".to_owned(),
                        meta: None,
                    },
                    children: Vec::new(),
                });
            }
        }
        line_start += line.len() + 1;
    }

    (classes, modules)
}

pub fn go_sum_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &scan_go_sum(text).0)
}

pub fn go_sum_document(text: &str) -> Document {
    let (classes, entries) = scan_go_sum(text);
    scanned_document(text, &classes, &entries)
}

pub struct GoModLanguage;

static GO_MOD_META: LanguageMetadata = LanguageMetadata {
    extensions: &[],
    filenames: &["go.mod", "go.work"],
    filename_patterns: &[],
    aliases: &["gomod", "gowork"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for GoModLanguage {
    fn id(&self) -> &str {
        "go-mod"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &GO_MOD_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        go_mod_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        go_mod_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, go_mod_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub struct GoSumLanguage;

static GO_SUM_META: LanguageMetadata = LanguageMetadata {
    extensions: &[],
    filenames: &["go.sum", "go.work.sum"],
    filename_patterns: &[],
    aliases: &["gosum"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for GoSumLanguage {
    fn id(&self) -> &str {
        "go-sum"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &GO_SUM_META
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        go_sum_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        go_sum_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, go_sum_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn go_mod_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(GoModLanguage)).clone()
}

pub fn go_sum_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(GoSumLanguage)).clone()
}
