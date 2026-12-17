use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::classes::RecoloringHighlighter;
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, SharedExtension,
};
use crate::lines::{CodePointColumns, compute_line_starts, line_index_of};
use crate::model::{
    Definition, Document, Line, Span, StructureKind, StructureNode, TokenClass, flatten_structure,
};

const MAX_STRUCTURE_DEPTH: usize = 2048;

#[derive(Debug, Clone, Copy)]
struct Token {
    start: usize,
    end: usize,
    cls: TokenClass,
    depth: Option<usize>,
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

fn is_digit(b: u8) -> bool {
    b.is_ascii_digit()
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphabetic()
}

fn tokenize(text: &str, isolate_lines: bool) -> Vec<Token> {
    if !isolate_lines {
        return tokenize_range(text, 0, text.len());
    }
    let mut toks = Vec::new();
    let mut start = 0usize;
    while start < text.len() {
        let newline = text[start..].find('\n').map(|rel| start + rel);
        let end = newline.unwrap_or(text.len());
        toks.extend(tokenize_range(text, start, end));
        let Some(nl) = newline else {
            break;
        };
        toks.push(Token {
            start: nl,
            end: nl + 1,
            cls: TokenClass::Whitespace,
            depth: None,
        });
        start = nl + 1;
    }
    toks
}

fn tokenize_range(text: &str, start: usize, end: usize) -> Vec<Token> {
    let bytes = text.as_bytes();
    let mut toks = Vec::new();
    let mut i = start;
    let mut depth = 0usize;

    while i < end {
        let b = bytes[i];
        if is_ws(b) {
            let mut j = i + 1;
            while j < end && is_ws(bytes[j]) {
                j += 1;
            }
            toks.push(Token {
                start: i,
                end: j,
                cls: TokenClass::Whitespace,
                depth: None,
            });
            i = j;
        } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'/' {
            let mut j = i + 2;
            while j < end && bytes[j] != b'\n' {
                j += 1;
            }
            toks.push(Token {
                start: i,
                end: j,
                cls: TokenClass::Comment,
                depth: None,
            });
            i = j;
        } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'*' {
            let mut j = i + 2;
            while j < end && !(bytes[j] == b'*' && j + 1 < end && bytes[j + 1] == b'/') {
                j += 1;
            }
            j = end.min(j + 2);
            toks.push(Token {
                start: i,
                end: j,
                cls: TokenClass::Comment,
                depth: None,
            });
            i = j;
        } else if b == b'"' {
            let string_end = scan_string(text, i, end);
            let cls = if next_significant_is(bytes, string_end, end, b':') {
                TokenClass::PropertyName
            } else {
                TokenClass::String
            };
            toks.push(Token {
                start: i,
                end: string_end,
                cls,
                depth: None,
            });
            i = string_end;
        } else if b == b'-' || is_digit(b) {
            let number_end = scan_number(bytes, i, end);
            toks.push(Token {
                start: i,
                end: number_end,
                cls: TokenClass::Number,
                depth: None,
            });
            i = number_end;
        } else if b == b'{' || b == b'[' {
            toks.push(Token {
                start: i,
                end: i + 1,
                cls: TokenClass::Bracket,
                depth: Some(depth),
            });
            depth += 1;
            i += 1;
        } else if b == b'}' || b == b']' {
            depth = depth.saturating_sub(1);
            toks.push(Token {
                start: i,
                end: i + 1,
                cls: TokenClass::Bracket,
                depth: Some(depth),
            });
            i += 1;
        } else if b == b':' || b == b',' {
            toks.push(Token {
                start: i,
                end: i + 1,
                cls: TokenClass::Punctuation,
                depth: None,
            });
            i += 1;
        } else if is_word_byte(b) {
            let mut j = i + 1;
            while j < end && is_word_byte(bytes[j]) {
                j += 1;
            }
            let cls = match &text[i..j] {
                "true" | "false" => TokenClass::Boolean,
                "null" => TokenClass::Keyword,
                _ => TokenClass::Plain,
            };
            toks.push(Token {
                start: i,
                end: j,
                cls,
                depth: None,
            });
            i = j;
        } else {
            let ch_len = text[i..end].chars().next().map_or(1, char::len_utf8);
            toks.push(Token {
                start: i,
                end: i + ch_len,
                cls: TokenClass::Plain,
                depth: None,
            });
            i += ch_len;
        }
    }
    toks
}

fn scan_string(text: &str, start: usize, end: usize) -> usize {
    let bytes = text.as_bytes();
    let mut j = start + 1;
    while j < end && bytes[j] != b'"' {
        if bytes[j] == b'\\' {
            j += 1;
            if j < end {
                j += text[j..end].chars().next().map_or(1, char::len_utf8);
            }
        } else {
            j += text[j..end].chars().next().map_or(1, char::len_utf8);
        }
    }
    end.min(j + 1)
}

fn scan_number(bytes: &[u8], start: usize, end: usize) -> usize {
    let mut j = start;
    if j < end && bytes[j] == b'-' {
        j += 1;
    }
    while j < end && is_digit(bytes[j]) {
        j += 1;
    }
    if j < end && bytes[j] == b'.' {
        j += 1;
        while j < end && is_digit(bytes[j]) {
            j += 1;
        }
    }
    if j < end && (bytes[j] == b'e' || bytes[j] == b'E') {
        j += 1;
        if j < end && (bytes[j] == b'+' || bytes[j] == b'-') {
            j += 1;
        }
        while j < end && is_digit(bytes[j]) {
            j += 1;
        }
    }
    j
}

fn next_significant_is(bytes: &[u8], from: usize, end: usize, target: u8) -> bool {
    let mut i = from;
    while i < end {
        let b = bytes[i];
        if is_ws(b) {
            i += 1;
        } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'/' {
            i += 2;
            while i < end && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'*' {
            i += 2;
            while i < end && !(bytes[i] == b'*' && i + 1 < end && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = end.min(i + 2);
        } else {
            return b == target;
        }
    }
    false
}

fn highlight_lines_inner(text: &str, isolate_lines: bool) -> Vec<Line> {
    let line_starts = compute_line_starts(text);
    let raw_lines: Vec<&str> = text.split('\n').collect();
    let mut spans: Vec<Vec<Span>> = vec![Vec::new(); raw_lines.len()];
    let mut cols: Vec<usize> = vec![0; raw_lines.len()];

    for tok in tokenize(text, isolate_lines) {
        let mut pos = tok.start;
        let mut li = line_index_of(&line_starts, pos);
        while pos < tok.end && li < raw_lines.len() {
            let line_end = if li + 1 < line_starts.len() {
                line_starts[li + 1] - 1
            } else {
                text.len()
            };
            let seg_end = tok.end.min(line_end);
            if seg_end > pos || (line_starts[li] == line_end && tok.cls.is_comment()) {
                let seg_text = &text[pos..seg_end];
                let span = match tok.depth {
                    Some(d) => {
                        let mut s = Span::simple(cols[li], seg_text, tok.cls);
                        s.bracket_depth = Some(d);
                        s
                    }
                    None => Span::simple(cols[li], seg_text, tok.cls),
                };
                cols[li] += seg_text.chars().count();
                spans[li].push(span);
            }
            if seg_end < tok.end {
                li += 1;
                pos = line_starts.get(li).copied().unwrap_or(tok.end);
            } else {
                pos = seg_end;
            }
        }
    }

    raw_lines
        .into_iter()
        .zip(spans)
        .map(|(t, sp)| Line::with_spans(t, sp))
        .collect()
}

pub fn json_highlight_lines(text: &str) -> Vec<Line> {
    highlight_lines_inner(text, false)
}

pub fn json_lines_highlight_lines(text: &str) -> Vec<Line> {
    highlight_lines_inner(text, true)
}

pub fn create_json_highlighter(initial: &str) -> Box<dyn Highlighter> {
    Box::new(RecoloringHighlighter::new(initial, json_highlight_lines))
}

pub fn create_json_lines_highlighter(initial: &str) -> Box<dyn Highlighter> {
    Box::new(RecoloringHighlighter::new(
        initial,
        json_lines_highlight_lines,
    ))
}

pub fn json_document(text: &str) -> Document {
    let lines = json_highlight_lines(text);
    let mut definitions = HashMap::new();
    let structure = match build_structure(text, &mut definitions) {
        Ok(nodes) => nodes,
        Err(()) => {
            definitions.clear();
            Vec::new()
        }
    };
    let flat_structure = flatten_structure(&structure);
    Document {
        text: text.to_owned(),
        lines,
        structure,
        flat_structure,
        definitions,
    }
}

pub fn json_lines_document(text: &str) -> Document {
    let lines = json_lines_highlight_lines(text);
    let record_count = text
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .count();
    if record_count == 1 {
        let mut doc = json_document(text);
        doc.lines = lines;
        return doc;
    }
    Document {
        text: text.to_owned(),
        lines,
        structure: Vec::new(),
        flat_structure: Vec::new(),
        definitions: HashMap::new(),
    }
}

struct StructCtx<'a> {
    line_starts: Vec<usize>,
    columns: CodePointColumns,
    definitions: &'a mut HashMap<String, Vec<Definition>>,
}

impl StructCtx<'_> {
    fn pos_at(&self, offset: usize) -> (usize, usize) {
        let line = line_index_of(&self.line_starts, offset);
        (line, self.columns.column_of(line, offset))
    }

    #[allow(clippy::too_many_arguments)]
    fn make_node(
        &mut self,
        kind: StructureKind,
        name: String,
        name_offset: usize,
        start_offset: usize,
        end_offset: usize,
        depth: usize,
        children: Vec<StructureNode>,
    ) -> StructureNode {
        let (start_line, start_col) = self.pos_at(start_offset);
        let (end_line, end_col) = self.pos_at(end_offset);
        self.definitions
            .entry(name.clone())
            .or_default()
            .push(Definition {
                name: name.clone(),
                kind,
                start_line,
                end_line,
                start_offset,
                end_offset,
            });
        StructureNode {
            kind,
            label: name.clone(),
            name: Some(name),
            name_offset: Some(name_offset),
            start_line,
            end_line,
            start_col,
            end_col,
            start_offset,
            end_offset,
            depth,
            children,
            meta: None,
            ast_kinds: Vec::new(),
        }
    }
}

fn is_punct(tok: &Token, bytes: &[u8], ch: u8) -> bool {
    tok.cls == TokenClass::Punctuation && bytes.get(tok.start) == Some(&ch)
}

fn unquote(raw: &str) -> &str {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        &raw[1..raw.len() - 1]
    } else {
        raw
    }
}

fn build_structure(
    text: &str,
    definitions: &mut HashMap<String, Vec<Definition>>,
) -> Result<Vec<StructureNode>, ()> {
    let toks: Vec<Token> = tokenize(text, false)
        .into_iter()
        .filter(|t| !matches!(t.cls, TokenClass::Whitespace | TokenClass::Comment))
        .collect();
    if toks.is_empty() {
        return Ok(Vec::new());
    }

    let bytes = text.as_bytes();
    let line_starts = compute_line_starts(text);
    let columns = CodePointColumns::new(text, line_starts.clone());
    let mut ctx = StructCtx {
        line_starts,
        columns,
        definitions,
    };

    enum Frame {
        Object {
            open_start: usize,
            open_end: usize,
            depth: usize,
            members: Vec<StructureNode>,
            pending_key: Option<(String, usize, usize)>,
        },
        Array {
            open_start: usize,
            open_end: usize,
            depth: usize,
            index: usize,
            elements: Vec<StructureNode>,
        },
    }

    let mut frames: Vec<Frame> = Vec::new();
    let mut cur_i: usize;

    let first = &toks[0];
    if first.cls == TokenClass::Bracket && bytes[first.start] == b'{' {
        frames.push(Frame::Object {
            open_start: first.start,
            open_end: first.end,
            depth: 0,
            members: Vec::new(),
            pending_key: None,
        });
        cur_i = 1;
    } else if first.cls == TokenClass::Bracket && bytes[first.start] == b'[' {
        frames.push(Frame::Array {
            open_start: first.start,
            open_end: first.end,
            depth: 0,
            index: 0,
            elements: Vec::new(),
        });
        cur_i = 1;
    } else {
        cur_i = 1;
        if cur_i < toks.len() {
            return Err(());
        }
        return Ok(Vec::new());
    }

    let deliver = |frames: &mut Vec<Frame>,
                   ctx: &mut StructCtx<'_>,
                   start_offset: usize,
                   end_offset: usize,
                   is_container: bool,
                   children: Vec<StructureNode>|
     -> Option<Vec<StructureNode>> {
        let Some(parent) = frames.last_mut() else {
            return Some(children);
        };
        match parent {
            Frame::Object {
                depth,
                members,
                pending_key,
                ..
            } => {
                let (name, key_start, key_end) = pending_key.take().expect("pending key");
                let kind = if is_container {
                    StructureKind::Object
                } else {
                    StructureKind::Variable
                };
                let final_end = if end_offset > key_end {
                    end_offset
                } else {
                    key_end
                };
                members.push(ctx.make_node(
                    kind,
                    name,
                    key_start,
                    key_start,
                    final_end,
                    *depth,
                    children,
                ));
            }
            Frame::Array {
                depth,
                index,
                elements,
                ..
            } => {
                if is_container {
                    elements.push(ctx.make_node(
                        StructureKind::Object,
                        format!("[{}]", *index),
                        start_offset,
                        start_offset,
                        end_offset,
                        *depth,
                        children,
                    ));
                }
                *index += 1;
            }
        }
        None
    };

    while !frames.is_empty() {
        enum Action {
            Continue,
            PushObject { start: usize, end: usize, depth: usize },
            PushArray { start: usize, end: usize, depth: usize },
            DeliverScalar { start: usize, end: usize },
            FinishContainer,
        }

        let action = match frames.last_mut().unwrap() {
            Frame::Object {
                depth, pending_key, ..
            } => {
                if let Some((_, _, key_end)) = *pending_key {
                    if cur_i < toks.len()
                        && !(toks[cur_i].cls == TokenClass::Bracket
                            && bytes[toks[cur_i].start] == b'}')
                    {
                        let tok = &toks[cur_i];
                        if tok.cls == TokenClass::Bracket && bytes[tok.start] == b'{' {
                            let next_depth = *depth + 1;
                            if next_depth > MAX_STRUCTURE_DEPTH {
                                return Err(());
                            }
                            cur_i += 1;
                            Action::PushObject {
                                start: tok.start,
                                end: tok.end,
                                depth: next_depth,
                            }
                        } else if tok.cls == TokenClass::Bracket && bytes[tok.start] == b'[' {
                            let next_depth = *depth + 1;
                            if next_depth > MAX_STRUCTURE_DEPTH {
                                return Err(());
                            }
                            cur_i += 1;
                            Action::PushArray {
                                start: tok.start,
                                end: tok.end,
                                depth: next_depth,
                            }
                        } else {
                            cur_i += 1;
                            Action::DeliverScalar {
                                start: tok.start,
                                end: tok.end,
                            }
                        }
                    } else {
                        Action::DeliverScalar {
                            start: key_end,
                            end: key_end,
                        }
                    }
                } else if cur_i >= toks.len() {
                    Action::FinishContainer
                } else {
                    let tok = &toks[cur_i];
                    if tok.cls == TokenClass::Bracket && bytes[tok.start] == b'}' {
                        cur_i += 1;
                        Action::FinishContainer
                    } else if is_punct(tok, bytes, b',') || is_punct(tok, bytes, b':') {
                        cur_i += 1;
                        Action::Continue
                    } else if !matches!(tok.cls, TokenClass::PropertyName | TokenClass::String) {
                        cur_i += 1;
                        Action::Continue
                    } else {
                        let key_start = tok.start;
                        let key_end = tok.end;
                        cur_i += 1;
                        if cur_i < toks.len() && is_punct(&toks[cur_i], bytes, b':') {
                            cur_i += 1;
                        }
                        let name = unquote(&text[key_start..key_end]).to_owned();
                        *pending_key = Some((name, key_start, key_end));
                        Action::Continue
                    }
                }
            }
            Frame::Array { depth, index, .. } => {
                if cur_i >= toks.len() {
                    Action::FinishContainer
                } else {
                    let tok = &toks[cur_i];
                    if tok.cls == TokenClass::Bracket && bytes[tok.start] == b']' {
                        cur_i += 1;
                        Action::FinishContainer
                    } else if is_punct(tok, bytes, b',') {
                        cur_i += 1;
                        Action::Continue
                    } else if tok.cls == TokenClass::Bracket && bytes[tok.start] == b'{' {
                        let next_depth = *depth + 1;
                        if next_depth > MAX_STRUCTURE_DEPTH {
                            return Err(());
                        }
                        cur_i += 1;
                        Action::PushObject {
                            start: tok.start,
                            end: tok.end,
                            depth: next_depth,
                        }
                    } else if tok.cls == TokenClass::Bracket && bytes[tok.start] == b'[' {
                        let next_depth = *depth + 1;
                        if next_depth > MAX_STRUCTURE_DEPTH {
                            return Err(());
                        }
                        cur_i += 1;
                        Action::PushArray {
                            start: tok.start,
                            end: tok.end,
                            depth: next_depth,
                        }
                    } else {
                        cur_i += 1;
                        *index += 1;
                        Action::Continue
                    }
                }
            }
        };

        match action {
            Action::Continue => {}
            Action::PushObject { start, end, depth } => {
                frames.push(Frame::Object {
                    open_start: start,
                    open_end: end,
                    depth,
                    members: Vec::new(),
                    pending_key: None,
                });
            }
            Action::PushArray { start, end, depth } => {
                frames.push(Frame::Array {
                    open_start: start,
                    open_end: end,
                    depth,
                    index: 0,
                    elements: Vec::new(),
                });
            }
            Action::DeliverScalar { start, end } => {
                let _ = deliver(&mut frames, &mut ctx, start, end, false, Vec::new());
            }
            Action::FinishContainer => {
                let popped = frames.pop().unwrap();
                let (open_start, open_end, children) = match popped {
                    Frame::Object {
                        open_start,
                        open_end,
                        members,
                        ..
                    } => (open_start, open_end, members),
                    Frame::Array {
                        open_start,
                        open_end,
                        elements,
                        ..
                    } => (open_start, open_end, elements),
                };
                let end_offset = cur_i
                    .checked_sub(1)
                    .and_then(|idx| toks.get(idx))
                    .map_or(open_end, |t| t.end);
                if let Some(root_children) =
                    deliver(&mut frames, &mut ctx, open_start, end_offset, true, children)
                {
                    if cur_i < toks.len() {
                        return Err(());
                    }
                    return Ok(root_children);
                }
            }
        }
    }

    Ok(Vec::new())
}

fn opens_with_object(text: &str) -> bool {
    text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
        .starts_with('{')
}

pub struct JsonLanguage;

static JSON_METADATA: LanguageMetadata = LanguageMetadata {
    extensions: &[
        ".json",
        ".webmanifest",
        ".tldr",
        ".xcstrings",
        ".cpuprofile",
    ],
    filenames: &["deno.lock", "Package.resolved", ".firebaserc"],
    filename_patterns: &[r"(?i)\.json\.example$", r"^Package\.resolved\.[A-Za-z0-9_-]+$"],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[
        SharedExtension {
            extension: ".cfg",
            content: opens_with_object,
        },
        SharedExtension {
            extension: ".config",
            content: opens_with_object,
        },
        SharedExtension {
            extension: ".conf",
            content: opens_with_object,
        },
        SharedExtension {
            extension: ".lock",
            content: opens_with_object,
        },
    ],
};

impl Language for JsonLanguage {
    fn id(&self) -> &str {
        "json"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &JSON_METADATA
    }

    fn literal_values(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        json_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        json_highlight_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_json_highlighter(text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub struct JsoncLanguage;

static JSONC_METADATA: LanguageMetadata = LanguageMetadata {
    extensions: &[".jsonc", ".code-workspace"],
    filenames: &["deno.json", "tsconfig.json", "jsconfig.json"],
    filename_patterns: &[
        r"(?i)\.jsonc\.example$",
        r"^(?:deno|tsconfig|jsconfig)\.json\.example$",
    ],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for JsoncLanguage {
    fn id(&self) -> &str {
        "jsonc"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &JSONC_METADATA
    }

    fn literal_values(&self) -> bool {
        true
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        json_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        json_highlight_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_json_highlighter(text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub struct JsonLinesLanguage;

static JSON_LINES_METADATA: LanguageMetadata = LanguageMetadata {
    extensions: &[".jsonl", ".ndjson"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["jsonl", "ndjson"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for JsonLinesLanguage {
    fn id(&self) -> &str {
        "json-lines"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &JSON_LINES_METADATA
    }

    fn literal_values(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        json_lines_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        json_lines_highlight_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_json_lines_highlighter(text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub static JSON_LANGUAGE: JsonLanguage = JsonLanguage;
pub static JSONC_LANGUAGE: JsoncLanguage = JsoncLanguage;
pub static JSON_LINES_LANGUAGE: JsonLinesLanguage = JsonLinesLanguage;

pub fn json_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(JsonLanguage)).clone()
}

pub fn jsonc_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(JsoncLanguage)).clone()
}

pub fn json_lines_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| Arc::new(JsonLinesLanguage))
        .clone()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::languages::{
        metadata_matches_shared_extension, metadata_names_filename,
        metadata_pattern_matches_filename,
    };

    fn verbatim(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn classes_of(lines: &[Line], token: &str) -> HashSet<TokenClass> {
        lines
            .iter()
            .flat_map(|l| &l.spans)
            .filter(|s| s.text == token)
            .map(|s| s.cls)
            .collect()
    }

    #[test]
    fn metadata_matches_json_jsonc_and_jsonl_names() {
        assert!(metadata_names_filename(
            JSON_LANGUAGE.metadata(),
            Some("package.json")
        ));
        assert!(metadata_names_filename(
            JSON_LANGUAGE.metadata(),
            Some("ios/Package.resolved")
        ));
        assert!(metadata_pattern_matches_filename(
            JSON_LANGUAGE.metadata(),
            Some("Package.resolved.android")
        ));
        assert!(metadata_pattern_matches_filename(
            JSON_LANGUAGE.metadata(),
            Some("config.json.example")
        ));
        assert!(metadata_matches_shared_extension(
            JSON_LANGUAGE.metadata(),
            Some("kea-dhcp4.conf"),
            "{\n  \"mode\": \"jni\"\n}\n"
        ));
        assert!(!metadata_matches_shared_extension(
            JSON_LANGUAGE.metadata(),
            Some("ansible.cfg"),
            "[defaults]\nroles_path = roles\n"
        ));

        assert!(metadata_names_filename(
            JSONC_LANGUAGE.metadata(),
            Some("tsconfig.json")
        ));
        assert!(metadata_pattern_matches_filename(
            JSONC_LANGUAGE.metadata(),
            Some("tsconfig.json.example")
        ));
        assert!(JSON_LANGUAGE.literal_values());
        assert!(JSONC_LANGUAGE.literal_values());
        assert!(JSONC_LANGUAGE.comment_lines_are_inert());
        assert!(!JSON_LANGUAGE.comment_lines_are_inert());
        assert!(JSON_LINES_LANGUAGE.literal_values());
    }

    #[test]
    fn highlights_keys_values_comments_and_rainbow_brackets() {
        let src = r#"{ "name": "widget", "count": -2.5e-3, "on": true, "x": null, "arr": [1] }"#;
        let lines = json_highlight_lines(src);
        assert_eq!(
            classes_of(&lines, "\"name\""),
            HashSet::from([TokenClass::PropertyName])
        );
        assert_eq!(
            classes_of(&lines, "\"widget\""),
            HashSet::from([TokenClass::String])
        );
        assert_eq!(
            classes_of(&lines, "-2.5e-3"),
            HashSet::from([TokenClass::Number])
        );
        assert_eq!(
            classes_of(&lines, "true"),
            HashSet::from([TokenClass::Boolean])
        );
        assert_eq!(
            classes_of(&lines, "null"),
            HashSet::from([TokenClass::Keyword])
        );
        let brackets: Vec<(&str, Option<usize>)> = lines[0]
            .spans
            .iter()
            .filter(|s| s.cls == TokenClass::Bracket)
            .map(|s| (s.text.as_str(), s.bracket_depth))
            .collect();
        assert_eq!(
            brackets,
            vec![("{", Some(0)), ("[", Some(1)), ("]", Some(1)), ("}", Some(0))]
        );
        assert_eq!(verbatim(&lines), src);

        let commented = "{\n  \"a\" /* c */: 1,\n  \"b\" // note\n  : 2\n}";
        let clines = json_highlight_lines(commented);
        assert_eq!(
            classes_of(&clines, "\"a\""),
            HashSet::from([TokenClass::PropertyName])
        );
        assert_eq!(
            classes_of(&clines, "\"b\""),
            HashSet::from([TokenClass::PropertyName])
        );
        assert_eq!(verbatim(&clines), commented);
    }

    #[test]
    fn builds_structure_and_handles_deep_or_malformed_inputs() {
        let src = "{\n  \"name\": \"widget\",\n  \"tags\": [\"a\", \"b\"],\n  \"nested\": { \"x\": 1, \"y\": [{ \"z\": 2 }] }\n}";
        let doc = json_document(src);
        let top: Vec<(String, StructureKind)> = doc
            .structure
            .iter()
            .map(|n| (n.label.clone(), n.kind))
            .collect();
        assert_eq!(
            top,
            vec![
                ("name".into(), StructureKind::Variable),
                ("tags".into(), StructureKind::Object),
                ("nested".into(), StructureKind::Object),
            ]
        );
        assert!(doc.structure[1].children.is_empty());
        let nested = &doc.structure[2];
        assert_eq!(nested.children[1].children[0].label, "[0]");
        assert_eq!(nested.children[1].children[0].children[0].label, "z");
        assert!(doc.definitions.contains_key("name"));
        assert!(doc.definitions.contains_key("z"));

        let deep = "[".repeat(100_000);
        let deep_doc = json_document(&deep);
        assert!(deep_doc.structure.is_empty());
        assert_eq!(deep_doc.lines.len(), 1);

        let non_string_key = json_document("{ 42: 1, \"ok\": 2 }");
        assert_eq!(non_string_key.structure.len(), 1);
        assert_eq!(non_string_key.structure[0].label, "ok");
    }

    #[test]
    fn isolates_jsonl_records_and_exposes_structure_for_single_record() {
        for malformed in [
            "{\"broken\":\"unterminated",
            "{\"broken\":/* unterminated",
            "{\"broken\":[",
        ] {
            let src = format!("{malformed}\n{{\"next\":true}}");
            let lines = json_lines_highlight_lines(&src);
            assert_eq!(
                classes_of(&lines[1..], "\"next\""),
                HashSet::from([TokenClass::PropertyName])
            );
            assert_eq!(
                classes_of(&lines[1..], "true"),
                HashSet::from([TokenClass::Boolean])
            );
            let depths: Vec<Option<usize>> = lines[1]
                .spans
                .iter()
                .filter(|s| s.cls == TokenClass::Bracket)
                .map(|s| s.bracket_depth)
                .collect();
            assert_eq!(depths, vec![Some(0), Some(0)]);
            assert_eq!(verbatim(&lines), src);
        }

        let multi = json_lines_document("{\"first\":1}\n{\"second\":2}");
        assert!(multi.structure.is_empty());
        assert!(multi.definitions.is_empty());

        let single = json_lines_document("{\"event\":\"created\",\"sequence\":1}\n");
        let labels: Vec<&str> = single.structure.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(labels, vec!["event", "sequence"]);
    }
}
