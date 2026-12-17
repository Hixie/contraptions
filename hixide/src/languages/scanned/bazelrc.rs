use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn is_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "always"
            | "analyze-profile"
            | "aquery"
            | "build"
            | "canonicalize-flags"
            | "clean"
            | "common"
            | "config"
            | "coverage"
            | "cquery"
            | "dump"
            | "fetch"
            | "help"
            | "info"
            | "license"
            | "mobile-install"
            | "mod"
            | "print_action"
            | "query"
            | "run"
            | "shutdown"
            | "startup"
            | "sync"
            | "test"
            | "vendor"
            | "version"
    )
}

fn import_arity(cmd: &str) -> Option<usize> {
    match cmd {
        "import" | "try-import" => Some(1),
        "try-import-if-bazel-version" => Some(2),
        _ => None,
    }
}

fn is_space(ch: char) -> bool {
    ch == ' ' || ('\t'..='\r').contains(&ch)
}

struct Word {
    start: usize,
    end: usize,
    text: String,
    /// Source byte offset for each UTF-8 byte in `text`.
    offsets: Vec<usize>,
}

struct Scanner<'a> {
    text: &'a str,
    classes: Vec<Option<TokenClass>>,
    entries: Vec<TreeEntry>,
    configurations: HashSet<String>,
}

impl<'a> Scanner<'a> {
    fn run(text: &'a str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
        let mut s = Self {
            text,
            classes: vec![None; text.len()],
            entries: Vec::new(),
            configurations: HashSet::new(),
        };
        let kept = s.joined();
        let mut from = 0usize;
        for index in 0..=kept.len() {
            if index == kept.len() || text.as_bytes()[kept[index]] == b'\n' {
                s.line(&kept, from, index);
                from = index + 1;
            }
        }
        (s.classes, s.entries)
    }

    fn joined(&mut self) -> Vec<usize> {
        let bytes = self.text.as_bytes();
        let mut first: Vec<usize> = Vec::new();
        let mut iter = self.text.char_indices().peekable();
        while let Some((at, _)) = iter.next() {
            if self.text[at..].starts_with("\\\r\n") {
                self.classes[at] = Some(TokenClass::Punctuation);
                iter.next();
                iter.next();
            } else {
                first.push(at);
            }
        }
        let mut kept = Vec::with_capacity(first.len());
        let mut idx = 0usize;
        while idx < first.len() {
            let at = first[idx];
            if bytes[at] == b'\\'
                && first
                    .get(idx + 1)
                    .is_some_and(|&next_at| bytes[next_at] == b'\n')
            {
                self.classes[at] = Some(TokenClass::Punctuation);
                idx += 2;
            } else {
                kept.push(at);
                idx += 1;
            }
        }
        kept
    }

    fn char_at(&self, at: usize) -> char {
        self.text[at..].chars().next().unwrap_or('\0')
    }

    fn line(&mut self, kept: &[usize], mut from: usize, mut to: usize) {
        let line_end = if to < kept.len() {
            kept[to]
        } else {
            self.text.len()
        };
        while from < to && is_space(self.char_at(kept[from])) {
            from += 1;
        }
        while to > from && is_space(self.char_at(kept[to - 1])) {
            to -= 1;
        }
        if from == to {
            return;
        }
        let mut words: Vec<Word> = Vec::new();
        let mut word: Option<Word> = None;
        let mut quote: Option<char> = None;
        let mut escaped = false;

        let take = |word: &mut Option<Word>, at: usize, ch_len: usize, ch: Option<char>| {
            let w = word.get_or_insert_with(|| Word {
                start: at,
                end: at,
                text: String::new(),
                offsets: Vec::new(),
            });
            w.end = at + ch_len;
            if let Some(c) = ch {
                w.text.push(c);
                for b in 0..ch_len {
                    w.offsets.push(at + b);
                }
            }
        };
        let end_word = |word: &mut Option<Word>, words: &mut Vec<Word>| {
            if let Some(w) = word.take()
                && !w.text.is_empty()
            {
                words.push(w);
            }
        };

        for &at in &kept[from..to] {
            let c = self.char_at(at);
            let ch_len = c.len_utf8();
            if escaped {
                escaped = false;
                take(&mut word, at, ch_len, Some(c));
            } else if c == '\\' {
                escaped = true;
                take(&mut word, at, ch_len, None);
            } else if let Some(q) = quote {
                if c == q {
                    quote = None;
                    take(&mut word, at, ch_len, None);
                } else {
                    take(&mut word, at, ch_len, Some(c));
                }
            } else if matches!(c, ' ' | '\t' | '\r') {
                end_word(&mut word, &mut words);
            } else if c == '#' {
                self.classes[at..line_end].fill(Some(TokenClass::Comment));
                break;
            } else if c == '"' || c == '\'' {
                quote = Some(c);
                take(&mut word, at, ch_len, None);
            } else {
                take(&mut word, at, ch_len, Some(c));
            }
        }
        end_word(&mut word, &mut words);
        let last_at = kept[to - 1];
        let last_end = last_at + self.char_at(last_at).len_utf8();
        self.color(&words, kept[from], last_end);
    }

    fn color(&mut self, words: &[Word], start: usize, end: usize) {
        let Some((command, rest)) = words.split_first() else {
            return;
        };
        let name = command.text.as_str();
        if let Some(imported) = import_arity(name) {
            if rest.len() != imported {
                return;
            }
            let path = &rest[imported - 1];
            self.fill(TokenClass::Keyword, command.start, command.end);
            for w in rest {
                self.fill(TokenClass::String, w.start, w.end);
            }
            self.entries.push(TreeEntry {
                entry: LocatedEntry {
                    kind: StructureKind::Import,
                    label: format!("{name} {}", path.text),
                    name: None,
                    name_offset: None,
                    start_offset: start,
                    end_offset: end,
                    ast_kind: name.to_owned(),
                    meta: None,
                },
                children: Vec::new(),
            });
            return;
        }
        let colon = name.find(':');
        let base_cmd = match colon {
            None => name,
            Some(pos) => &name[..pos],
        };
        if !is_command(base_cmd) {
            return;
        }
        if let Some(pos) = colon {
            let at = command.offsets[pos];
            self.fill(TokenClass::Keyword, command.start, at);
            self.classes[at] = Some(TokenClass::Punctuation);
            self.fill(TokenClass::InterfaceName, at + 1, command.end);
            let configuration = &name[pos + 1..];
            if !configuration.is_empty() && self.configurations.insert(configuration.to_owned()) {
                self.entries.push(TreeEntry {
                    entry: LocatedEntry {
                        kind: StructureKind::Object,
                        label: configuration.to_owned(),
                        name: Some(configuration.to_owned()),
                        name_offset: Some(command.offsets[pos + 1]),
                        start_offset: start,
                        end_offset: end,
                        ast_kind: "configuration".to_owned(),
                        meta: None,
                    },
                    children: Vec::new(),
                });
            }
        } else {
            self.fill(TokenClass::Keyword, command.start, command.end);
        }
        for option in rest {
            self.option(option);
        }
    }

    fn option(&mut self, w: &Word) {
        if let Some(equals) = w.text.find('=')
            && w.text.starts_with('-')
        {
            let at = w.offsets[equals];
            self.fill(TokenClass::PropertyName, w.start, at);
            self.classes[at] = Some(TokenClass::Operator);
            self.fill(TokenClass::String, at + 1, w.end);
            return;
        }
        let cls = if w.text.starts_with('-') {
            TokenClass::PropertyName
        } else {
            TokenClass::String
        };
        self.fill(cls, w.start, w.end);
    }

    fn fill(&mut self, cls: TokenClass, start: usize, end: usize) {
        for slot in &mut self.classes[start..end] {
            if slot.is_none() {
                *slot = Some(cls);
            }
        }
    }
}

pub fn bazelrc_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &Scanner::run(text).0)
}

pub fn bazelrc_document(text: &str) -> Document {
    let (classes, entries) = Scanner::run(text);
    scanned_document(text, &classes, &entries)
}

pub struct BazelrcLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[".bazelrc"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for BazelrcLanguage {
    fn id(&self) -> &str {
        "bazelrc"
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
        bazelrc_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        bazelrc_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, bazelrc_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn bazelrc_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(BazelrcLanguage)).clone()
}
