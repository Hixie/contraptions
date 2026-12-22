use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, SharedExtension,
};
use crate::model::{Document, Line, StructureNode, TokenClass};

#[derive(Debug, Clone, Copy)]
pub struct TableDialect {
    pub separator: Option<u8>,
    pub quoted: bool,
    pub comment_starts: &'static [u8],
}

const CSV: TableDialect = TableDialect {
    separator: Some(b','),
    quoted: true,
    comment_starts: b"",
};

const TSV: TableDialect = TableDialect {
    separator: Some(b'\t'),
    quoted: false,
    comment_starts: b"#",
};

const DAT: TableDialect = TableDialect {
    separator: None,
    quoted: false,
    comment_starts: b"#%",
};

pub fn reads_as_number(field: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\A[ \t]*[-+]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][-+]?\d+)?[ \t]*\z").unwrap()
    });
    re.is_match(field)
}

fn is_blank_field(field: &str) -> bool {
    field.as_bytes().iter().all(|&b| b == b' ' || b == b'\t')
}

fn table_classes(text: &str, dialect: TableDialect) -> Vec<Option<TokenClass>> {
    let mut classes = vec![None; text.len()];
    let bytes = text.as_bytes();
    let skip_space = |mut at: usize| -> usize {
        while at < bytes.len() && (bytes[at] == b' ' || bytes[at] == b'\t') {
            at += 1;
        }
        at
    };
    let unquoted_end = |mut at: usize| -> usize {
        while at < bytes.len() {
            let b = bytes[at];
            if b == b'\n' || Some(b) == dialect.separator {
                break;
            }
            if dialect.separator.is_none() && (b == b' ' || b == b'\t') {
                break;
            }
            at += 1;
        }
        at
    };
    let quoted_end = |at: usize| -> usize {
        let mut from = at + 1;
        loop {
            let Some(rel) = bytes[from..].iter().position(|&b| b == b'"') else {
                return bytes.len();
            };
            let close = from + rel;
            if bytes.get(close + 1) != Some(&b'"') {
                return close + 1;
            }
            from = close + 2;
        }
    };

    let mut at = 0usize;
    while at < bytes.len() {
        let first = if dialect.separator.is_none() {
            skip_space(at)
        } else {
            at
        };
        if first < bytes.len() && dialect.comment_starts.contains(&bytes[first]) {
            let end = bytes[first..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |rel| first + rel);
            classes[first..end].fill(Some(TokenClass::Comment));
            at = if end < bytes.len() { end + 1 } else { bytes.len() };
            continue;
        }
        at = first;
        loop {
            let start = at;
            let is_quoted = dialect.quoted && bytes.get(start) == Some(&b'"');
            let end = unquoted_end(if is_quoted { quoted_end(start) } else { start });
            let field_end = if end > start
                && bytes[end - 1] == b'\r'
                && (end == bytes.len() || bytes[end] == b'\n')
            {
                end - 1
            } else {
                end
            };
            let field = &text[start..field_end];
            if is_quoted || !is_blank_field(field) {
                let cls = if !is_quoted && reads_as_number(field) {
                    TokenClass::Number
                } else {
                    TokenClass::String
                };
                classes[start..field_end].fill(Some(cls));
            }
            if end >= bytes.len() {
                return classes;
            }
            if bytes[end] == b'\n' {
                at = end + 1;
                break;
            }
            if dialect.separator.is_none() {
                at = skip_space(end);
                if bytes.get(at) == Some(&b'\n') {
                    at += 1;
                    break;
                }
                if at >= bytes.len() {
                    return classes;
                }
            } else {
                classes[end] = Some(TokenClass::Punctuation);
                at = end + 1;
            }
        }
    }
    classes
}

pub fn table_lines(text: &str, dialect: TableDialect) -> Vec<Line> {
    lines_from_classes(text, &table_classes(text, dialect))
}

pub fn table_document(text: &str, dialect: TableDialect) -> Document {
    Document {
        text: Arc::from(text),
        lines: table_lines(text, dialect),
        structure: Vec::new(),
        flat_structure: Vec::new(),
        definitions: HashMap::new(),
    }
}

fn opens_with_numeric_row(text: &str) -> bool {
    let bytes = text.as_bytes();
    let is_space = |at: usize| matches!(bytes.get(at), Some(b' ' | b'\t'));
    let mut content_lines = 0usize;
    let mut at = 0usize;
    while at < bytes.len() && content_lines < 2 {
        let end = bytes[at..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |rel| at + rel);
        let line_end = if end > at && bytes[end - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        while at < line_end && is_space(at) {
            at += 1;
        }
        if at == line_end || DAT.comment_starts.contains(&bytes[at]) {
            at = if end < bytes.len() { end + 1 } else { bytes.len() };
            continue;
        }
        content_lines += 1;
        let mut numbers = 0usize;
        let mut field = at;
        while field < line_end {
            while at < line_end && !is_space(at) {
                at += 1;
            }
            if !reads_as_number(&text[field..at]) {
                numbers = 0;
                break;
            }
            numbers += 1;
            while at < line_end && is_space(at) {
                at += 1;
            }
            field = at;
        }
        if numbers >= 2 {
            return true;
        }
        at = if end < bytes.len() { end + 1 } else { bytes.len() };
    }
    false
}

struct TableLang {
    id: &'static str,
    dialect: TableDialect,
    inert_comments: bool,
    meta: &'static LanguageMetadata,
}

impl Language for TableLang {
    fn id(&self) -> &str {
        self.id
    }

    fn metadata(&self) -> &LanguageMetadata {
        self.meta
    }

    fn comment_lines_are_inert(&self) -> bool {
        self.inert_comments
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        self.dialect.quoted
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        table_document(text, self.dialect)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        table_lines(text, self.dialect)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        let dialect = self.dialect;
        Box::new(RecoloringHighlighter::new(text, move |s| {
            table_lines(s, dialect)
        }))
    }

    fn hunk_structure(&self, _ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        Vec::new()
    }
}

static CSV_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".csv"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

static TSV_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".tsv"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

static DAT_META: LanguageMetadata = LanguageMetadata {
    extensions: &[],
    filenames: &[],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[SharedExtension {
        extension: ".dat",
        content: opens_with_numeric_row,
    }],
};

pub fn csv_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| {
        Arc::new(TableLang {
            id: "csv",
            dialect: CSV,
            inert_comments: false,
            meta: &CSV_META,
        })
    })
    .clone()
}

pub fn tsv_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| {
        Arc::new(TableLang {
            id: "tsv",
            dialect: TSV,
            inert_comments: false,
            meta: &TSV_META,
        })
    })
    .clone()
}

pub fn dat_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| {
        Arc::new(TableLang {
            id: "dat",
            dialect: DAT,
            inert_comments: true,
            meta: &DAT_META,
        })
    })
    .clone()
}
