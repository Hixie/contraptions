use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::glob::{GlobSyntax, color_glob};
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

const MACRO_PREFIX: &str = "[attr]";
const MAX_LINE_BYTES: usize = 2048;

fn is_blank_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r')
}

fn is_valid_attr_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with("builtin_") {
        return false;
    }
    let bytes = name.as_bytes();
    let first_ok = bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_' || bytes[0] == b'.';
    first_ok
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn attribute_name_end(text: &str, start: usize, end: usize) -> Option<usize> {
    let word = &text[start..end];
    let name_end = word.find('=').unwrap_or(word.len());
    let name_start = usize::from(word.starts_with('-') || word.starts_with('!'));
    is_valid_attr_name(&word[name_start..name_end]).then_some(start + name_end)
}

enum DecodedPattern<'a> {
    Plain {
        chars: &'a str,
        start: usize,
        end: usize,
    },
    Quoted {
        chars: String,
        end: usize,
        /// Source byte offset for each `char` in `chars`, plus the pattern content end offset.
        char_offsets: Vec<usize>,
    },
}

impl DecodedPattern<'_> {
    fn chars_str(&self) -> &str {
        match self {
            Self::Plain { chars, .. } => chars,
            Self::Quoted { chars, .. } => chars,
        }
    }

    fn end(&self) -> usize {
        match self {
            Self::Plain { end, .. } | Self::Quoted { end, .. } => *end,
        }
    }

    fn source_offset_of_byte(&self, byte_idx_in_chars: usize) -> usize {
        match self {
            Self::Plain { start, .. } => *start + byte_idx_in_chars,
            Self::Quoted {
                chars,
                char_offsets,
                ..
            } => {
                let char_idx = chars[..byte_idx_in_chars].chars().count();
                char_offsets[char_idx]
            }
        }
    }
}

struct MacroInfo {
    name: String,
    start: usize,
    end: usize,
}

fn macro_name(pattern: &DecodedPattern<'_>) -> Option<MacroInfo> {
    let chars = pattern.chars_str();
    if !chars.starts_with(MACRO_PREFIX) || chars.len() == MACRO_PREFIX.len() {
        return None;
    }
    let bytes = chars.as_bytes();
    let mut start = MACRO_PREFIX.len();
    while start < bytes.len() && matches!(bytes[start], b' ' | b'\t' | b'\r' | b'\n') {
        start += 1;
    }
    let mut end = start;
    while end < bytes.len() && !matches!(bytes[end], b' ' | b'\t' | b'\r' | b'\n') {
        end += 1;
    }
    Some(MacroInfo {
        name: chars[start..end].to_owned(),
        start,
        end,
    })
}

fn parse_quoted_pattern(text: &str, start: usize) -> Option<DecodedPattern<'static>> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut raw_bytes: Vec<u8> = Vec::new();
    let mut byte_offsets: Vec<usize> = Vec::new();
    let mut at = start + 1;
    while at < bytes.len() && bytes[at] != b'\n' {
        let b = bytes[at];
        if b == b'"' {
            let trailing_offset = if let Some(nul_idx) = raw_bytes.iter().position(|&x| x == 0) {
                let nul_offset = byte_offsets[nul_idx];
                raw_bytes.truncate(nul_idx);
                byte_offsets.truncate(nul_idx);
                nul_offset
            } else {
                at
            };
            let mut chars = String::new();
            let mut char_offsets = Vec::new();
            let mut idx = 0usize;
            while idx < raw_bytes.len() {
                match std::str::from_utf8(&raw_bytes[idx..]) {
                    Ok(valid) => {
                        for (rel, ch) in valid.char_indices() {
                            char_offsets.push(byte_offsets[idx + rel]);
                            chars.push(ch);
                        }
                        break;
                    }
                    Err(err) => {
                        let up_to = err.valid_up_to();
                        if up_to > 0 {
                            let valid = &raw_bytes[idx..idx + up_to];
                            let valid_str = std::str::from_utf8(valid).unwrap_or("");
                            for (rel, ch) in valid_str.char_indices() {
                                char_offsets.push(byte_offsets[idx + rel]);
                                chars.push(ch);
                            }
                            idx += up_to;
                        }
                        let skip = err.error_len().unwrap_or(1).max(1);
                        char_offsets.push(byte_offsets[idx]);
                        chars.push('\u{FFFD}');
                        idx = (idx + skip).min(raw_bytes.len());
                    }
                }
            }
            char_offsets.push(trailing_offset);
            return Some(DecodedPattern::Quoted {
                chars,
                end: at + 1,
                char_offsets,
            });
        }
        if b != b'\\' {
            raw_bytes.push(b);
            byte_offsets.push(at);
            at += 1;
            continue;
        }
        let esc = *bytes.get(at + 1)?;
        let (decoded_byte, consumed) = match esc {
            b'a' => (0x07, 2),
            b'b' => (0x08, 2),
            b'f' => (0x0c, 2),
            b'n' => (b'\n', 2),
            b'r' => (b'\r', 2),
            b't' => (b'\t', 2),
            b'v' => (0x0b, 2),
            b'\\' => (b'\\', 2),
            b'"' => (b'"', 2),
            b'0'..=b'3' => {
                let d1 = *bytes.get(at + 2)?;
                let d2 = *bytes.get(at + 3)?;
                if (b'0'..=b'7').contains(&d1) && (b'0'..=b'7').contains(&d2) {
                    ((esc - b'0') * 64 + (d1 - b'0') * 8 + (d2 - b'0'), 4)
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        raw_bytes.push(decoded_byte);
        byte_offsets.push(at);
        at += consumed;
    }
    None
}

fn scan(text: &str) -> (Vec<Option<TokenClass>>, Vec<TreeEntry>) {
    let mut classes = vec![None; text.len()];
    let mut entries = Vec::new();
    let bytes = text.as_bytes();

    let skip_blanks = |mut at: usize, limit: usize| -> usize {
        while at < limit && is_blank_byte(bytes[at]) {
            at += 1;
        }
        at
    };
    let skip_word = |mut at: usize, limit: usize| -> usize {
        while at < limit && !is_blank_byte(bytes[at]) && bytes[at] != b'\n' {
            at += 1;
        }
        at
    };

    let mut start = 0usize;
    loop {
        let end = bytes[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |rel| start + rel);
        let first = skip_blanks(start, end);
        if first < end {
            if bytes[first] == b'#' {
                classes[first..end].fill(Some(TokenClass::Comment));
            } else {
                let line_no_cr = if end < bytes.len() && end > start && bytes[end - 1] == b'\r' {
                    end - 1
                } else {
                    end
                };
                if line_no_cr - start < MAX_LINE_BYTES {
                    let pattern = parse_quoted_pattern(text, first).unwrap_or_else(|| {
                        let pat_end = skip_word(first, end);
                        DecodedPattern::Plain {
                            chars: &text[first..pat_end],
                            start: first,
                            end: pat_end,
                        }
                    });
                    let pattern_end = pattern.end();
                    let mut attributes = Vec::new();
                    let mut last = pattern_end;
                    let mut at = skip_blanks(last, end);
                    while at < end {
                        last = skip_word(at, end);
                        attributes.push((at, last));
                        at = skip_blanks(last, end);
                    }
                    let mac = macro_name(&pattern);
                    let accepted = match &mac {
                        None => !pattern.chars_str().starts_with('!'),
                        Some(m) => is_valid_attr_name(&m.name),
                    } && attributes
                        .iter()
                        .all(|&(from, to)| attribute_name_end(text, from, to).is_some());

                    if accepted {
                        for &(from, to) in &attributes {
                            let name_end = attribute_name_end(text, from, to).unwrap();
                            let prefixed = matches!(bytes[from], b'-' | b'!');
                            if prefixed {
                                classes[from] = Some(TokenClass::Operator);
                            }
                            let name_start = if prefixed { from + 1 } else { from };
                            classes[name_start..name_end].fill(Some(TokenClass::PropertyName));
                            if name_end < to && !prefixed {
                                classes[name_end] = Some(TokenClass::Operator);
                                classes[name_end + 1..to].fill(Some(TokenClass::String));
                            }
                        }

                        let label = text[first..pattern_end].to_owned();
                        if let Some(m) = mac {
                            let name_offset = pattern.source_offset_of_byte(m.start);
                            let prefix_start = pattern.source_offset_of_byte(0);
                            let prefix_end = pattern.source_offset_of_byte(MACRO_PREFIX.len());
                            let name_end = pattern.source_offset_of_byte(m.end);
                            classes[first..pattern_end].fill(Some(TokenClass::String));
                            classes[prefix_start..prefix_end].fill(Some(TokenClass::Keyword));
                            classes[name_offset..name_end].fill(Some(TokenClass::FunctionName));
                            entries.push(TreeEntry {
                                entry: LocatedEntry {
                                    kind: StructureKind::Function,
                                    label,
                                    name: Some(m.name),
                                    name_offset: Some(name_offset),
                                    start_offset: first,
                                    end_offset: last,
                                    ast_kind: "macro".to_owned(),
                                    meta: None,
                                },
                                children: Vec::new(),
                            });
                        } else {
                            match &pattern {
                                DecodedPattern::Plain { start: s, end: e, .. } => {
                                    color_glob(text, &mut classes, *s, *e, GlobSyntax::Git);
                                }
                                DecodedPattern::Quoted {
                                    chars,
                                    end: e,
                                    char_offsets,
                                } => {
                                    let mut sub = vec![None; chars.len()];
                                    color_glob(chars, &mut sub, 0, chars.len(), GlobSyntax::Git);
                                    classes[first..*e].fill(Some(TokenClass::String));
                                    for (char_idx, (byte_pos, _)) in
                                        chars.char_indices().enumerate()
                                    {
                                        let from = char_offsets[char_idx];
                                        let to = char_offsets[char_idx + 1];
                                        classes[from..to].fill(sub[byte_pos]);
                                    }
                                }
                            }
                            entries.push(TreeEntry {
                                entry: LocatedEntry {
                                    kind: StructureKind::Object,
                                    label,
                                    name: None,
                                    name_offset: None,
                                    start_offset: first,
                                    end_offset: last,
                                    ast_kind: "pattern".to_owned(),
                                    meta: None,
                                },
                                children: Vec::new(),
                            });
                        }
                    }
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

pub fn gitattributes_lines(text: &str) -> Vec<Line> {
    lines_from_classes(text, &scan(text).0)
}

pub fn gitattributes_document(text: &str) -> Document {
    let (classes, entries) = scan(text);
    scanned_document(text, &classes, &entries)
}

pub struct GitAttributesLanguage;

static META: LanguageMetadata = LanguageMetadata {
    extensions: &[],
    filenames: &[".gitattributes"],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for GitAttributesLanguage {
    fn id(&self) -> &str {
        "gitattributes"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        gitattributes_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        gitattributes_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, gitattributes_lines))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn gitattributes_language() -> Arc<dyn Language> {
    static LANG: OnceLock<Arc<dyn Language>> = OnceLock::new();
    LANG.get_or_init(|| Arc::new(GitAttributesLanguage)).clone()
}
