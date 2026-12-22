use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::languages::classes::RecoloringHighlighter;
use crate::languages::evidence::FirstContentLineMatcher;
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, SharedExtension,
};
use crate::model::{Document, Line, Span, StructureNode, TokenClass};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chomping {
    Keep,
    Strip,
    Clip,
}

#[derive(Debug, Clone, Copy)]
struct QuoteState {
    quote: u8,
    cls: TokenClass,
}

#[derive(Debug, Clone, Copy)]
struct ScalarInfo {
    parent_indent: isize,
    flow_depth: Option<usize>,
    chomping: Option<Chomping>,
}

#[derive(Debug, Clone, Copy)]
struct BlockScalarState {
    parent_indent: isize,
    key: bool,
    chomping: Chomping,
    content_indent: Option<usize>,
}

impl BlockScalarState {
    fn as_scalar_info(self) -> ScalarInfo {
        ScalarInfo {
            parent_indent: self.parent_indent,
            flow_depth: None,
            chomping: Some(self.chomping),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PlainScalarState {
    base_indent: usize,
    parent_indent: isize,
    flow_depth: Option<usize>,
    key: bool,
}

impl PlainScalarState {
    fn as_scalar_info(self) -> ScalarInfo {
        ScalarInfo {
            parent_indent: self.parent_indent,
            flow_depth: self.flow_depth,
            chomping: None,
        }
    }
}

#[derive(Debug, Clone)]
struct ExplicitKeyState {
    indent: usize,
    flow_depth: usize,
    expects_node: bool,
    indentless_sequence: bool,
}

#[derive(Debug, Clone, Copy)]
struct FlowKeyCandidate {
    depth: usize,
    indent: usize,
}

#[derive(Default)]
struct HighlightState {
    flow: Vec<usize>,
    explicit_keys: Vec<ExplicitKeyState>,
    document_prefix: bool,
    document_empty: bool,
    quote: Option<QuoteState>,
    block: Option<BlockScalarState>,
    plain: Option<PlainScalarState>,
    flow_key_candidate: Option<FlowKeyCandidate>,
    pending_node_indent: Option<usize>,
}

impl HighlightState {
    fn new() -> Self {
        Self {
            flow: Vec::new(),
            explicit_keys: Vec::new(),
            document_prefix: true,
            document_empty: true,
            quote: None,
            block: None,
            plain: None,
            flow_key_candidate: None,
            pending_node_indent: None,
        }
    }
}

pub fn yaml_highlight_lines(text: &str) -> Vec<Line> {
    let raw_lines: Vec<&str> = text.split('\n').collect();
    let mut state = HighlightState::new();
    let mut opens_file = true;
    raw_lines
        .iter()
        .enumerate()
        .map(|(index, &line)| {
            let highlighted =
                with_acting_comment(highlight_line(line, &mut state, &raw_lines, index), opens_file);
            opens_file = opens_file && (is_blank_or_bom_only(line) || is_cloud_init_template(line));
            highlighted
        })
        .collect()
}

pub fn yaml_document(text: &str) -> Document {
    Document {
        text: Arc::from(text),
        lines: yaml_highlight_lines(text),
        structure: Vec::new(),
        flat_structure: Vec::new(),
        definitions: HashMap::new(),
    }
}

pub fn create_yaml_highlighter(initial: &str) -> Box<dyn Highlighter> {
    Box::new(RecoloringHighlighter::new(initial, yaml_highlight_lines))
}

fn is_blank_or_bom_only(line: &str) -> bool {
    line.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
        .is_empty()
}

fn is_cloud_init_template(line: &str) -> bool {
    let trimmed = line.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let Some(after_hashes) = trimmed.strip_prefix("##") else {
        return false;
    };
    let rest = after_hashes.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    rest.get(.."template:".len())
        .is_some_and(|s| s.eq_ignore_ascii_case("template:"))
}

fn is_cloud_init_kind(line: &str) -> bool {
    let trimmed = line.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    trimmed
        .get(.."#cloud-config".len())
        .is_some_and(|s| s.eq_ignore_ascii_case("#cloud-config"))
}

fn find_template_tag(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'{'
            && matches!(bytes[i + 1], b'{' | b'%' | b'#')
            && (i == 0 || bytes[i - 1] != b'$')
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn with_acting_comment(mut line: Line, opens_file: bool) -> Line {
    let Some(last) = line.spans.last() else {
        return line;
    };
    if last.cls != TokenClass::Comment {
        return line;
    }
    let header = opens_file && (is_cloud_init_template(&line.text) || is_cloud_init_kind(&line.text));
    let start = if header {
        Some(0)
    } else {
        find_template_tag(&last.text)
    };
    let Some(split_at) = start else {
        return line;
    };
    let mut comment = line.spans.pop().unwrap();
    let before = comment.text[..split_at].to_owned();
    let after = comment.text[split_at..].to_owned();
    let after_col = comment.col + before.chars().count();
    if !before.is_empty() {
        comment.text = before;
        line.spans.push(comment);
    }
    line.spans
        .push(Span::simple(after_col, after, TokenClass::Keyword));
    line
}

fn push_span(
    line: &str,
    spans: &mut Vec<Span>,
    col: &mut usize,
    start: usize,
    end: usize,
    cls: TokenClass,
    bracket_depth: Option<usize>,
) {
    if end <= start {
        return;
    }
    let segment = &line[start..end];
    let mut span = Span::simple(*col, segment, cls);
    span.set_bracket_depth(bracket_depth);
    *col += segment.chars().count();
    spans.push(span);
}

fn highlight_line(
    line: &str,
    state: &mut HighlightState,
    raw_lines: &[&str],
    line_index: usize,
) -> Line {
    if state.flow_key_candidate.is_some_and(|c| c.depth == 0) {
        state.flow_key_candidate = None;
    }
    let scalar = state
        .block
        .map(BlockScalarState::as_scalar_info)
        .or_else(|| state.plain.map(PlainScalarState::as_scalar_info));

    if let Some(block_line) = highlight_block_scalar_line(line, state) {
        return block_line;
    }
    if let Some(plain_line) = highlight_plain_scalar_continuation_line(line, state) {
        return plain_line;
    }

    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut col = 0usize;

    let has_bom = line.starts_with('\u{FEFF}');
    let bom_len = if has_bom { '\u{FEFF}'.len_utf8() } else { 0 };
    let marker_after_bom = has_bom && is_document_marker(line, bom_len, "---");
    let document_start = if state.quote.is_none()
        && has_bom
        && (state.document_prefix
            || marker_after_bom
            || bom_starts_document_prefix(raw_lines, line_index))
    {
        bom_len
    } else {
        0
    };

    let mut i = 0usize;
    if document_start > 0 {
        push_span(
            line,
            &mut spans,
            &mut col,
            0,
            document_start,
            TokenClass::Plain,
            None,
        );
        i = document_start;
    }

    if let Some(qstate) = state.quote {
        let quoted = scan_quoted(line, i, qstate.quote, true);
        push_span(
            line,
            &mut spans,
            &mut col,
            i,
            quoted.end,
            qstate.cls,
            None,
        );
        i = quoted.end;
        if !quoted.closed {
            return Line::with_spans(line, spans);
        }
        state.quote = None;
        if !state.flow.is_empty() {
            state.flow_key_candidate = Some(FlowKeyCandidate {
                depth: state.flow.len(),
                indent: leading_indent(line),
            });
        }
    }

    let first_content = skip_whitespace(line, document_start);
    let first_indent = char_distance(line, document_start, first_content);
    let substantive = first_content < line.len()
        && bytes[first_content] != b'\r'
        && !(bytes[first_content] == b'#'
            && is_line_comment_start(line, first_content, document_start));
    if substantive {
        discard_completed_explicit_keys(state, line, first_content, first_indent);
    }
    let pending_expects_node = substantive
        && state
            .explicit_keys
            .last()
            .is_some_and(|k| k.expects_node);
    let mut pending_node_indent = if substantive {
        state.pending_node_indent
    } else {
        None
    };
    let property_only = substantive && is_property_only_line(line, first_content);
    let continues_explicit_key = pending_expects_node && !property_only;
    if substantive {
        state.document_prefix = false;
        if !property_only {
            state.pending_node_indent = None;
            if let Some(last_key) = state.explicit_keys.last_mut()
                && last_key.expects_node
            {
                last_key.expects_node = false;
            }
        }
    }

    let flow_plain = state.plain.filter(|p| p.flow_depth.is_some());
    if let Some(fp) = flow_plain {
        if first_content >= line.len() {
            if first_content > i {
                push_span(
                    line,
                    &mut spans,
                    &mut col,
                    i,
                    first_content,
                    TokenClass::Whitespace,
                    None,
                );
            }
            return Line::with_spans(line, spans);
        }
        if first_content > i {
            push_span(
                line,
                &mut spans,
                &mut col,
                i,
                first_content,
                TokenClass::Whitespace,
                None,
            );
        }
        let end = scan_plain_scalar(line, first_content, state.flow.len());
        let scalar_end = trim_trailing_whitespace(line, first_content, end);
        emit_plain_scalar(
            line,
            first_content,
            scalar_end,
            fp.key,
            true,
            &mut spans,
            &mut col,
        );
        i = scalar_end;
        state.plain = if end == line.len() { Some(fp) } else { None };
    }

    let mut explicit_key = continues_explicit_key;
    let mut mapping_indent: Option<usize> = None;
    let mut node_start = first_content;
    let mut node_indent = first_indent;
    let mut sequence_indent: Option<usize> = None;

    while i < line.len() {
        let b = bytes[i];
        if is_whitespace_byte(b) {
            let end = skip_whitespace(line, i);
            push_span(
                line,
                &mut spans,
                &mut col,
                i,
                end,
                TokenClass::Whitespace,
                None,
            );
            i = end;
            continue;
        }

        if i == document_start && is_any_document_marker(line, i) {
            state.flow.clear();
            state.explicit_keys.clear();
            state.flow_key_candidate = None;
            state.pending_node_indent = None;
            pending_node_indent = None;
            push_span(
                line,
                &mut spans,
                &mut col,
                i,
                i + 3,
                TokenClass::SectionHeader,
                None,
            );
            state.document_prefix = line[i..].starts_with("...");
            state.document_empty = true;
            i += 3;
            continue;
        }

        if i == document_start && b == b'%' {
            let end = scan_until_separation(line, i + 1);
            push_span(line, &mut spans, &mut col, i, end, TokenClass::Keyword, None);
            i = end;
            while i < line.len() {
                if is_whitespace_byte(bytes[i]) {
                    let token_end = skip_whitespace(line, i);
                    push_span(
                        line,
                        &mut spans,
                        &mut col,
                        i,
                        token_end,
                        TokenClass::Whitespace,
                        None,
                    );
                    i = token_end;
                    continue;
                }
                if bytes[i] == b'#' && is_comment_start(line, i) {
                    push_span(
                        line,
                        &mut spans,
                        &mut col,
                        i,
                        line.len(),
                        TokenClass::Comment,
                        None,
                    );
                    i = line.len();
                    break;
                }
                let token_end = scan_until_separation(line, i);
                let cls = if bytes[i] == b'!' {
                    TokenClass::Keyword
                } else {
                    TokenClass::String
                };
                push_span(line, &mut spans, &mut col, i, token_end, cls, None);
                i = token_end;
            }
            continue;
        }

        if b == b'#' && is_line_comment_start(line, i, document_start) {
            push_span(
                line,
                &mut spans,
                &mut col,
                i,
                line.len(),
                TokenClass::Comment,
                None,
            );
            if !substantive
                && let Some(sc) = scalar
                && comment_cuts_scalar(sc, raw_lines, line_index)
            {
                let mut out = Line::with_spans(line, spans);
                out.comment_is_code = true;
                return out;
            }
            break;
        }

        let first_node = state.document_empty;
        if b != b'!' && b != b'&' {
            state.document_empty = false;
        }

        if b == b'\'' || b == b'"' {
            state.flow_key_candidate = None;
            let quoted = scan_quoted(line, i, b, false);
            let after = skip_whitespace(line, quoted.end);
            let key = explicit_key
                || (quoted.closed && is_mapping_colon(line, after, state.flow.len(), true));
            let cls = if key {
                TokenClass::PropertyName
            } else {
                TokenClass::String
            };
            if key {
                mapping_indent = Some(node_indent);
            }
            if quoted.closed && !state.flow.is_empty() {
                state.flow_key_candidate = Some(FlowKeyCandidate {
                    depth: state.flow.len(),
                    indent: node_indent,
                });
            }
            push_span(line, &mut spans, &mut col, i, quoted.end, cls, None);
            i = quoted.end;
            explicit_key = false;
            if !quoted.closed {
                state.quote = Some(QuoteState { quote: b, cls });
            }
            continue;
        }

        if let Some(block) = scan_block_scalar_header(line, i) {
            state.flow_key_candidate = None;
            let block_key = explicit_key;
            explicit_key = false;
            push_span(
                line,
                &mut spans,
                &mut col,
                i,
                block.end,
                TokenClass::Punctuation,
                None,
            );
            let explicit_base_indent = if block_key {
                state.explicit_keys.last().map(|k| k.indent)
            } else {
                None
            };
            let parent_indent: isize = explicit_base_indent
                .or(mapping_indent)
                .or(sequence_indent)
                .or(pending_node_indent)
                .map(|n| n as isize)
                .unwrap_or_else(|| if first_node { -1 } else { first_indent as isize });
            let content_indent = block
                .indent
                .map(|ind| (parent_indent.max(0) as usize) + ind);
            state.block = Some(BlockScalarState {
                parent_indent,
                chomping: block.chomping,
                key: block_key,
                content_indent,
            });
            i = block.end;
            continue;
        }

        if b == b'[' || b == b'{' {
            state.flow_key_candidate = None;
            explicit_key = false;
            let depth = state.flow.len();
            push_span(
                line,
                &mut spans,
                &mut col,
                i,
                i + 1,
                TokenClass::Bracket,
                Some(depth),
            );
            state.flow.push(node_indent);
            i += 1;
            continue;
        }

        if b == b']' || b == b'}' {
            let closed_indent = state.flow.pop();
            let depth = state.flow.len();
            push_span(
                line,
                &mut spans,
                &mut col,
                i,
                i + 1,
                TokenClass::Bracket,
                Some(depth),
            );
            explicit_key = false;
            state.flow_key_candidate = None;
            while state
                .explicit_keys
                .last()
                .is_some_and(|k| k.flow_depth > state.flow.len())
            {
                state.explicit_keys.pop();
            }
            if let Some(ci) = closed_indent {
                state.flow_key_candidate = Some(FlowKeyCandidate {
                    depth: state.flow.len(),
                    indent: ci,
                });
            }
            i += 1;
            continue;
        }

        if b == b',' && !state.flow.is_empty() {
            state.flow_key_candidate = None;
            explicit_key = false;
            while state
                .explicit_keys
                .last()
                .is_some_and(|k| k.flow_depth == state.flow.len())
            {
                state.explicit_keys.pop();
            }
            push_span(
                line,
                &mut spans,
                &mut col,
                i,
                i + 1,
                TokenClass::Punctuation,
                None,
            );
            i += 1;
            continue;
        }

        let flow_key_candidate = state
            .flow_key_candidate
            .filter(|c| c.depth == state.flow.len());
        if b == b':'
            && is_mapping_colon(line, i, state.flow.len(), flow_key_candidate.is_some())
        {
            let matched_explicit_indent =
                matching_explicit_key_indent(state, i, first_content, first_indent);
            if let Some(exp_indent) = matched_explicit_indent {
                mapping_indent = Some(exp_indent);
                state.explicit_keys.pop();
            } else if let Some(fkc) = flow_key_candidate {
                mapping_indent = Some(fkc.indent);
            }
            state.flow_key_candidate = None;
            push_span(
                line,
                &mut spans,
                &mut col,
                i,
                i + 1,
                TokenClass::Punctuation,
                None,
            );
            let after = skip_whitespace(line, i + 1);
            let empty_key_indent = if i == node_start {
                Some(node_indent)
            } else {
                None
            };
            if mapping_indent.is_none() {
                mapping_indent = empty_key_indent;
            }
            if explicit_key && i == node_start {
                explicit_key = false;
            }
            let value_indent = mapping_indent.or(empty_key_indent).or(pending_node_indent);
            if let Some(vi) = value_indent
                && (is_empty_node_remainder(line, after) || is_property_only_line(line, after))
            {
                state.pending_node_indent = Some(vi);
            }
            if matched_explicit_indent.is_some() {
                node_indent = char_distance(line, document_start, after);
            }
            i += 1;
            continue;
        }

        if (b == b'-' || b == b'?') && is_collection_indicator(line, i, first_content) {
            state.flow_key_candidate = None;
            push_span(
                line,
                &mut spans,
                &mut col,
                i,
                i + 1,
                TokenClass::Punctuation,
                None,
            );
            explicit_key = b == b'?';
            if b == b'?' {
                state.explicit_keys.push(ExplicitKeyState {
                    indent: node_indent,
                    flow_depth: state.flow.len(),
                    expects_node: is_empty_node_remainder(line, i + 1)
                        || is_property_only_line(line, i + 1),
                    indentless_sequence: false,
                });
                node_start = skip_whitespace(line, i + 1);
                node_indent = char_distance(line, document_start, node_start);
            }
            if b == b'-' {
                let dash_indent = char_distance(line, document_start, i);
                if continues_explicit_key
                    && let Some(last_exp) = state.explicit_keys.last_mut()
                    && last_exp.flow_depth == state.flow.len()
                    && dash_indent == last_exp.indent
                {
                    last_exp.indentless_sequence = true;
                }
                mapping_indent = None;
                sequence_indent = Some(dash_indent);
                node_start = skip_whitespace(line, i + 1);
                node_indent = char_distance(line, document_start, node_start);
                if is_empty_node_remainder(line, node_start)
                    || is_property_only_line(line, node_start)
                {
                    state.pending_node_indent = sequence_indent;
                }
            }
            i += 1;
            continue;
        }

        if matches!(b, b'&' | b'*' | b'!') {
            state.flow_key_candidate = None;
            let end = scan_handle(line, i);
            let after = skip_whitespace(line, end);
            if (b == b'&' || b == b'!') && i == node_start {
                node_start = after;
            }
            if is_mapping_colon(line, after, state.flow.len(), false) {
                mapping_indent = Some(node_indent);
            }
            if b == b'*' && explicit_key {
                mapping_indent = Some(node_indent);
                explicit_key = false;
            }
            push_span(line, &mut spans, &mut col, i, end, TokenClass::Keyword, None);
            i = end;
            continue;
        }

        state.flow_key_candidate = None;
        let end = scan_plain_scalar(line, i, state.flow.len());
        let scalar_end = trim_trailing_whitespace(line, i, end);
        let after = skip_whitespace(line, scalar_end);
        let was_explicit_key = explicit_key;
        let key = was_explicit_key || is_mapping_colon(line, after, state.flow.len(), false);
        if key {
            mapping_indent = Some(node_indent);
        }
        let explicit_base_indent = if was_explicit_key {
            state.explicit_keys.last().map(|k| k.indent)
        } else {
            None
        };
        let parent_indent = explicit_base_indent
            .or(mapping_indent)
            .or(sequence_indent)
            .or(pending_node_indent);
        let base_indent = parent_indent.unwrap_or(first_indent);
        let multiline = end == line.len()
            && if state.flow.is_empty() {
                plain_scalar_continues(raw_lines, line_index, base_indent)
            } else {
                flow_plain_scalar_continues(raw_lines, line_index, state.flow.len())
            };
        emit_plain_scalar(
            line,
            i,
            scalar_end,
            key,
            multiline,
            &mut spans,
            &mut col,
        );
        if end == line.len() {
            state.plain = Some(PlainScalarState {
                base_indent,
                parent_indent: parent_indent.map_or(-1, |n| n as isize),
                flow_depth: (!state.flow.is_empty()).then_some(state.flow.len()),
                key: was_explicit_key,
            });
        }
        explicit_key = false;
        i = scalar_end;
    }

    Line::with_spans(line, spans)
}

fn char_distance(line: &str, from: usize, to: usize) -> usize {
    if to <= from {
        0
    } else {
        line[from..to].chars().count()
    }
}

fn comment_cuts_scalar(scalar: ScalarInfo, raw_lines: &[&str], comment_index: usize) -> bool {
    for (offset, &line) in raw_lines[comment_index + 1..].iter().enumerate() {
        let index = comment_index + 1 + offset;
        if line.trim().is_empty() {
            if line.is_empty() && index + 1 == raw_lines.len() {
                return false;
            }
            if scalar.chomping == Some(Chomping::Keep)
                || (scalar.chomping.is_some()
                    && (leading_indent(line) as isize) > scalar.parent_indent)
            {
                return true;
            }
            continue;
        }
        let first_content = skip_whitespace(line, 0);
        if line.as_bytes().get(first_content) == Some(&b'#') {
            continue;
        }
        if is_any_document_marker(line, 0) {
            return false;
        }
        return match scalar.flow_depth {
            Some(fd) => scan_plain_scalar(line, first_content, fd) > first_content,
            None => (leading_indent(line) as isize) > scalar.parent_indent,
        };
    }
    matches!(scalar.chomping, Some(Chomping::Keep | Chomping::Clip))
}

fn highlight_plain_scalar_continuation_line(
    line: &str,
    state: &mut HighlightState,
) -> Option<Line> {
    let plain = state.plain?;
    if plain.flow_depth.is_some() {
        return None;
    }
    if line.trim().is_empty() {
        return Some(if line.is_empty() {
            Line::with_spans(line, Vec::new())
        } else {
            Line::single_span(line, TokenClass::Whitespace)
        });
    }

    let indent = leading_indent(line);
    let first_content = skip_whitespace(line, 0);
    if indent <= plain.base_indent || line.as_bytes().get(first_content) == Some(&b'#') {
        state.plain = None;
        return None;
    }

    let comment = line
        .as_bytes()
        .iter()
        .enumerate()
        .skip(first_content)
        .find_map(|(i, &b)| (b == b'#' && is_comment_start(line, i)).then_some(i))
        .unwrap_or(line.len());
    let scalar_end = trim_trailing_whitespace(line, first_content, comment);
    let mut spans = Vec::new();
    let mut col = 0usize;
    push_span(
        line,
        &mut spans,
        &mut col,
        0,
        first_content,
        TokenClass::Whitespace,
        None,
    );
    let scalar_cls = if plain.key {
        TokenClass::PropertyName
    } else {
        TokenClass::String
    };
    push_span(
        line,
        &mut spans,
        &mut col,
        first_content,
        scalar_end,
        scalar_cls,
        None,
    );
    push_span(
        line,
        &mut spans,
        &mut col,
        scalar_end,
        comment,
        TokenClass::Whitespace,
        None,
    );
    if comment < line.len() {
        push_span(
            line,
            &mut spans,
            &mut col,
            comment,
            line.len(),
            TokenClass::Comment,
            None,
        );
        state.plain = None;
    }
    Some(Line::with_spans(line, spans))
}

fn flow_plain_scalar_continues(
    raw_lines: &[&str],
    line_index: usize,
    flow_depth: usize,
) -> bool {
    for &line in &raw_lines[line_index + 1..] {
        if line.trim().is_empty() {
            continue;
        }
        let first_content = skip_whitespace(line, 0);
        return scan_plain_scalar(line, first_content, flow_depth) > first_content;
    }
    false
}

fn plain_scalar_continues(raw_lines: &[&str], line_index: usize, base_indent: usize) -> bool {
    for &line in &raw_lines[line_index + 1..] {
        if line.trim().is_empty() {
            continue;
        }
        let first_content = skip_whitespace(line, 0);
        if line.as_bytes().get(first_content) == Some(&b'#') {
            return false;
        }
        return leading_indent(line) > base_indent;
    }
    false
}

fn is_block_template_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("{{") || trimmed.starts_with("{%")
}

fn highlight_block_scalar_line(line: &str, state: &mut HighlightState) -> Option<Line> {
    let block = state.block.as_mut()?;
    let indent = leading_indent(line);
    if line.trim().is_empty() {
        return Some(if line.is_empty() {
            Line::with_spans(line, Vec::new())
        } else {
            Line::single_span(line, TokenClass::Whitespace)
        });
    }

    if is_any_document_marker(line, 0) {
        state.block = None;
        return None;
    }

    let template = is_block_template_line(line);
    match block.content_indent {
        None => {
            if (indent as isize) <= block.parent_indent {
                if !template {
                    state.block = None;
                }
                return None;
            }
            block.content_indent = Some(indent);
        }
        Some(ci) => {
            if indent < ci {
                if !template {
                    state.block = None;
                }
                return None;
            }
        }
    }

    let cls = if block.key {
        TokenClass::PropertyName
    } else {
        TokenClass::String
    };
    let mut spans = Vec::new();
    let mut col = 0usize;
    push_span(
        line,
        &mut spans,
        &mut col,
        0,
        indent,
        TokenClass::Whitespace,
        None,
    );
    push_span(line, &mut spans, &mut col, indent, line.len(), cls, None);
    Some(Line::with_spans(line, spans))
}

struct QuotedResult {
    end: usize,
    closed: bool,
}

fn scan_quoted(line: &str, start: usize, quote: u8, continuation: bool) -> QuotedResult {
    let bytes = line.as_bytes();
    let mut i = if continuation { start } else { start + 1 };
    while i < bytes.len() {
        if quote == b'"' && bytes[i] == b'\\' {
            i += 1;
            if i < bytes.len() {
                i += line[i..].chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }
        if bytes[i] == quote {
            if quote == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return QuotedResult {
                end: i + 1,
                closed: true,
            };
        }
        i += line[i..].chars().next().map_or(1, char::len_utf8);
    }
    QuotedResult {
        end: line.len(),
        closed: false,
    }
}

struct BlockHeader {
    end: usize,
    indent: Option<usize>,
    chomping: Chomping,
}

fn scan_block_scalar_header(line: &str, start: usize) -> Option<BlockHeader> {
    let bytes = line.as_bytes();
    if !matches!(bytes.get(start), Some(b'|' | b'>')) {
        return None;
    }
    let mut i = start + 1;
    let mut indent: Option<usize> = None;
    let mut chomping: Option<Chomping> = None;
    for _ in 0..2 {
        if i >= bytes.len() {
            break;
        }
        let b = bytes[i];
        if chomping.is_none() && (b == b'+' || b == b'-') {
            chomping = Some(if b == b'+' {
                Chomping::Keep
            } else {
                Chomping::Strip
            });
            i += 1;
            continue;
        }
        if indent.is_none() && (b'1'..=b'9').contains(&b) {
            indent = Some((b - b'0') as usize);
            i += 1;
            continue;
        }
        break;
    }
    let after = skip_horizontal_whitespace(line, i);
    if after < bytes.len() && bytes[after] != b'#' && bytes[after] != b'\r' {
        return None;
    }
    Some(BlockHeader {
        end: i,
        indent,
        chomping: chomping.unwrap_or(Chomping::Clip),
    })
}

fn scan_plain_scalar(line: &str, start: usize, flow_depth: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'#' && is_comment_start(line, i) {
            break;
        }
        if b == b':' && is_mapping_colon(line, i, flow_depth, false) {
            break;
        }
        if flow_depth > 0 && matches!(b, b',' | b'[' | b']' | b'{' | b'}') {
            break;
        }
        i += 1;
    }
    i
}

fn emit_plain_scalar(
    line: &str,
    start: usize,
    end: usize,
    key: bool,
    force_string: bool,
    spans: &mut Vec<Span>,
    col: &mut usize,
) {
    let cls = if key {
        TokenClass::PropertyName
    } else if force_string {
        TokenClass::String
    } else {
        scalar_class(&line[start..end])
    };
    let bytes = line.as_bytes();
    let mut i = start;
    while i < end {
        let ws = is_whitespace_byte(bytes[i]);
        let mut next = i + 1;
        while next < end && is_whitespace_byte(bytes[next]) == ws {
            next += 1;
        }
        push_span(
            line,
            spans,
            col,
            i,
            next,
            if ws { TokenClass::Whitespace } else { cls },
            None,
        );
        i = next;
    }
}

fn scalar_class(raw: &str) -> TokenClass {
    let value = raw.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\r'));
    if matches!(
        value,
        "true" | "True" | "TRUE" | "false" | "False" | "FALSE"
    ) {
        return TokenClass::Boolean;
    }
    if matches!(value, "null" | "Null" | "NULL" | "~") {
        return TokenClass::Keyword;
    }
    if is_yaml_number(value) {
        return TokenClass::Number;
    }
    TokenClass::String
}

fn is_yaml_number(value: &str) -> bool {
    static FLOAT_RE: OnceLock<Regex> = OnceLock::new();
    if value.is_empty() {
        return false;
    }
    let unsigned = value.strip_prefix(['+', '-']).unwrap_or(value);
    if matches!(unsigned, ".inf" | ".Inf" | ".INF") {
        return true;
    }
    if matches!(value, ".nan" | ".NaN" | ".NAN") {
        return true;
    }
    if let Some(oct) = value.strip_prefix("0o") {
        return !oct.is_empty() && oct.bytes().all(|b| (b'0'..=b'7').contains(&b));
    }
    if let Some(hex) = value.strip_prefix("0x") {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    let re = FLOAT_RE.get_or_init(|| {
        Regex::new(r"^[+-]?(?:\.[0-9]+|[0-9]+(?:\.[0-9]*)?)(?:[eE][+-]?[0-9]+)?$")
            .expect("yaml number regex")
    });
    re.is_match(value)
}

fn bom_starts_document_prefix(raw_lines: &[&str], line_index: usize) -> bool {
    let line = raw_lines[line_index];
    let bom_len = '\u{FEFF}'.len_utf8();
    let first = skip_whitespace(line, bom_len);
    let bytes = line.as_bytes();
    if first < bytes.len()
        && bytes[first] != b'\r'
        && !(bytes[first] == b'#' && (first == bom_len || is_comment_start(line, first)))
    {
        return false;
    }
    for &next in &raw_lines[line_index + 1..] {
        let start = if next.starts_with('\u{FEFF}') {
            bom_len
        } else {
            0
        };
        let content = skip_whitespace(next, start);
        let nbytes = next.as_bytes();
        if content >= nbytes.len() || nbytes[content] == b'\r' {
            continue;
        }
        if nbytes[content] == b'#' && (content == start || is_comment_start(next, content)) {
            continue;
        }
        return content == start && is_document_marker(next, start, "---");
    }
    true
}

fn discard_completed_explicit_keys(
    state: &mut HighlightState,
    line: &str,
    first_content: usize,
    first_indent: usize,
) {
    let bytes = line.as_bytes();
    while state.flow.is_empty() {
        let Some(key) = state.explicit_keys.last() else {
            return;
        };
        if key.flow_depth != 0 || first_indent > key.indent {
            return;
        }
        if first_indent == key.indent && bytes.get(first_content) == Some(&b':') {
            return;
        }
        if first_indent == key.indent
            && bytes.get(first_content) == Some(&b'-')
            && is_collection_indicator(line, first_content, first_content)
            && (key.expects_node || key.indentless_sequence)
        {
            return;
        }
        if key.expects_node
            && first_indent == key.indent
            && scan_block_scalar_header(line, first_content).is_some()
        {
            return;
        }
        state.explicit_keys.pop();
    }
}

fn matching_explicit_key_indent(
    state: &HighlightState,
    index: usize,
    first_content: usize,
    first_indent: usize,
) -> Option<usize> {
    let key = state.explicit_keys.last()?;
    if key.flow_depth != state.flow.len() {
        return None;
    }
    if key.flow_depth > 0 {
        return Some(key.indent);
    }
    (index == first_content && first_indent == key.indent).then_some(key.indent)
}

fn is_document_marker(line: &str, start: usize, marker: &str) -> bool {
    let Some(rest) = line.get(start..) else {
        return false;
    };
    let Some(after) = rest.strip_prefix(marker) else {
        return false;
    };
    after.is_empty() || is_whitespace_byte(after.as_bytes()[0])
}

fn is_any_document_marker(line: &str, start: usize) -> bool {
    is_document_marker(line, start, "---") || is_document_marker(line, start, "...")
}

fn is_collection_indicator(line: &str, index: usize, first_content: usize) -> bool {
    let bytes = line.as_bytes();
    let prev = index.checked_sub(1).and_then(|p| bytes.get(p).copied());
    let next = bytes.get(index + 1).copied();
    let separated_before = index == first_content
        || prev.is_some_and(|b| is_whitespace_byte(b) || matches!(b, b'[' | b'{' | b','));
    let separated_after = next.is_none_or(is_whitespace_byte);
    separated_before && separated_after
}

fn is_mapping_colon(line: &str, index: usize, flow_depth: usize, json_style_key: bool) -> bool {
    let bytes = line.as_bytes();
    if bytes.get(index) != Some(&b':') {
        return false;
    }
    let next = bytes.get(index + 1).copied();
    if next.is_none_or(is_whitespace_byte) {
        return true;
    }
    if flow_depth > 0 && next.is_some_and(|b| matches!(b, b',' | b']' | b'}' | b'[' | b'{')) {
        return true;
    }
    flow_depth > 0 && json_style_key
}

fn is_comment_start(line: &str, index: usize) -> bool {
    index == 0 || is_whitespace_byte(line.as_bytes()[index - 1])
}

fn is_line_comment_start(line: &str, index: usize, document_start: usize) -> bool {
    is_comment_start(line, index) || (document_start > 0 && index == document_start)
}

fn scan_handle(line: &str, start: usize) -> usize {
    let bytes = line.as_bytes();
    if bytes[start] == b'!' && bytes.get(start + 1) == Some(&b'<') {
        return match line[start + 2..].find('>') {
            Some(rel) => start + 2 + rel + 1,
            None => line.len(),
        };
    }
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if is_whitespace_byte(b)
            || matches!(b, b',' | b'[' | b']' | b'{' | b'}')
            || (b == b'#' && is_comment_start(line, i))
        {
            break;
        }
        i += 1;
    }
    i
}

fn is_property_only_line(line: &str, start: usize) -> bool {
    let bytes = line.as_bytes();
    let mut i = start;
    let mut found = false;
    while i < bytes.len() {
        i = skip_whitespace(line, i);
        if i >= bytes.len() || bytes[i] == b'\r' {
            return found;
        }
        if bytes[i] == b'#' && is_comment_start(line, i) {
            return found;
        }
        if bytes[i] != b'!' && bytes[i] != b'&' {
            return false;
        }
        found = true;
        i = scan_handle(line, i);
    }
    found
}

fn is_empty_node_remainder(line: &str, start: usize) -> bool {
    let bytes = line.as_bytes();
    let first = skip_whitespace(line, start);
    first >= bytes.len()
        || bytes[first] == b'\r'
        || (bytes[first] == b'#' && is_comment_start(line, first))
}

fn scan_until_separation(line: &str, start: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len() && !is_whitespace_byte(bytes[i]) {
        i += 1;
    }
    i
}

fn leading_indent(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn skip_horizontal_whitespace(line: &str, start: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    i
}

fn skip_whitespace(line: &str, start: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len() && is_whitespace_byte(bytes[i]) {
        i += 1;
    }
    i
}

fn trim_trailing_whitespace(line: &str, start: usize, end: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = end;
    while i > start && is_whitespace_byte(bytes[i - 1]) {
        i -= 1;
    }
    i
}

fn is_whitespace_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r')
}

fn is_yaml_conf(text: &str) -> bool {
    static MATCHER: OnceLock<FirstContentLineMatcher> = OnceLock::new();
    if text.starts_with("#!") {
        return false;
    }
    let matcher = MATCHER.get_or_init(|| {
        FirstContentLineMatcher::new(
            "#",
            r"(?:---[^\S\n]*(?:#[^\n]*)?(?:\n|$)|[A-Za-z_][A-Za-z0-9_.-]*:[^\S\n]*(?:#[^\n]*)?\n(?:[^\S\n]+\S|-[^\S\n]))",
        )
    });
    matcher.is_match(text)
}

pub struct YamlLanguage;

static YAML_METADATA: LanguageMetadata = LanguageMetadata {
    extensions: &[".yaml", ".yml"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["yml"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[SharedExtension {
        extension: ".conf",
        content: is_yaml_conf,
    }],
};

impl Language for YamlLanguage {
    fn id(&self) -> &str {
        "yaml"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &YAML_METADATA
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        yaml_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        yaml_highlight_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_yaml_highlighter(text)
    }

    fn hunk_structure(&self, _ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        Vec::new()
    }
}

pub static YAML_LANGUAGE: YamlLanguage = YamlLanguage;

pub fn yaml_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(YamlLanguage)).clone()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::languages::metadata_matches_shared_extension;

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
    fn yaml_1_2_scalars_flow_collections_tags_and_anchors() {
        let src = [
            "---",
            "defaults: &defaults",
            "  image: !!str app:latest",
            "  count: 0x2A",
            "  octal: 0o17",
            "  ratio: -.Inf",
            "  nan: .NaN",
            "  binary_str: 0b101",
            "  enabled: FALSE",
            "  empty: ~",
            "  flow: {items: [1, true], ready: Null}",
            "  alias_use: *defaults",
            "...",
        ]
        .join("\n");
        let lines = yaml_highlight_lines(&src);
        assert_eq!(
            classes_of(&lines, "---"),
            HashSet::from([TokenClass::SectionHeader])
        );
        assert_eq!(
            classes_of(&lines, "..."),
            HashSet::from([TokenClass::SectionHeader])
        );
        assert_eq!(
            classes_of(&lines, "&defaults"),
            HashSet::from([TokenClass::Keyword])
        );
        assert_eq!(
            classes_of(&lines, "*defaults"),
            HashSet::from([TokenClass::Keyword])
        );
        assert_eq!(
            classes_of(&lines, "!!str"),
            HashSet::from([TokenClass::Keyword])
        );
        assert_eq!(
            classes_of(&lines, "0x2A"),
            HashSet::from([TokenClass::Number])
        );
        assert_eq!(
            classes_of(&lines, "0o17"),
            HashSet::from([TokenClass::Number])
        );
        assert_eq!(
            classes_of(&lines, "-.Inf"),
            HashSet::from([TokenClass::Number])
        );
        assert_eq!(
            classes_of(&lines, ".NaN"),
            HashSet::from([TokenClass::Number])
        );
        assert_eq!(
            classes_of(&lines, "0b101"),
            HashSet::from([TokenClass::String])
        );
        assert_eq!(
            classes_of(&lines, "FALSE"),
            HashSet::from([TokenClass::Boolean])
        );
        assert_eq!(
            classes_of(&lines, "~"),
            HashSet::from([TokenClass::Keyword])
        );
        assert_eq!(
            classes_of(&lines, "items"),
            HashSet::from([TokenClass::PropertyName])
        );
        assert_eq!(verbatim(&lines), src);
    }

    #[test]
    fn block_scalars_and_template_tags_and_cloud_init_headers() {
        let block = "script: |2-\n  echo '# not a comment'\n  key: text\ndone: true";
        let blines = yaml_highlight_lines(block);
        assert_eq!(
            classes_of(&blines, "|2-"),
            HashSet::from([TokenClass::Punctuation])
        );
        assert_eq!(
            blines[1].spans.iter().map(|s| s.cls).collect::<Vec<_>>(),
            vec![TokenClass::Whitespace, TokenClass::String]
        );
        assert_eq!(
            classes_of(&blines, "done"),
            HashSet::from([TokenClass::PropertyName])
        );
        assert_eq!(verbatim(&blines), block);

        let cloud = "\u{FEFF}## template: jinja\n  #cloud-config\n# regular comment\n# helm {{ .Values.x }}\n# gha ${{ github.ref }}";
        let clines = yaml_highlight_lines(cloud);
        assert_eq!(clines[0].spans.last().unwrap().cls, TokenClass::Keyword);
        assert_eq!(clines[1].spans.last().unwrap().cls, TokenClass::Keyword);
        assert_eq!(clines[2].spans.last().unwrap().cls, TokenClass::Comment);
        assert_eq!(clines[3].spans.last().unwrap().cls, TokenClass::Keyword);
        assert_eq!(clines[3].spans.last().unwrap().text, "{{ .Values.x }}");
        assert_eq!(clines[4].spans.last().unwrap().cls, TokenClass::Comment);
        assert_eq!(verbatim(&clines), cloud);
    }

    #[test]
    fn marks_comment_is_code_when_comment_cuts_scalar() {
        let cuts_plain = "message: first\n  # cuts plain scalar\n  would_have_continued";
        let plines = yaml_highlight_lines(cuts_plain);
        assert!(plines[1].comment_is_code);

        let cuts_block = "script: |\n  line one\n# cuts block scalar\n  indented_after";
        let blines = yaml_highlight_lines(cuts_block);
        assert!(blines[2].comment_is_code);

        let inert_comment = "key: 1\n# ordinary comment\nnext: 2\n";
        let ilines = yaml_highlight_lines(inert_comment);
        assert!(!ilines[1].comment_is_code);
    }

    #[test]
    fn shared_conf_extension_evidence() {
        let meta = YAML_LANGUAGE.metadata();
        assert!(metadata_matches_shared_extension(
            meta,
            Some("systemdunits.conf"),
            "jobs:\n  - name: toolshed\n"
        ));
        assert!(metadata_matches_shared_extension(
            meta,
            Some("a.conf"),
            "# comment\n\n---\na: 1\n"
        ));
        assert!(!metadata_matches_shared_extension(
            meta,
            Some("a.conf"),
            "jobs:\n-x\n"
        ));
        assert!(!metadata_matches_shared_extension(
            meta,
            Some("a.conf"),
            "#!/bin/sh\n---\na: 1\n"
        ));
    }

    #[test]
    fn handles_multibyte_utf8_opening_comments_vs_cloud_init_headers() {
        let double_hash_utf8 = "## ééééé\na: 1\n";
        let dlines = yaml_highlight_lines(double_hash_utf8);
        assert_eq!(verbatim(&dlines), double_hash_utf8);
        assert_eq!(dlines[0].spans[0].cls, TokenClass::Comment);
        assert_eq!(
            classes_of(&dlines, "a"),
            HashSet::from([TokenClass::PropertyName])
        );

        let single_hash_utf8 = "# éééééé\na: 1\n";
        let slines = yaml_highlight_lines(single_hash_utf8);
        assert_eq!(verbatim(&slines), single_hash_utf8);
        assert_eq!(slines[0].spans[0].cls, TokenClass::Comment);
        assert_eq!(
            classes_of(&slines, "1"),
            HashSet::from([TokenClass::Number])
        );

        let cloud_init = "## template: jinja\n#cloud-config\na: 1\n";
        let clines = yaml_highlight_lines(cloud_init);
        assert_eq!(verbatim(&clines), cloud_init);
        assert_eq!(clines[0].spans[0].cls, TokenClass::Keyword);
        assert_eq!(clines[1].spans[0].cls, TokenClass::Keyword);
        assert_eq!(
            classes_of(&clines, "a"),
            HashSet::from([TokenClass::PropertyName])
        );
    }
}
