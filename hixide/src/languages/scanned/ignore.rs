use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::glob::{GlobSyntax, color_glob};
use crate::languages::scanned::common::next_char_boundary;
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureNode, TokenClass};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreDialect {
    Git,
    Docker,
    Bazel,
}

fn is_go_space(ch: char) -> bool {
    matches!(
        ch,
        '\t'..='\r'
            | ' '
            | '\u{85}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
    )
}

fn skip_docker_space(
    text: &str,
    classes: &mut [Option<TokenClass>],
    mut at: usize,
    stop: usize,
) -> usize {
    while at < stop {
        let Some(ch) = text[at..stop].chars().next() else {
            break;
        };
        if !is_go_space(ch) {
            break;
        }
        let next = at + ch.len_utf8();
        classes[at..next].fill(Some(TokenClass::Whitespace));
        at = next;
    }
    at
}

fn scan_pattern(
    text: &str,
    classes: &mut [Option<TokenClass>],
    start: usize,
    stop: usize,
    docker: bool,
) {
    let bytes = text.as_bytes();
    let mut at = start;
    if docker {
        at = skip_docker_space(text, classes, at, stop);
    }
    if at < stop && bytes[at] == b'!' {
        classes[at] = Some(TokenClass::Operator);
        at += 1;
        if docker {
            at = skip_docker_space(text, classes, at, stop);
        }
    }
    let mut end = at;
    let mut scan = at;
    while scan < stop {
        let ch = text[scan..stop].chars().next().unwrap_or('\0');
        let escape = ch == '\\' && !docker;
        if escape {
            scan = if scan + 1 < stop {
                next_char_boundary(text, scan + 1).min(stop)
            } else {
                stop
            };
            end = scan;
        } else {
            scan += ch.len_utf8();
            let trimmed = if docker { is_go_space(ch) } else { ch == ' ' };
            if !trimmed {
                end = scan;
            }
        }
    }
    if docker && end < stop {
        classes[end..stop].fill(Some(TokenClass::Whitespace));
    }
    let syntax = if docker {
        GlobSyntax::Go
    } else {
        GlobSyntax::Git
    };
    color_glob(text, classes, at, end, syntax);
}

fn ignore_classes(text: &str, dialect: IgnoreDialect) -> Vec<Option<TokenClass>> {
    let mut classes = vec![None; text.len()];
    let bytes = text.as_bytes();
    if dialect == IgnoreDialect::Bazel {
        let mut comment = false;
        let mut at = 0usize;
        while at < bytes.len() {
            let b = bytes[at];
            if b == b'\r' || b == b'\n' {
                at += 1;
                continue;
            }
            if at == 0 || bytes[at - 1] == b'\r' || bytes[at - 1] == b'\n' {
                comment = b == b'#';
            }
            let next = next_char_boundary(text, at);
            let cls = if comment {
                TokenClass::Comment
            } else if b == b'/' {
                TokenClass::Punctuation
            } else {
                TokenClass::String
            };
            classes[at..next].fill(Some(cls));
            at = next;
        }
        return classes;
    }

    let mut start = 0usize;
    loop {
        let end = bytes[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |rel| start + rel);
        let stop = if end > start && bytes[end - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        if start < stop && bytes[start] == b'#' {
            classes[start..stop].fill(Some(TokenClass::Comment));
        } else {
            scan_pattern(text, &mut classes, start, stop, dialect == IgnoreDialect::Docker);
        }
        if end >= bytes.len() {
            break;
        }
        start = end + 1;
    }
    classes
}

pub fn ignore_lines(text: &str, dialect: IgnoreDialect) -> Vec<Line> {
    lines_from_classes(text, &ignore_classes(text, dialect))
}

pub fn ignore_document(text: &str, dialect: IgnoreDialect) -> Document {
    Document {
        text: Arc::from(text),
        lines: ignore_lines(text, dialect),
        structure: Vec::new(),
        flat_structure: Vec::new(),
        definitions: HashMap::new(),
    }
}

struct IgnoreLang {
    id: &'static str,
    dialect: IgnoreDialect,
    meta: &'static LanguageMetadata,
}

impl Language for IgnoreLang {
    fn id(&self) -> &str {
        self.id
    }

    fn metadata(&self) -> &LanguageMetadata {
        self.meta
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        ignore_document(text, self.dialect)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        ignore_lines(text, self.dialect)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        let dialect = self.dialect;
        Box::new(RecoloringHighlighter::new(text, move |s| {
            ignore_lines(s, dialect)
        }))
    }

    fn hunk_structure(&self, _ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        Vec::new()
    }
}

static GITIGNORE_META: LanguageMetadata = LanguageMetadata {
    extensions: &[],
    filenames: &[".gitignore", ".denoignore", ".worktreeinclude"],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

static DOCKERIGNORE_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".dockerignore", ".containerignore"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

static BAZELIGNORE_META: LanguageMetadata = LanguageMetadata {
    extensions: &[],
    filenames: &[".bazelignore"],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

pub fn gitignore_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| {
        Arc::new(IgnoreLang {
            id: "gitignore",
            dialect: IgnoreDialect::Git,
            meta: &GITIGNORE_META,
        })
    })
    .clone()
}

pub fn dockerignore_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| {
        Arc::new(IgnoreLang {
            id: "dockerignore",
            dialect: IgnoreDialect::Docker,
            meta: &DOCKERIGNORE_META,
        })
    })
    .clone()
}

pub fn bazelignore_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| {
        Arc::new(IgnoreLang {
            id: "bazelignore",
            dialect: IgnoreDialect::Bazel,
            meta: &BAZELIGNORE_META,
        })
    })
    .clone()
}
