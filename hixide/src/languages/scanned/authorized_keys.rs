use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn is_key_type(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\A(?:ssh|ecdsa|sk|x509v3)-[A-Za-z0-9_.@+-]+\z").unwrap()
    });
    re.is_match(s)
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\A(?:[^ \t\r"]|"(?:[^"\\]|\\.)*"?)+"#).unwrap())
}

fn option_part_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"([^=,]+)|(=(?:[^,"]|"(?:[^"\\]|\\.)*"?)*)|,"#).unwrap())
}

fn skip_space(line: &str, mut at: usize) -> usize {
    let bytes = line.as_bytes();
    while at < bytes.len() && (bytes[at] == b' ' || bytes[at] == b'\t') {
        at += 1;
    }
    at
}

fn word_at(line: &str, offset: usize) -> &str {
    match word_re().find(&line[offset..]) {
        Some(m) => &line[offset..offset + m.end()],
        None => "",
    }
}

fn color_options(classes: &mut [Option<TokenClass>], options: &str, at: usize) {
    for caps in option_part_re().captures_iter(options) {
        let m = caps.get(0).unwrap();
        let start = at + m.start();
        let end = at + m.end();
        if caps.get(1).is_some() {
            classes[start..end].fill(Some(TokenClass::PropertyName));
        } else if caps.get(2).is_some() {
            classes[start] = Some(TokenClass::Operator);
            classes[start + 1..end].fill(Some(TokenClass::String));
        } else {
            classes[start] = Some(TokenClass::Punctuation);
        }
    }
}

fn scan(text: &str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
    let mut classes = vec![None; text.len()];
    let mut entries = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    loop {
        let end = bytes[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |rel| start + rel);
        let raw_line = &text[start..end];
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let mut offset = skip_space(line, 0);
        if offset < line.len() {
            if line.as_bytes()[offset] == b'#' {
                classes[start + offset..start + line.len()].fill(Some(TokenClass::Comment));
            } else {
                let first_offset = offset;
                let first = word_at(line, offset);
                let mut valid = true;
                if !is_key_type(first) {
                    offset = skip_space(line, offset + first.len());
                    if !is_key_type(word_at(line, offset)) {
                        valid = false;
                    } else {
                        color_options(&mut classes, first, start + first_offset);
                    }
                }
                if valid {
                    let key_type = word_at(line, offset);
                    classes[start + offset..start + offset + key_type.len()]
                        .fill(Some(TokenClass::TypeName));
                    offset = skip_space(line, offset + key_type.len());
                    let data = word_at(line, offset);
                    classes[start + offset..start + offset + data.len()]
                        .fill(Some(TokenClass::String));
                    offset = skip_space(line, offset + data.len());
                    let comment = line[offset..].trim_end();
                    classes[start + offset..start + offset + comment.len()]
                        .fill(Some(TokenClass::Comment));
                    let label = if comment.is_empty() {
                        key_type.to_owned()
                    } else {
                        comment.to_owned()
                    };
                    entries.push(TreeEntry {
                        entry: LocatedEntry {
                            kind: StructureKind::Variable,
                            label,
                            name: None,
                            name_offset: None,
                            start_offset: start + first_offset,
                            end_offset: start + line.len(),
                            ast_kind: "key".to_owned(),
                            meta: None,
                        },
                        children: Vec::new(),
                    });
                }
            }
        }
        if end >= bytes.len() {
            break;
        }
        start = end + 1;
    }
    (classes, entries)
}

pub fn authorized_keys_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &scan(text).0)
}

pub fn authorized_keys_document(text: &str) -> Document {
    let (classes, entries) = scan(text);
    scanned_document(text, &classes, &entries)
}

pub struct AuthorizedKeysLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[".pub"],
    filenames: &["authorized_keys", "authorized_keys2"],
    filename_patterns: &[r"[_.-]authorized_keys2?$"],
    aliases: &["ssh-authorized-keys", "ssh-public-key"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for AuthorizedKeysLanguage {
    fn id(&self) -> &str {
        "authorized-keys"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        authorized_keys_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        authorized_keys_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, authorized_keys_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn authorized_keys_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(AuthorizedKeysLanguage)).clone()
}
