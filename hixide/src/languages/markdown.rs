use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use html_escape::decode_html_entities;
use regex::Regex;

use crate::languages::classes::RecoloringHighlighter;
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, RenderInputExtent,
};
use crate::lines::compute_line_starts;
use crate::model::{
    CellAlign, Document, Line, Span, StructureKind, StructureNode, TableRow, TokenClass,
    flatten_structure,
};
use crate::width::columns;

//
// Source highlighting and heading structure
//

fn fence_opener_run(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first).count();
    (len >= 3).then_some(&trimmed[..len])
}

/// Color Markdown source lines while preserving literal source syntax.
pub fn highlight_markdown_lines(text: &str) -> Vec<Line> {
    let mut out = Vec::new();
    let mut fence: Option<String> = None;

    for t in text.split('\n') {
        let opener = fence_opener_run(t);
        if let Some(ref open_fence) = fence {
            let closing = opener.is_some() && t.trim_start().starts_with(open_fence.as_str());
            out.push(Line::single_span(
                t,
                if closing {
                    TokenClass::Punctuation
                } else {
                    TokenClass::String
                },
            ));
            if closing {
                fence = None;
            }
            continue;
        }
        if let Some(op) = opener {
            fence = Some(op.to_owned());
            out.push(Line::single_span(t, TokenClass::Punctuation));
            continue;
        }
        out.push(highlight_source_line(t));
    }
    out
}

fn is_source_heading_line(t: &str) -> bool {
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return false;
    }
    t[hashes..]
        .chars()
        .next()
        .is_none_or(char::is_whitespace)
}

fn is_source_rule_line(t: &str) -> bool {
    let trimmed = t.trim();
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if !matches!(first, '-' | '*' | '_') {
        return false;
    }
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if ch == first {
            count += 1;
        } else if !ch.is_whitespace() {
            return false;
        }
    }
    count >= 3
}

fn source_list_marker_chars(cps: &[char]) -> Option<(usize, usize, usize)> {
    let mut i = 0usize;
    while i < cps.len() && cps[i].is_whitespace() {
        i += 1;
    }
    let marker_start = i;
    if i >= cps.len() {
        return None;
    }
    let marker_len = if matches!(cps[i], '-' | '*' | '+') {
        1
    } else if cps[i].is_ascii_digit() {
        let mut digits = 0usize;
        while i + digits < cps.len() && digits < 9 && cps[i + digits].is_ascii_digit() {
            digits += 1;
        }
        if i + digits < cps.len() && matches!(cps[i + digits], '.' | ')') {
            digits + 1
        } else {
            return None;
        }
    } else {
        return None;
    };
    let after_marker = marker_start + marker_len;
    if after_marker < cps.len() && cps[after_marker].is_whitespace() {
        Some((marker_start, marker_len, after_marker + 1))
    } else {
        None
    }
}

fn highlight_source_line(t: &str) -> Line {
    if t.is_empty() {
        return Line::default();
    }
    if is_source_heading_line(t) {
        return Line::single_span(t, TokenClass::SectionHeader);
    }
    if t.trim_start().starts_with('>') {
        return Line::single_span(t, TokenClass::MarkdownQuote);
    }
    if is_source_rule_line(t) {
        return Line::single_span(t, TokenClass::Punctuation);
    }

    let cps: Vec<char> = t.chars().collect();
    let mut cls = vec![TokenClass::Plain; cps.len()];
    let mut start = 0usize;
    if let Some((marker_at, marker_len, next_start)) = source_list_marker_chars(&cps) {
        cls[marker_at..marker_at + marker_len].fill(TokenClass::Punctuation);
        start = next_start;
    }
    mark_source_inline(&cps, start, &mut cls);

    let mut spans = Vec::new();
    let mut s = 0usize;
    while s < cps.len() {
        let mut e = s + 1;
        while e < cps.len() && cls[e] == cls[s] {
            e += 1;
        }
        let seg: String = cps[s..e].iter().collect();
        spans.push(Span::simple(s, seg, cls[s]));
        s = e;
    }
    Line::with_spans(t, spans)
}

fn mark_source_inline(cps: &[char], from: usize, cls: &mut [TokenClass]) {
    let mut i = from;
    while i < cps.len() {
        if cps[i] == '`' {
            let mut n = 0usize;
            while i + n < cps.len() && cps[i + n] == '`' {
                n += 1;
            }
            let mut j = i + n;
            let mut close = None;
            while j < cps.len() {
                if cps[j] == '`' {
                    let mut m = 0usize;
                    while j + m < cps.len() && cps[j + m] == '`' {
                        m += 1;
                    }
                    if m == n {
                        close = Some(j + m);
                        break;
                    }
                    j += m;
                } else {
                    j += 1;
                }
            }
            if let Some(c) = close {
                cls[i..c].fill(TokenClass::String);
                i = c;
                continue;
            }
            i += n;
            continue;
        }
        if cps[i] == '['
            && let Some(rel_rb) = cps[i + 1..].iter().position(|&c| c == ']')
        {
            let rb = i + 1 + rel_rb;
            if cps.get(rb + 1) == Some(&'(')
                && let Some(rel_rp) = cps[rb + 2..].iter().position(|&c| c == ')')
            {
                let rp = rb + 2 + rel_rp;
                cls[i] = TokenClass::Punctuation;
                cls[rb] = TokenClass::Punctuation;
                cls[rb + 1] = TokenClass::Punctuation;
                cls[rp] = TokenClass::Punctuation;
                cls[rb + 2..rp].fill(TokenClass::String);
                i = rp + 1;
                continue;
            }
        }
        i += 1;
    }
}

pub fn markdown_document(text: &str) -> Document {
    let raw: Vec<&str> = text.split('\n').collect();
    let line_starts = compute_line_starts(text);
    let lines = highlight_markdown_lines(text);
    let structure = heading_tree(&raw, &line_starts, text.len());
    let flat_structure = flatten_structure(&structure);
    Document {
        text: text.to_owned(),
        lines,
        structure,
        flat_structure,
        definitions: HashMap::new(),
    }
}

pub fn create_markdown_highlighter(initial: &str) -> Box<dyn Highlighter> {
    Box::new(RecoloringHighlighter::new(initial, highlight_markdown_lines))
}

struct HeadingEntry {
    level: usize,
    title: String,
    line: usize,
}

fn parse_nav_heading(line: &str) -> Option<(usize, String)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &line[hashes..];
    if !after.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let title = after.trim();
    if title.is_empty() {
        return None;
    }
    Some((hashes, title.to_owned()))
}

fn heading_tree(raw: &[&str], line_starts: &[usize], text_len: usize) -> Vec<StructureNode> {
    let mut heads = Vec::new();
    let mut fence: Option<String> = None;
    for (i, &line) in raw.iter().enumerate() {
        let opener = fence_opener_run(line);
        if let Some(ref f) = fence {
            if opener.is_some() && line.trim_start().starts_with(f.as_str()) {
                fence = None;
            }
            continue;
        }
        if let Some(op) = opener {
            fence = Some(op.to_owned());
            continue;
        }
        if let Some((level, title)) = parse_nav_heading(line) {
            heads.push(HeadingEntry {
                level,
                title,
                line: i,
            });
        }
    }

    let line_end = |line: usize| -> usize {
        if line + 1 < line_starts.len() {
            line_starts[line + 1] - 1
        } else {
            text_len
        }
    };

    fn build(
        heads: &[HeadingEntry],
        raw: &[&str],
        line_starts: &[usize],
        line_end: &dyn Fn(usize) -> usize,
        from: usize,
        level: usize,
        depth: usize,
    ) -> (Vec<StructureNode>, usize) {
        let mut nodes = Vec::new();
        let mut k = from;
        while k < heads.len() && heads[k].level >= level {
            if heads[k].level > level {
                let (sub_nodes, next) =
                    build(heads, raw, line_starts, line_end, k, heads[k].level, depth);
                nodes.extend(sub_nodes);
                k = next;
                continue;
            }
            let h = &heads[k];
            let (children, next) =
                build(heads, raw, line_starts, line_end, k + 1, h.level + 1, depth + 1);
            let raw_end_line = if next < heads.len() {
                heads[next].line.saturating_sub(1)
            } else {
                raw.len().saturating_sub(1)
            };
            let end_line = h.line.max(raw_end_line);
            let end_text = raw.get(end_line).copied().unwrap_or("");
            nodes.push(StructureNode {
                kind: StructureKind::Section,
                label: format!("{} {}", "#".repeat(h.level), h.title),
                name: Some(h.title.clone()),
                name_offset: None,
                start_line: h.line,
                end_line,
                start_col: 0,
                end_col: end_text.chars().count(),
                start_offset: line_starts[h.line],
                end_offset: line_end(end_line),
                depth,
                children,
                meta: None,
                ast_kinds: Vec::new(),
            });
            k = next;
        }
        (nodes, k)
    }

    build(&heads, raw, line_starts, &line_end, 0, 1, 0).0
}

/// Project Markdown headings shown in a diff hunk onto navigable hunk section nodes.
pub fn markdown_heading_nodes(
    headings: &[StructureNode],
    line_to_diff: &HashMap<usize, usize>,
    hunk_end: usize,
    diff_line_starts: &[usize],
    raw_lines: &[&str],
) -> Vec<StructureNode> {
    let mut shown: Vec<(&StructureNode, usize)> = headings
        .iter()
        .filter_map(|node| line_to_diff.get(&node.start_line).map(|&dl| (node, dl)))
        .collect();
    if shown.is_empty() {
        return Vec::new();
    }
    shown.sort_by_key(|&(_, dl)| dl);

    let mut new_side: Vec<usize> = line_to_diff.values().copied().collect();
    new_side.sort_unstable();

    let mut stack: Vec<(usize, usize)> = Vec::new();
    shown
        .iter()
        .enumerate()
        .map(|(i, &(node, diff_line))| {
            while stack.last().is_some_and(|&(lvl, _)| lvl >= node.depth) {
                stack.pop();
            }
            let depth = stack.last().map_or(2, |&(_, d)| d + 1);
            stack.push((node.depth, depth));

            let boundary = shown
                .get(i + 1)
                .map_or(hunk_end + 1, |&(_, next_dl)| next_dl);
            let mut end = diff_line;
            for &d in &new_side {
                if d >= diff_line && d < boundary {
                    end = d;
                }
            }

            let end_text = raw_lines.get(end).copied().unwrap_or("");
            let start_text = raw_lines.get(diff_line).copied().unwrap_or("");
            let marker_chars = usize::from(!start_text.is_empty());
            let marker_bytes = start_text.chars().next().map_or(0, char::len_utf8);
            let has_bom =
                node.start_line == 0 && start_text[marker_bytes..].starts_with('\u{FEFF}');
            let code_start_cols = marker_chars + usize::from(has_bom);
            let code_start_bytes =
                marker_bytes + if has_bom { '\u{FEFF}'.len_utf8() } else { 0 };
            let start_char_len = start_text.chars().count();

            StructureNode {
                kind: StructureKind::Section,
                label: node.label.clone(),
                name: node.name.clone(),
                name_offset: None,
                start_line: diff_line,
                end_line: end,
                start_col: code_start_cols.min(start_char_len),
                end_col: end_text.chars().count(),
                start_offset: diff_line_starts[diff_line] + code_start_bytes.min(start_text.len()),
                end_offset: diff_line_starts[end] + end_text.len(),
                depth,
                children: Vec::new(),
                meta: None,
                ast_kinds: Vec::new(),
            }
        })
        .collect()
}

//
// 1-to-1 line-topology terminal Markdown renderer
//

#[derive(Debug, Clone)]
struct RichStyle {
    cls: TokenClass,
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    href: Option<String>,
}

impl RichStyle {
    fn plain(cls: TokenClass) -> Self {
        Self {
            cls,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            href: None,
        }
    }
}

#[derive(Default)]
struct RichStylePatch {
    cls: Option<TokenClass>,
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    href: Option<String>,
}

struct RichLine {
    text: String,
    spans: Vec<Span>,
    char_len: usize,
    source_hidden: bool,
    continues: bool,
    hang: Option<String>,
    preformatted: bool,
    hard_breaks: HashSet<usize>,
}

impl RichLine {
    fn new() -> Self {
        Self {
            text: String::new(),
            spans: Vec::new(),
            char_len: 0,
            source_hidden: false,
            continues: false,
            hang: None,
            preformatted: false,
            hard_breaks: HashSet::new(),
        }
    }

    fn append(&mut self, value: &str, style: &RichStyle) {
        if value.is_empty() {
            return;
        }
        let added_chars = value.chars().count();
        let candidate = Span {
            col: self.char_len,
            text: String::new(),
            cls: style.cls,
            bracket_depth: None,
            exact_definition_name: None,
            exact_definition_display_name: None,
            bold: style.bold,
            italic: style.italic,
            underline: style.underline,
            strikethrough: style.strikethrough,
            href: style.href.clone(),
        };
        if let Some(last) = self.spans.last_mut()
            && same_rich_style(last, &candidate)
        {
            last.text.push_str(value);
        } else {
            let mut span = candidate;
            span.text = value.to_owned();
            self.spans.push(span);
        }
        self.text.push_str(value);
        self.char_len += added_chars;
    }

    fn append_line(&mut self, line: &Line, extra: &RichStylePatch) {
        if line.rendered_source_hidden {
            self.source_hidden = true;
        }
        if line.spans.is_empty() && !line.text.is_empty() {
            self.append(
                &line.text,
                &RichStyle {
                    cls: extra.cls.unwrap_or(TokenClass::Plain),
                    bold: extra.bold,
                    italic: extra.italic,
                    underline: extra.underline,
                    strikethrough: extra.strikethrough,
                    href: extra.href.clone(),
                },
            );
            return;
        }
        for span in &line.spans {
            self.append(
                &span.text,
                &RichStyle {
                    cls: extra.cls.unwrap_or(span.cls),
                    bold: extra.bold || span.bold,
                    italic: extra.italic || span.italic,
                    underline: extra.underline || span.underline,
                    strikethrough: extra.strikethrough || span.strikethrough,
                    href: extra.href.clone().or_else(|| span.href.clone()),
                },
            );
        }
    }

    fn break_hard(&mut self, style: &RichStyle) {
        self.hard_breaks.insert(self.text.len());
        self.append("\n", style);
    }

    fn hide_source(&mut self) {
        self.source_hidden = true;
    }

    fn mark_continues(&mut self) {
        self.continues = true;
    }

    fn set_hang(&mut self, hang: String) {
        self.hang = Some(hang);
    }

    fn mark_preformatted(&mut self) {
        self.preformatted = true;
    }

    fn into_line(self) -> Line {
        Line {
            text: self.text,
            spans: self.spans,
            comment_is_code: false,
            bg: None,
            rendered_source_hidden: self.source_hidden,
            continues: self.continues,
            hang: self.hang,
            preformatted: self.preformatted,
            table: None,
        }
    }
}

fn same_rich_style(a: &Span, b: &Span) -> bool {
    a.cls == b.cls
        && a.bold == b.bold
        && a.italic == b.italic
        && a.underline == b.underline
        && a.strikethrough == b.strikethrough
        && a.href == b.href
}

fn empty_line() -> Line {
    Line::default()
}

fn hidden_line() -> Line {
    Line {
        rendered_source_hidden: true,
        ..Line::default()
    }
}

fn single_styled_line(text: &str, cls: TokenClass) -> Line {
    if text.is_empty() {
        empty_line()
    } else {
        Line::single_span(text, cls)
    }
}

fn preformatted_line(mut line: Line) -> Line {
    line.preformatted = true;
    line
}

fn normalize_markdown_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\r' {
            out.push_str(&text[last..i]);
            if i + 1 < bytes.len() && bytes[i + 1] != b'\n' {
                out.push(' ');
            }
            last = i + 1;
        }
    }
    out.push_str(&text[last..]);
    out
}

/// Render Markdown for terminal reading while keeping exactly one display line per source line.
pub fn render_markdown_lines(text: &str) -> Vec<Line> {
    let normalized = normalize_markdown_text(text);
    let refs = collect_reference_links(&normalized);
    render_markdown_blocks(&normalized, &refs)
}

type RefMap = HashMap<String, String>;

fn normalize_ref_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn unescape_markdown_punct(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if bytes[i] == b'\\'
            && let Some(&next) = bytes.get(i + 1)
            && next.is_ascii_punctuation()
        {
            out.push(next as char);
            i += 2;
            continue;
        }
        let ch = input[i..].chars().next().expect("valid utf8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Attempt to parse a `[label]: destination "optional title"` definition starting at `lines[idx]`.
/// Returns `(normalized_label, href, last_line_index_inclusive)`.
fn parse_reference_def(lines: &[&str], idx: usize) -> Option<(String, String, usize)> {
    let line = lines[idx];
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    if !rest.starts_with('[') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut p = 1usize;
    let mut escaped = false;
    let mut close_bracket = None;
    while p < bytes.len() {
        if escaped {
            escaped = false;
            p += 1;
            continue;
        }
        if bytes[p] == b'\\' {
            escaped = true;
            p += 1;
            continue;
        }
        if bytes[p] == b'[' {
            return None;
        }
        if bytes[p] == b']' {
            close_bracket = Some(p);
            break;
        }
        p += 1;
    }
    let cb = close_bracket?;
    if bytes.get(cb + 1) != Some(&b':') {
        return None;
    }
    let raw_label = &rest[1..cb];
    let norm_label = normalize_ref_label(raw_label);
    if norm_label.is_empty() || raw_label.chars().count() > 999 {
        return None;
    }

    let after_colon = rest[cb + 2..].trim_start_matches([' ', '\t']);
    let (dest_src, mut cur_line) = if after_colon.is_empty() {
        let next_line = *lines.get(idx + 1)?;
        let trimmed_next = next_line.trim_start_matches([' ', '\t']);
        if trimmed_next.is_empty() {
            return None;
        }
        (trimmed_next, idx + 1)
    } else {
        (after_colon, idx)
    };

    let (raw_href, after_dest) = if let Some(inner) = dest_src.strip_prefix('<') {
        let mut q = 0usize;
        let ibytes = inner.as_bytes();
        let mut found_gt = None;
        while q < ibytes.len() {
            if ibytes[q] == b'\\' {
                q += 2;
                continue;
            }
            if ibytes[q] == b'<' {
                return None;
            }
            if ibytes[q] == b'>' {
                found_gt = Some(q);
                break;
            }
            q += 1;
        }
        let gt = found_gt?;
        (&inner[..gt], &inner[gt + 1..])
    } else {
        let end = dest_src
            .find([' ', '\t'])
            .unwrap_or(dest_src.len());
        if end == 0 {
            return None;
        }
        let candidate = &dest_src[..end];
        if candidate.chars().any(|c| (c as u32) < 0x20 || c == '\x7f') {
            return None;
        }
        (candidate, &dest_src[end..])
    };

    let after_ws = after_dest.trim_start_matches([' ', '\t']);
    if !after_ws.is_empty() {
        if after_ws.len() == after_dest.len() {
            return None;
        }
        if !matches_single_line_title(after_ws) {
            return None;
        }
    } else if cur_line + 1 < lines.len() {
        let next_trimmed = lines[cur_line + 1].trim_matches([' ', '\t']);
        if !next_trimmed.is_empty() && matches_single_line_title(next_trimmed) {
            cur_line += 1;
        }
    }

    let href = decode_entities_strict(&unescape_markdown_punct(raw_href));
    Some((norm_label, href, cur_line))
}

fn matches_single_line_title(s: &str) -> bool {
    let s = s.trim_end_matches([' ', '\t']);
    if s.len() < 2 {
        return false;
    }
    let open = s.as_bytes()[0];
    let expected_close = match open {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return false,
    };
    let bytes = s.as_bytes();
    let mut i = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if open == b'(' && bytes[i] == b'(' {
            return false;
        }
        if bytes[i] == expected_close {
            return i + 1 == bytes.len();
        }
        i += 1;
    }
    false
}

fn collect_reference_links(text: &str) -> RefMap {
    let mut refs = RefMap::new();
    collect_refs_in_block(text, &mut refs);
    refs
}

fn collect_refs_in_block(text: &str, refs: &mut RefMap) {
    let raw_lines: Vec<&str> = text.split('\n').collect();
    let mut i = 0usize;
    let mut in_paragraph = false;

    while i < raw_lines.len() {
        let line = raw_lines[i];
        if line.trim_matches([' ', '\t']).is_empty() {
            in_paragraph = false;
            i += 1;
            continue;
        }
        if let Some(fence) = opening_fence(line) {
            in_paragraph = false;
            i += 1;
            while i < raw_lines.len() && !is_closing_fence(raw_lines[i], &fence) {
                i += 1;
            }
            i += 1;
            continue;
        }
        if !in_paragraph && (line.starts_with("    ") || line.starts_with('\t')) {
            i += 1;
            while i < raw_lines.len()
                && (raw_lines[i].trim_matches([' ', '\t']).is_empty()
                    || raw_lines[i].starts_with("    ")
                    || raw_lines[i].starts_with('\t'))
            {
                i += 1;
            }
            continue;
        }
        if strip_one_quote_marker(line).is_some() {
            in_paragraph = false;
            let start = i;
            i += 1;
            while i < raw_lines.len() && strip_one_quote_marker(raw_lines[i]).is_some() {
                i += 1;
            }
            let inner: String = raw_lines[start..i]
                .iter()
                .map(|&l| strip_one_quote_marker(l).map_or(l, |(_, body)| body))
                .collect::<Vec<_>>()
                .join("\n");
            collect_refs_in_block(&inner, refs);
            continue;
        }
        if !in_paragraph
            && let Some((label, href, end_line)) = parse_reference_def(&raw_lines, i)
        {
            refs.entry(label).or_insert(href);
            i = end_line + 1;
            continue;
        }
        if parse_atx_heading(line).is_some() || is_thematic_rule(line) {
            in_paragraph = false;
            i += 1;
            continue;
        }
        in_paragraph = true;
        i += 1;
    }
}

#[derive(Debug, Clone)]
struct Fence {
    marker: u8,
    length: usize,
    indent: usize,
}

fn opening_fence(line: &str) -> Option<Fence> {
    let bytes = line.as_bytes();
    let indent = bytes.iter().take_while(|&&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let first = *rest.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let length = rest.bytes().take_while(|&b| b == first).count();
    if length < 3 {
        return None;
    }
    let info = &rest[length..];
    if first == b'`' && info.contains('`') {
        return None;
    }
    Some(Fence {
        marker: first,
        length,
        indent,
    })
}

fn is_closing_fence(line: &str, fence: &Fence) -> bool {
    let bytes = line.as_bytes();
    let indent = bytes.iter().take_while(|&&b| b == b' ').count();
    if indent > 3 {
        return false;
    }
    let rest = &line[indent..];
    let run = rest.bytes().take_while(|&b| b == fence.marker).count();
    run >= fence.length && rest[run..].trim_matches([' ', '\t']).is_empty()
}

fn strip_fence_indent(line: &str, indent: usize) -> &str {
    let remove = line.bytes().take(indent).take_while(|&b| b == b' ').count();
    &line[remove..]
}

fn is_thematic_rule(line: &str) -> bool {
    let bytes = line.as_bytes();
    let indent = bytes.iter().take_while(|&&b| b == b' ').count();
    if indent > 3 {
        return false;
    }
    let rest = &line[indent..];
    let Some(&ch) = rest.as_bytes().first() else {
        return false;
    };
    if !matches!(ch, b'*' | b'-' | b'_') {
        return false;
    }
    let mut count = 0usize;
    for &b in rest.as_bytes() {
        if b == ch {
            count += 1;
        } else if b != b' ' && b != b'\t' {
            return false;
        }
    }
    count >= 3
}

fn is_setext_underline(line: &str) -> bool {
    let bytes = line.as_bytes();
    let indent = bytes.iter().take_while(|&&b| b == b' ').count();
    if indent > 3 {
        return false;
    }
    let rest = line[indent..].trim_end_matches([' ', '\t']);
    let Some(&first) = rest.as_bytes().first() else {
        return false;
    };
    matches!(first, b'=' | b'-') && rest.bytes().all(|b| b == first)
}

fn parse_atx_heading(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let indent = bytes.iter().take_while(|&&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    if !after.is_empty() && !after.starts_with([' ', '\t']) {
        return None;
    }
    let trimmed = after.trim_matches([' ', '\t']);
    if trimmed.bytes().all(|b| b == b'#') {
        return Some("");
    }
    let trailing_hashes = trimmed.bytes().rev().take_while(|&b| b == b'#').count();
    if trailing_hashes > 0 {
        let before_hashes = &trimmed[..trimmed.len() - trailing_hashes];
        if before_hashes.ends_with([' ', '\t']) {
            return Some(before_hashes.trim_end_matches([' ', '\t']));
        }
    }
    Some(trimmed)
}

fn strip_one_quote_marker(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut ws = 0usize;
    while ws < 3 && ws < bytes.len() && matches!(bytes[ws], b' ' | b'\t') {
        ws += 1;
    }
    if bytes.get(ws) != Some(&b'>') {
        return None;
    }
    let indent = &line[..ws];
    let after_gt = ws + 1;
    let body_start = if matches!(bytes.get(after_gt), Some(b' ' | b'\t')) {
        after_gt + 1
    } else {
        after_gt
    };
    Some((indent, &line[body_start..]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HtmlBlockKind {
    RawContainer,
    Comment,
    ProcessingInstruction,
    Declaration,
    Cdata,
    StandardTag,
    CompleteTagLine,
}

fn is_standard_block_html_tag(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "base"
            | "basefont"
            | "blockquote"
            | "body"
            | "caption"
            | "center"
            | "col"
            | "colgroup"
            | "dd"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "frame"
            | "frameset"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "header"
            | "hr"
            | "html"
            | "iframe"
            | "legend"
            | "li"
            | "link"
            | "main"
            | "menu"
            | "menuitem"
            | "nav"
            | "noframes"
            | "ol"
            | "optgroup"
            | "option"
            | "p"
            | "param"
            | "search"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "title"
            | "tr"
            | "track"
            | "ul"
    )
}

fn html_block_kind(line: &str, interrupting_paragraph: bool) -> Option<HtmlBlockKind> {
    let bytes = line.as_bytes();
    let indent = bytes.iter().take_while(|&&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    if !rest.starts_with('<') {
        return None;
    }
    if rest.starts_with("<!--") {
        return Some(HtmlBlockKind::Comment);
    }
    if rest.starts_with("<?") {
        return Some(HtmlBlockKind::ProcessingInstruction);
    }
    if rest.starts_with("<![CDATA[") {
        return Some(HtmlBlockKind::Cdata);
    }
    if rest.starts_with("<!") && rest.as_bytes().get(2).is_some_and(u8::is_ascii_alphabetic) {
        return Some(HtmlBlockKind::Declaration);
    }
    if raw_html_block_tag(line).is_some() {
        return Some(HtmlBlockKind::RawContainer);
    }

    let tag_start = if rest.starts_with("</") { 2 } else { 1 };
    let tag_bytes = &rest.as_bytes()[tag_start..];
    if tag_bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        let len = tag_bytes
            .iter()
            .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'-')
            .count();
        let raw_tag = &rest[tag_start..tag_start + len];
        let delim = rest.as_bytes().get(tag_start + len).copied();
        let valid_delim = delim.is_none()
            || matches!(delim, Some(b' ' | b'\t' | b'>'))
            || (delim == Some(b'/') && rest.as_bytes().get(tag_start + len + 1) == Some(&b'>'));
        if valid_delim && is_standard_block_html_tag(&raw_tag.to_ascii_lowercase()) {
            return Some(HtmlBlockKind::StandardTag);
        }
    }

    if !interrupting_paragraph
        && !rest.starts_with("<!")
        && !rest.starts_with("<?")
        && parse_angle_autolink(rest).is_none()
        && let Some(end) = html_markup_end(rest, 0)
        && rest[end..].trim_matches([' ', '\t']).is_empty()
    {
        return Some(HtmlBlockKind::CompleteTagLine);
    }
    None
}

fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.len() > haystack.len() {
        return false;
    }
    let hbytes = haystack.as_bytes();
    let nbytes = needle_lower.as_bytes();
    for i in 0..=(hbytes.len() - nbytes.len()) {
        if hbytes[i..i + nbytes.len()].eq_ignore_ascii_case(nbytes) {
            return true;
        }
    }
    false
}

fn html_block_ends_on_line(kind: HtmlBlockKind, line: &str) -> bool {
    match kind {
        HtmlBlockKind::RawContainer => {
            contains_ascii_case_insensitive(line, "</script>")
                || contains_ascii_case_insensitive(line, "</pre>")
                || contains_ascii_case_insensitive(line, "</style>")
                || contains_ascii_case_insensitive(line, "</textarea>")
        }
        HtmlBlockKind::Comment => line.contains("-->"),
        HtmlBlockKind::ProcessingInstruction => line.contains("?>"),
        HtmlBlockKind::Declaration => line.contains('>'),
        HtmlBlockKind::Cdata => line.contains("]]>"),
        HtmlBlockKind::StandardTag | HtmlBlockKind::CompleteTagLine => false,
    }
}

#[derive(Debug, Clone)]
struct ParsedListMarker<'a> {
    indent: &'a str,
    marker: &'a str,
    space: &'a str,
    rest: &'a str,
    unordered: bool,
    number_is_one: bool,
}

fn parse_list_marker(line: &str, max_three_spaces: bool) -> Option<ParsedListMarker<'_>> {
    if is_thematic_rule(line) {
        return None;
    }
    let bytes = line.as_bytes();
    let mut ws = 0usize;
    let mut cols = 0usize;
    while ws < bytes.len() && matches!(bytes[ws], b' ' | b'\t') {
        let step_cols = if bytes[ws] == b'\t' {
            4 - (cols % 4)
        } else {
            1
        };
        if max_three_spaces && cols + step_cols > 3 {
            return None;
        }
        cols += step_cols;
        ws += 1;
    }
    let indent = &line[..ws];
    let after_indent = &line[ws..];
    let abytes = after_indent.as_bytes();
    let first = *abytes.first()?;

    let (marker_len, unordered, number_is_one) = if matches!(first, b'-' | b'*' | b'+') {
        (1, true, false)
    } else if first.is_ascii_digit() {
        let digits = abytes
            .iter()
            .take(9)
            .take_while(|&&b| b.is_ascii_digit())
            .count();
        if abytes.get(digits).is_some_and(|b| b.is_ascii_digit()) {
            return None;
        }
        if !matches!(abytes.get(digits), Some(b'.' | b')')) {
            return None;
        }
        let num_str = &after_indent[..digits];
        let is_one = num_str.parse::<u64>().ok() == Some(1);
        (digits + 1, false, is_one)
    } else {
        return None;
    };

    let marker = &after_indent[..marker_len];
    let tail = &after_indent[marker_len..];
    if tail.is_empty() {
        return Some(ParsedListMarker {
            indent,
            marker,
            space: "",
            rest: "",
            unordered,
            number_is_one,
        });
    }
    let sp_len = tail
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    if sp_len == 0 {
        return None;
    }
    Some(ParsedListMarker {
        indent,
        marker,
        space: &tail[..sp_len],
        rest: &tail[sp_len..],
        unordered,
        number_is_one,
    })
}

fn can_list_interrupt_paragraph(line: &str) -> bool {
    let Some(m) = parse_list_marker(line, true) else {
        return false;
    };
    if m.rest.trim_matches([' ', '\t']).is_empty() {
        return false;
    }
    m.unordered || m.number_is_one
}

fn leading_columns(line: &str) -> usize {
    let mut cols = 0usize;
    for b in line.bytes() {
        if b == b' ' {
            cols += 1;
        } else if b == b'\t' {
            cols += 4 - (cols % 4);
        } else {
            break;
        }
    }
    cols
}

fn strip_container_indent(line: &str, width: usize) -> String {
    let mut cols = 0usize;
    let mut idx = 0usize;
    let bytes = line.as_bytes();
    while idx < bytes.len() && cols < width {
        if bytes[idx] == b' ' {
            cols += 1;
            idx += 1;
        } else if bytes[idx] == b'\t' {
            let tab_cols = 4 - (cols % 4);
            if cols + tab_cols <= width {
                cols += tab_cols;
                idx += 1;
            } else {
                let leftover = cols + tab_cols - width;
                let mut out = " ".repeat(leftover);
                out.push_str(&line[idx + 1..]);
                return out;
            }
        } else {
            break;
        }
    }
    line[idx..].to_owned()
}

struct ListItemSpan {
    start: usize,
    end: usize,
    indent: String,
    display_marker: String,
    inner: Vec<String>,
}

fn parse_list_item(raw_lines: &[&str], start: usize) -> Option<ListItemSpan> {
    let marker = parse_list_marker(raw_lines[start], true)?;
    let indent_cols = leading_columns(marker.indent);
    let base = indent_cols + marker.marker.len();
    let first_empty = marker.rest.trim_matches([' ', '\t']).is_empty();
    let space_cols = marker
        .space
        .bytes()
        .fold(base, |c, b| if b == b'\t' { c + 4 - (c % 4) } else { c + 1 })
        - base;
    let child_indent = if first_empty || space_cols > 4 {
        base + 1
    } else {
        base + space_cols
    };

    let mut first_content = if !first_empty && space_cols > 4 {
        format!("{}{}", " ".repeat(space_cols - 1), marker.rest)
    } else {
        marker.rest.to_owned()
    };

    let mut task_checkbox: Option<bool> = None;
    if let Some(after_open) = first_content.strip_prefix('[')
        && let Some(box_ch) = after_open.chars().next()
        && matches!(box_ch, ' ' | 'x' | 'X')
        && let Some(after_box) = after_open[1..].strip_prefix(']')
        && after_box.starts_with([' ', '\t'])
    {
        task_checkbox = Some(box_ch != ' ');
        first_content = after_box.trim_start_matches([' ', '\t']).to_owned();
    }

    let mut display_marker = if marker.unordered {
        "• ".to_owned()
    } else {
        let normalized_num = marker.marker.strip_suffix(')').map_or_else(
            || marker.marker.to_owned(),
            |prefix| format!("{prefix}."),
        );
        format!("{normalized_num} ")
    };
    if let Some(checked) = task_checkbox {
        let cb = if checked { "☑ " } else { "☐ " };
        if marker.unordered {
            display_marker = cb.to_owned();
        } else {
            display_marker.push_str(cb);
        }
    }

    let mut end = start + 1;
    let mut prev_was_prose = !first_empty;
    while end < raw_lines.len() {
        let mut next_non_blank = end;
        while next_non_blank < raw_lines.len()
            && raw_lines[next_non_blank].trim_matches([' ', '\t']).is_empty()
        {
            next_non_blank += 1;
        }
        if next_non_blank >= raw_lines.len() {
            break;
        }
        let next_line = raw_lines[next_non_blank];
        let next_cols = leading_columns(next_line);
        if next_cols >= child_indent {
            end = next_non_blank + 1;
            prev_was_prose = true;
            continue;
        }
        if next_non_blank == end
            && prev_was_prose
            && parse_list_marker(next_line, true).is_none()
            && !is_thematic_rule(next_line)
            && opening_fence(next_line).is_none()
            && parse_atx_heading(next_line).is_none()
            && strip_one_quote_marker(next_line).is_none()
            && html_block_kind(next_line, true).is_none()
            && !starts_table_at(raw_lines, next_non_blank)
        {
            end = next_non_blank + 1;
            continue;
        }
        break;
    }

    let mut inner = Vec::with_capacity(end - start);
    inner.push(first_content);
    for &line in &raw_lines[start + 1..end] {
        inner.push(strip_container_indent(line, child_indent));
    }

    Some(ListItemSpan {
        start,
        end,
        indent: marker.indent.to_owned(),
        display_marker,
        inner,
    })
}

fn starts_table_at(raw_lines: &[&str], idx: usize) -> bool {
    let Some(&delim_line) = raw_lines.get(idx + 1) else {
        return false;
    };
    let Some(align) = table_alignment(delim_line) else {
        return false;
    };
    split_table_cells(raw_lines[idx]).is_some_and(|hdr| hdr.len() == align.len())
}

fn render_markdown_blocks(text: &str, refs: &RefMap) -> Vec<Line> {
    let raw_lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<Line> = raw_lines
        .iter()
        .map(|&line| render_markdown_source_line(line, refs))
        .collect();
    let line_starts = compute_line_starts(text);
    let mut declarations: Vec<(usize, usize)> = Vec::new();

    let mut i = 0usize;
    while i < raw_lines.len() {
        let line = raw_lines[i];

        if line.trim_matches([' ', '\t']).is_empty() {
            out[i] = empty_line();
            i += 1;
            continue;
        }

        if let Some(fence) = opening_fence(line) {
            let start = i;
            i += 1;
            while i < raw_lines.len() && !is_closing_fence(raw_lines[i], &fence) {
                i += 1;
            }
            if i < raw_lines.len() {
                i += 1;
            }
            let rendered = render_fenced_code_block(&raw_lines[start..i], &fence);
            for (k, rline) in rendered.into_iter().enumerate() {
                out[start + k] = rline;
            }
            continue;
        }

        if leading_columns(line) >= 4 {
            let start = i;
            i += 1;
            while i < raw_lines.len()
                && (raw_lines[i].trim_matches([' ', '\t']).is_empty()
                    || leading_columns(raw_lines[i]) >= 4)
            {
                i += 1;
            }
            let mut code_end = i;
            while code_end > start + 1
                && raw_lines[code_end - 1].trim_matches([' ', '\t']).is_empty()
            {
                code_end -= 1;
            }
            for (k, &src_line) in raw_lines[start..code_end].iter().enumerate() {
                let stripped = src_line
                    .strip_prefix("    ")
                    .or_else(|| src_line.strip_prefix('\t'))
                    .unwrap_or_else(|| strip_fence_indent(src_line, 4));
                out[start + k] =
                    preformatted_line(single_styled_line(stripped, TokenClass::String));
            }
            i = code_end;
            continue;
        }

        if let Some(title) = parse_atx_heading(line) {
            let mut heading = render_inline_line(title, TokenClass::SectionHeader, refs, true);
            heading.rendered_source_hidden = true;
            let mut split = split_rich_line(&heading, 1, &HashSet::new());
            out[i] = split.pop().unwrap_or_else(hidden_line);
            i += 1;
            continue;
        }

        if let Some((_, _, def_end)) = parse_reference_def(&raw_lines, i) {
            for slot in &mut out[i..=def_end] {
                *slot = hidden_line();
            }
            i = def_end + 1;
            continue;
        }

        if is_thematic_rule(line) {
            out[i] = single_styled_line("────────────────────────────────", TokenClass::Punctuation);
            i += 1;
            continue;
        }

        if strip_one_quote_marker(line).is_some() {
            let start = i;
            let mut prev_had_prose = true;
            i += 1;
            while i < raw_lines.len() {
                if let Some((_, inner_body)) = strip_one_quote_marker(raw_lines[i]) {
                    prev_had_prose = !inner_body.trim_matches([' ', '\t']).is_empty()
                        && opening_fence(inner_body).is_none()
                        && parse_atx_heading(inner_body).is_none()
                        && !is_thematic_rule(inner_body);
                    i += 1;
                    continue;
                }
                let cand = raw_lines[i];
                if prev_had_prose
                    && !cand.trim_matches([' ', '\t']).is_empty()
                    && opening_fence(cand).is_none()
                    && parse_atx_heading(cand).is_none()
                    && !is_thematic_rule(cand)
                    && parse_list_marker(cand, true).is_none()
                    && html_block_kind(cand, true).is_none()
                    && !starts_table_at(&raw_lines, i)
                {
                    i += 1;
                    continue;
                }
                break;
            }
            let rendered = render_blockquote_block(&raw_lines[start..i], refs);
            for (k, rline) in rendered.into_iter().enumerate() {
                out[start + k] = rline;
            }
            continue;
        }

        if starts_table_at(&raw_lines, i) {
            let align = table_alignment(raw_lines[i + 1]).expect("checked table align");
            let start = i;
            i += 2;
            while i < raw_lines.len() {
                let row_line = raw_lines[i];
                if row_line.trim_matches([' ', '\t']).is_empty()
                    || opening_fence(row_line).is_some()
                    || parse_atx_heading(row_line).is_some()
                    || is_thematic_rule(row_line)
                    || strip_one_quote_marker(row_line).is_some()
                    || parse_list_marker(row_line, true).is_some()
                    || html_block_kind(row_line, true).is_some()
                {
                    break;
                }
                if split_table_cells(row_line).is_some_and(|cells| cells.len() == align.len()) {
                    i += 1;
                } else {
                    break;
                }
            }
            let rendered = render_table_block(&raw_lines[start..i], refs);
            for (k, rline) in rendered.into_iter().enumerate() {
                out[start + k] = rline;
            }
            continue;
        }

        if let Some(item) = parse_list_item(&raw_lines, i) {
            let rendered = render_list_item_span(&item, &raw_lines, refs);
            for (k, rline) in rendered.into_iter().enumerate() {
                out[item.start + k] = rline;
            }
            i = item.end;
            continue;
        }

        if let Some(kind) = html_block_kind(line, false) {
            let start = i;
            if html_block_ends_on_line(kind, line) {
                i += 1;
            } else {
                i += 1;
                while i < raw_lines.len() {
                    if matches!(
                        kind,
                        HtmlBlockKind::StandardTag | HtmlBlockKind::CompleteTagLine
                    ) && raw_lines[i].trim_matches([' ', '\t']).is_empty()
                    {
                        break;
                    }
                    if html_block_ends_on_line(kind, raw_lines[i]) {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            let rendered = render_html_block(&raw_lines[start..i], refs);
            for (k, rline) in rendered.into_iter().enumerate() {
                out[start + k] = rline;
            }
            let token_start = line_starts[start];
            let token_end = if i < line_starts.len() {
                line_starts[i]
            } else {
                text.len()
            };
            declarations.extend(html_declaration_ranges(text, token_start, token_end));
            continue;
        }

        // Paragraph or Setext heading.
        let start = i;
        let mut setext = false;
        i += 1;
        while i < raw_lines.len() {
            let next = raw_lines[i];
            if is_setext_underline(next) {
                setext = true;
                i += 1;
                break;
            }
            if next.trim_matches([' ', '\t']).is_empty()
                || opening_fence(next).is_some()
                || parse_atx_heading(next).is_some()
                || is_thematic_rule(next)
                || strip_one_quote_marker(next).is_some()
                || html_block_kind(next, true).is_some()
                || starts_table_at(&raw_lines, i)
                || can_list_interrupt_paragraph(next)
            {
                break;
            }
            i += 1;
        }

        if setext {
            let heading_body = raw_lines[start..i - 1].join("\n");
            let trimmed_body = heading_body.trim_matches([' ', '\t']);
            let (mut heading_line, hard_breaks) =
                render_inline_rich(trimmed_body, TokenClass::SectionHeader, refs, true);
            heading_line.rendered_source_hidden = true;
            let rendered = split_rich_line(&heading_line, i - start, &hard_breaks);
            for (k, rline) in rendered.into_iter().enumerate() {
                out[start + k] = rline;
            }
        } else {
            let para_body = raw_lines[start..i].join("\n");
            let (para_line, hard_breaks) =
                render_inline_rich(&para_body, TokenClass::Plain, refs, true);
            let rendered = split_rich_line(&para_line, i - start, &hard_breaks);
            for (k, rline) in rendered.into_iter().enumerate() {
                out[start + k] = rline;
            }
        }
    }

    apply_html_declarations(text, &raw_lines, &mut out, &declarations, refs);
    out
}

fn render_fenced_code_block(source: &[&str], fence: &Fence) -> Vec<Line> {
    source
        .iter()
        .enumerate()
        .map(|(i, &line)| {
            if i == 0 || (i + 1 == source.len() && is_closing_fence(line, fence)) {
                hidden_line()
            } else {
                preformatted_line(single_styled_line(
                    strip_fence_indent(line, fence.indent),
                    TokenClass::String,
                ))
            }
        })
        .collect()
}

fn render_blockquote_block(source: &[&str], refs: &RefMap) -> Vec<Line> {
    let mut inner = Vec::with_capacity(source.len());
    let mut prefixes = Vec::with_capacity(source.len());
    let mut removed_marker = false;
    for &line in source {
        if let Some((indent, body)) = strip_one_quote_marker(line) {
            removed_marker = true;
            prefixes.push(format!("{indent}│ "));
            inner.push(body);
        } else {
            prefixes.push("│ ".to_owned());
            inner.push(line);
        }
    }
    if !removed_marker {
        return source
            .iter()
            .map(|&l| render_markdown_source_line(l, refs))
            .collect();
    }
    let rendered = render_markdown_blocks(&inner.join("\n"), refs);
    rendered
        .into_iter()
        .enumerate()
        .map(|(i, rline)| {
            let prefix = prefixes.get(i).map_or("│ ", String::as_str);
            prepend_line(prefix, &rline, TokenClass::MarkdownQuote, prefix)
        })
        .collect()
}

fn render_list_item_span(item: &ListItemSpan, raw_lines: &[&str], refs: &RefMap) -> Vec<Line> {
    let rendered = render_markdown_blocks(&item.inner.join("\n"), refs);
    let hang = format!(
        "{}{}",
        item.indent,
        " ".repeat(item.display_marker.chars().count())
    );
    let len = item.end - item.start;
    let mut out = Vec::with_capacity(len);
    for offset in 0..len {
        let src_line = raw_lines[item.start + offset];
        if src_line.trim().is_empty() {
            out.push(empty_line());
            continue;
        }
        let prefix = if offset == 0 {
            format!("{}{}", item.indent, item.display_marker)
        } else {
            hang.clone()
        };
        let cls = if offset == 0 {
            TokenClass::Punctuation
        } else {
            TokenClass::Plain
        };
        let content = rendered.get(offset).cloned().unwrap_or_else(empty_line);
        out.push(prepend_line(&prefix, &content, cls, &hang));
    }
    out
}

fn prepend_line(prefix: &str, content: &Line, cls: TokenClass, hang: &str) -> Line {
    let mut line = RichLine::new();
    line.append(prefix, &RichStyle::plain(cls));
    line.append_line(content, &RichStylePatch::default());
    let mut combined_hang = hang.to_owned();
    if let Some(ref inner_hang) = content.hang {
        combined_hang.push_str(inner_hang);
    }
    line.set_hang(combined_hang);
    if content.continues {
        line.mark_continues();
    }
    if content.preformatted {
        line.mark_preformatted();
    }
    let mut prefixed = line.into_line();
    prefixed.table = content.table.clone();
    prefixed
}

fn split_rich_line(line: &Line, line_count: usize, hard_breaks: &HashSet<usize>) -> Vec<Line> {
    let mut current = RichLine::new();
    let mut out = Vec::new();
    if line.rendered_source_hidden {
        current.hide_source();
    }
    let mut offset = 0usize;
    for span in &line.spans {
        let style = RichStyle {
            cls: span.cls,
            bold: span.bold,
            italic: span.italic,
            underline: span.underline,
            strikethrough: span.strikethrough,
            href: span.href.clone(),
        };
        let parts: Vec<&str> = span.text.split('\n').collect();
        for (i, &part) in parts.iter().enumerate() {
            current.append(part, &style);
            offset += part.len();
            if i + 1 < parts.len() {
                out.push(current.into_line());
                current = RichLine::new();
                if line.rendered_source_hidden {
                    current.hide_source();
                }
                if !hard_breaks.contains(&offset) {
                    current.mark_continues();
                }
                offset += 1;
            }
        }
    }
    out.push(current.into_line());
    while out.len() < line_count {
        out.push(if line.rendered_source_hidden {
            hidden_line()
        } else {
            empty_line()
        });
    }
    out.truncate(line_count);
    out
}

fn render_markdown_source_line(source: &str, refs: &RefMap) -> Line {
    if source.trim().is_empty() {
        return empty_line();
    }
    if parse_reference_def(&[source], 0).is_some() {
        return hidden_line();
    }

    let (glyphs, body) = quote_prefix(source);
    if let Some(title) = parse_atx_heading(body) {
        let mut line = RichLine::new();
        line.hide_source();
        line.append(&glyphs, &RichStyle::plain(TokenClass::MarkdownQuote));
        line.append_line(
            &render_inline_line(title, TokenClass::SectionHeader, refs, false),
            &RichStylePatch::default(),
        );
        return line.into_line();
    }

    if is_thematic_rule(body) {
        let mut line = RichLine::new();
        line.append(&glyphs, &RichStyle::plain(TokenClass::MarkdownQuote));
        line.append(
            "────────────────────────────────",
            &RichStyle::plain(TokenClass::Punctuation),
        );
        return line.into_line();
    }

    if let Some(m) = parse_list_marker(body, false)
        && !m.space.is_empty()
    {
        let mut line = RichLine::new();
        let leading = format!("{glyphs}{}", m.indent);
        line.append(&leading, &RichStyle::plain(TokenClass::MarkdownQuote));

        let task_parsed = m
            .rest
            .strip_prefix('[')
            .and_then(|s| {
                let bch = s.chars().next()?;
                if !matches!(bch, ' ' | 'x' | 'X') {
                    return None;
                }
                let after = s[1..].strip_prefix(']')?;
                if !after.starts_with([' ', '\t']) {
                    return None;
                }
                Some((bch != ' ', after.trim_start_matches([' ', '\t'])))
            });

        if let Some((checked, task_body)) = task_parsed
            && m.unordered
        {
            line.append(
                if checked { "☑ " } else { "☐ " },
                &RichStyle::plain(TokenClass::Punctuation),
            );
            line.append_line(
                &render_inline_line(task_body, TokenClass::Plain, refs, false),
                &RichStylePatch::default(),
            );
        } else {
            let marker = if m.unordered {
                "•".to_owned()
            } else {
                m.marker
                    .strip_suffix(')')
                    .map_or_else(|| m.marker.to_owned(), |p| format!("{p}."))
            };
            line.append(
                &format!("{marker} "),
                &RichStyle::plain(TokenClass::Punctuation),
            );
            if let Some((checked, task_body)) = task_parsed {
                line.append(
                    if checked { "☑ " } else { "☐ " },
                    &RichStyle::plain(TokenClass::Punctuation),
                );
                line.append_line(
                    &render_inline_line(task_body, TokenClass::Plain, refs, false),
                    &RichStylePatch::default(),
                );
            } else {
                line.append_line(
                    &render_inline_line(m.rest, TokenClass::Plain, refs, false),
                    &RichStylePatch::default(),
                );
            }
        }
        return line.into_line();
    }

    if let Some(code_rest) = body.strip_prefix("    ") {
        let mut line = RichLine::new();
        line.append(&glyphs, &RichStyle::plain(TokenClass::MarkdownQuote));
        line.append(code_rest, &RichStyle::plain(TokenClass::String));
        return line.into_line();
    }

    let mut line = RichLine::new();
    let base_cls = if glyphs.is_empty() {
        TokenClass::Plain
    } else {
        TokenClass::MarkdownQuote
    };
    line.append(&glyphs, &RichStyle::plain(TokenClass::MarkdownQuote));
    line.append_line(
        &render_inline_line(body, base_cls, refs, false),
        &RichStylePatch::default(),
    );
    line.into_line()
}

fn quote_prefix(source: &str) -> (String, &str) {
    let mut body = source;
    let mut glyphs = String::new();
    while let Some((indent, next_body)) = strip_one_quote_marker(body) {
        glyphs.push_str(indent);
        glyphs.push_str("│ ");
        body = next_body;
    }
    (glyphs, body)
}

//
// HTML blocks, declarations, and tag stripping
//

fn render_html_block(source: &[&str], refs: &RefMap) -> Vec<Line> {
    let block = source.join("\n");
    let first = source.first().copied().unwrap_or("");
    let first_indent = first.bytes().take_while(|&b| b == b' ').count();
    if first_indent <= 3
        && first[first_indent..].starts_with("<![CDATA[")
        && !block.contains("]]>")
    {
        return source
            .iter()
            .map(|&l| single_styled_line(l, TokenClass::Plain))
            .collect();
    }
    if let Some(raw_tag) = raw_html_block_tag(&block) {
        let stripped = strip_raw_html_container(&block, &raw_tag);
        let visible_lines: Vec<&str> = stripped.split('\n').collect();
        let cls = if raw_tag == "pre" {
            TokenClass::String
        } else {
            TokenClass::Plain
        };
        return source
            .iter()
            .enumerate()
            .map(|(idx, &src_line)| {
                let visible = visible_lines.get(idx).copied().unwrap_or("");
                let mut line = single_styled_line(visible, cls);
                if visible != src_line {
                    line.rendered_source_hidden = true;
                }
                line
            })
            .collect();
    }

    let stripped = strip_html_tags(&block);
    let visible_lines: Vec<&str> = stripped.split('\n').collect();
    source
        .iter()
        .enumerate()
        .map(|(idx, &src_line)| {
            let visible = visible_lines.get(idx).copied().unwrap_or("");
            let mut line = render_markdown_source_line(visible, refs);
            if visible != src_line && !line.rendered_source_hidden {
                line.rendered_source_hidden = true;
            }
            line
        })
        .collect()
}

fn raw_html_block_tag(source: &str) -> Option<String> {
    let indent = source.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = source[indent..].strip_prefix('<')?;
    for tag in ["script", "pre", "style", "textarea"] {
        if rest
            .get(..tag.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(tag))
        {
            let delim = rest.as_bytes().get(tag.len()).copied();
            if matches!(
                delim,
                Some(b'\t' | b'\n' | b'\x0c' | b'\r' | b' ' | b'/' | b'>')
            ) {
                return Some(tag.to_owned());
            }
        }
    }
    None
}

fn strip_newlines_only(s: &str) -> String {
    s.chars().filter(|&c| c == '\n').collect()
}

fn strip_raw_html_container(source: &str, tag: &str) -> String {
    let Some(open_start) = source.find('<') else {
        return source.to_owned();
    };
    let Some(open_end) = html_markup_end(source, open_start) else {
        return source.to_owned();
    };

    let close_prefix = format!("</{tag}");
    let mut close_start = source[open_end..].find('<').map(|r| open_end + r);
    let mut close_end: Option<usize> = None;
    while let Some(cs) = close_start {
        if source
            .get(cs..cs + close_prefix.len())
            .is_some_and(|cand| cand.eq_ignore_ascii_case(&close_prefix))
            && source
                .as_bytes()
                .get(cs + close_prefix.len())
                .is_some_and(|b| matches!(b, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ' | b'>'))
            && let Some(ce) = html_markup_end(source, cs)
        {
            close_end = Some(ce);
            break;
        }
        close_start = source[cs + 1..].find('<').map(|r| cs + 1 + r);
    }

    let hidden_open = strip_newlines_only(&source[open_start..open_end]);
    let (Some(cs), Some(ce)) = (close_start, close_end) else {
        return format!(
            "{}{hidden_open}{}",
            &source[..open_start],
            &source[open_end..]
        );
    };
    let hidden_close = strip_newlines_only(&source[cs..ce]);
    format!(
        "{}{hidden_open}{}{hidden_close}{}",
        &source[..open_start],
        &source[open_end..cs],
        &source[ce..]
    )
}

fn strip_html_tags(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;
    while i < source.len() {
        if bytes[i] != b'<' {
            let ch = source[i..].chars().next().expect("valid utf8");
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        if source[i..].starts_with("<!--") {
            match source[i + 4..].find("-->") {
                None => {
                    out.push_str(&strip_newlines_only(&source[i..]));
                    break;
                }
                Some(rel) => {
                    let end = i + 4 + rel + 3;
                    out.push_str(&strip_newlines_only(&source[i..end]));
                    i = end;
                    continue;
                }
            }
        }

        if source[i..].starts_with("<![CDATA[") {
            match source[i + 9..].find("]]>") {
                None => {
                    out.push_str(&source[i..]);
                    break;
                }
                Some(rel) => {
                    out.push_str(&source[i + 9..i + 9 + rel]);
                    i = i + 9 + rel + 3;
                    continue;
                }
            }
        }

        let Some(markup_end) = html_markup_end(source, i) else {
            out.push('<');
            i += 1;
            continue;
        };
        out.push_str(&strip_newlines_only(&source[i..markup_end]));
        i = markup_end;
    }
    out
}

fn is_html_space_byte(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ')
}

fn skip_html_space(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let mut end = start;
    while end < bytes.len() && is_html_space_byte(bytes[end]) {
        end += 1;
    }
    end
}

fn html_markup_end(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    if source.get(start..)?.starts_with("<?") {
        return source[start + 2..]
            .find("?>")
            .map(|rel| start + 2 + rel + 2);
    }

    let mut name_start = start + 1;
    let mut closing = false;
    let mut declaration = false;
    if bytes.get(name_start) == Some(&b'!') {
        declaration = true;
        name_start += 1;
    } else if bytes.get(name_start) == Some(&b'/') {
        closing = true;
        name_start += 1;
    }
    if !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }

    let mut name_end = name_start + 1;
    while bytes
        .get(name_end)
        .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'-')
    {
        name_end += 1;
    }
    let delim = *bytes.get(name_end)?;
    if !(is_html_space_byte(delim) || delim == b'/' || delim == b'>') {
        return None;
    }

    if declaration {
        return declaration_markup_end(source, name_end);
    }

    let mut cursor = skip_html_space(source, name_end);
    if closing {
        return (bytes.get(cursor) == Some(&b'>')).then_some(cursor + 1);
    }

    loop {
        if bytes.get(cursor) == Some(&b'>') {
            return Some(cursor + 1);
        }
        if bytes.get(cursor) == Some(&b'/') && bytes.get(cursor + 1) == Some(&b'>') {
            return Some(cursor + 2);
        }
        let attr_first = *bytes.get(cursor)?;
        if !(attr_first.is_ascii_alphabetic() || matches!(attr_first, b'_' | b':')) {
            return None;
        }
        cursor += 1;
        while bytes
            .get(cursor)
            .is_some_and(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        {
            cursor += 1;
        }
        cursor = skip_html_space(source, cursor);
        if bytes.get(cursor) != Some(&b'=') {
            continue;
        }
        cursor = skip_html_space(source, cursor + 1);
        let quote = *bytes.get(cursor)?;
        if quote == b'\'' || quote == b'"' {
            let rel_end = source[cursor + 1..].find(quote as char)?;
            cursor = skip_html_space(source, cursor + 1 + rel_end + 1);
            continue;
        }
        let value_start = cursor;
        while cursor < bytes.len()
            && !is_html_space_byte(bytes[cursor])
            && !matches!(
                bytes[cursor],
                b'"' | b'\'' | b'=' | b'<' | b'>' | b'`'
            )
        {
            cursor += 1;
        }
        if cursor == value_start {
            return None;
        }
        cursor = skip_html_space(source, cursor);
    }
}

fn declaration_markup_end(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut quote: Option<u8> = None;
    let mut bracket_depth = 0usize;
    let mut end = start;
    while end < bytes.len() {
        let b = bytes[end];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            end += 1;
        } else if source[end..].starts_with("<!--") {
            let rel = source[end + 4..].find("-->")?;
            end = end + 4 + rel + 3;
        } else if source[end..].starts_with("<?") {
            let rel = source[end + 2..].find("?>")?;
            end = end + 2 + rel + 2;
        } else if b == b'\'' || b == b'"' {
            quote = Some(b);
            end += 1;
        } else if b == b'[' {
            bracket_depth += 1;
            end += 1;
        } else if b == b']' && bracket_depth > 0 {
            bracket_depth -= 1;
            end += 1;
        } else if b == b'>' && bracket_depth == 0 {
            return Some(end + 1);
        } else {
            end += 1;
        }
    }
    None
}

fn html_declaration_ranges(
    text: &str,
    token_offset: usize,
    token_end: usize,
) -> Vec<(usize, usize)> {
    let raw = &text[token_offset..token_end];
    let bytes = raw.as_bytes();
    let mut p = 0usize;
    while p < bytes.len() && bytes[p] == b'\n' {
        p += 1;
    }
    let mut sp = 0usize;
    while sp < 3 && p + sp < bytes.len() && bytes[p + sp] == b' ' {
        sp += 1;
    }
    let start_in_raw = p + sp;
    if !(raw[start_in_raw..].starts_with("<!")
        && raw
            .as_bytes()
            .get(start_in_raw + 2)
            .is_some_and(u8::is_ascii_alphabetic))
    {
        return Vec::new();
    }

    let mut declarations = Vec::new();
    let mut cursor = token_offset + start_in_raw;
    loop {
        if !(text[cursor..].starts_with("<!")
            && text
                .as_bytes()
                .get(cursor + 2)
                .is_some_and(u8::is_ascii_alphabetic))
        {
            break;
        }
        let Some(end) = declaration_markup_end(text, cursor + 2) else {
            break;
        };
        if end > token_end {
            declarations.push((cursor, end));
        }
        cursor = end;

        loop {
            cursor = skip_adjacent_declaration_whitespace(text, cursor);
            if text[cursor..].starts_with("<!--") {
                let Some(rel) = text[cursor + 4..].find("-->") else {
                    return declarations;
                };
                cursor = cursor + 4 + rel + 3;
                continue;
            }
            if text[cursor..].starts_with("<?") {
                let Some(rel) = text[cursor + 2..].find("?>") else {
                    return declarations;
                };
                cursor = cursor + 2 + rel + 2;
                continue;
            }
            break;
        }
    }
    declarations
}

fn skip_adjacent_declaration_whitespace(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut cursor = start;
    let mut at_line_start = cursor == 0 || bytes[cursor - 1] == b'\n';
    let mut indentation = 0usize;
    while cursor < bytes.len() {
        let b = bytes[cursor];
        if b == b'\n' {
            cursor += 1;
            at_line_start = true;
            indentation = 0;
        } else if b == b' ' && at_line_start {
            if indentation == 3 {
                break;
            }
            cursor += 1;
            indentation += 1;
        } else if b == b'\t' && at_line_start {
            break;
        } else if b == b' ' || b == b'\t' {
            cursor += 1;
        } else {
            break;
        }
    }
    cursor
}

fn apply_html_declarations(
    text: &str,
    source_lines: &[&str],
    lines: &mut [Line],
    declarations: &[(usize, usize)],
    refs: &RefMap,
) {
    if declarations.is_empty() {
        return;
    }
    let mut visible = String::with_capacity(text.len());
    let mut offset = 0usize;
    for &(decl_start, decl_end) in declarations {
        let start = offset.max(decl_start);
        let end = start.max(decl_end);
        visible.push_str(&text[offset..start]);
        visible.push_str(&strip_newlines_only(&text[start..end]));
        offset = end;
    }
    visible.push_str(&text[offset..]);

    let visible_lines: Vec<&str> = visible.split('\n').collect();
    for (idx, &source_line) in source_lines.iter().enumerate() {
        let visible_line = visible_lines.get(idx).copied().unwrap_or("");
        if visible_line == source_line {
            continue;
        }
        let mut line = render_markdown_source_line(visible_line, refs);
        line.rendered_source_hidden = true;
        lines[idx] = line;
    }
}

//
// GFM tables
//

fn render_table_block(source: &[&str], refs: &RefMap) -> Vec<Line> {
    let Some(align) = source.get(1).and_then(|&l| table_alignment(l)) else {
        return source
            .iter()
            .map(|&l| render_markdown_source_line(l, refs))
            .collect();
    };
    let parsed_rows: Option<Vec<Vec<String>>> = source.iter().map(|&l| split_table_cells(l)).collect();
    let Some(cells) = parsed_rows else {
        return source
            .iter()
            .map(|&l| render_markdown_source_line(l, refs))
            .collect();
    };
    if cells.iter().any(|row| row.len() != align.len()) {
        return source
            .iter()
            .map(|&l| render_markdown_source_line(l, refs))
            .collect();
    }

    let rich_rows: Vec<Vec<Line>> = cells
        .iter()
        .enumerate()
        .map(|(index, row)| {
            if index == 1 {
                Vec::new()
            } else {
                row.iter()
                    .map(|cell| render_inline_line(cell.trim(), TokenClass::Plain, refs, false))
                    .collect()
            }
        })
        .collect();

    let widths: Vec<usize> = (0..align.len())
        .map(|col_idx| {
            rich_rows
                .iter()
                .map(|row| row.get(col_idx).map_or(0, |c| columns(&c.text)))
                .max()
                .unwrap_or(0)
                .max(1)
        })
        .collect();

    source
        .iter()
        .enumerate()
        .map(|(index, _)| {
            if index == 1 {
                let mut line = preformatted_line(render_table_divider(&widths));
                line.table = Some(TableRow {
                    cells: None,
                    align: align.clone(),
                    header: false,
                });
                line
            } else {
                let mut line = preformatted_line(render_table_row(
                    &rich_rows[index],
                    &widths,
                    &align,
                    index == 0,
                ));
                line.table = Some(TableRow {
                    cells: Some(rich_rows[index].clone()),
                    align: align.clone(),
                    header: index == 0,
                });
                line
            }
        })
        .collect()
}

fn table_alignment(line: &str) -> Option<Vec<CellAlign>> {
    if !line.contains('|') {
        return None;
    }
    let cells = split_table_cells(line)?;
    let mut out = Vec::with_capacity(cells.len());
    for raw in cells {
        let cell = raw.trim();
        let without_left = cell.strip_prefix(':').unwrap_or(cell);
        let core = without_left.strip_suffix(':').unwrap_or(without_left);
        if core.len() < 3 || !core.bytes().all(|b| b == b'-') {
            return None;
        }
        let left_colon = cell.starts_with(':');
        let right_colon = cell.ends_with(':');
        let align = if left_colon && right_colon {
            CellAlign::Center
        } else if right_colon {
            CellAlign::Right
        } else {
            CellAlign::Left
        };
        out.push(align);
    }
    (!out.is_empty()).then_some(out)
}

fn split_table_cells(line: &str) -> Option<Vec<String>> {
    let mut source = line.trim();
    if !source.contains('|') {
        return None;
    }
    if let Some(rest) = source.strip_prefix('|') {
        source = rest;
    }
    if source.ends_with('|') && !source.ends_with("\\|") {
        source = &source[..source.len() - 1];
    }

    let mut cells = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    let mut ticks = 0usize;
    let mut chars = source.chars().peekable();

    while let Some(ch) = chars.next() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ticks == 0 && ch == '\\' && matches!(chars.peek(), Some('|' | '\\')) {
            escaped = true;
            continue;
        }
        if ch == '`' {
            let mut run = 1usize;
            while chars.peek() == Some(&'`') {
                chars.next();
                run += 1;
            }
            for _ in 0..run {
                current.push('`');
            }
            ticks = if ticks == run {
                0
            } else if ticks == 0 {
                run
            } else {
                ticks
            };
            continue;
        }
        if ch == '|' && ticks == 0 {
            cells.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    cells.push(current);
    Some(cells)
}

fn render_table_row(
    cells: &[Line],
    widths: &[usize],
    align: &[CellAlign],
    header: bool,
) -> Line {
    let mut line = RichLine::new();
    line.append("│ ", &RichStyle::plain(TokenClass::Punctuation));
    let header_patch = RichStylePatch {
        bold: header,
        ..RichStylePatch::default()
    };
    for (col_idx, &width) in widths.iter().enumerate() {
        let fallback = empty_line();
        let cell = cells.get(col_idx).unwrap_or(&fallback);
        let missing = width.saturating_sub(columns(&cell.text));
        let left = match align[col_idx] {
            CellAlign::Right => missing,
            CellAlign::Center => missing / 2,
            CellAlign::Left => 0,
        };
        let right = missing - left;
        if left > 0 {
            line.append(&" ".repeat(left), &RichStyle::plain(TokenClass::Plain));
        }
        line.append_line(cell, &header_patch);
        if right > 0 {
            line.append(&" ".repeat(right), &RichStyle::plain(TokenClass::Plain));
        }
        let sep = if col_idx + 1 < widths.len() {
            " │ "
        } else {
            " │"
        };
        line.append(sep, &RichStyle::plain(TokenClass::Punctuation));
    }
    line.into_line()
}

fn render_table_divider(widths: &[usize]) -> Line {
    let segments: Vec<String> = widths.iter().map(|&w| "─".repeat(w + 2)).collect();
    let text = format!("├{}┤", segments.join("┼"));
    single_styled_line(&text, TokenClass::Punctuation)
}

//
// Inline Markdown lexer & formatter
//

#[derive(Debug, Clone)]
enum InlineToken {
    Text(String),
    Escape(String),
    Codespan {
        raw: String,
        text: String,
    },
    Br,
    Html(String),
    Strong(Vec<InlineToken>),
    Em(Vec<InlineToken>),
    Del(Vec<InlineToken>),
    Link {
        raw: String,
        href: String,
        tokens: Vec<InlineToken>,
    },
    Image {
        raw: String,
        tokens: Vec<InlineToken>,
    },
}

fn render_inline_line(source: &str, cls: TokenClass, refs: &RefMap, multiline: bool) -> Line {
    render_inline_rich(source, cls, refs, multiline).0
}

fn render_inline_rich(
    source: &str,
    cls: TokenClass,
    refs: &RefMap,
    multiline: bool,
) -> (Line, HashSet<usize>) {
    let tokens = lex_inline(source, refs, true);
    let mut line = RichLine::new();
    append_inline_tokens(&mut line, &tokens, &RichStyle::plain(cls), multiline);
    let hard_breaks = line.hard_breaks.clone();
    (line.into_line(), hard_breaks)
}

fn append_inline_tokens(
    line: &mut RichLine,
    tokens: &[InlineToken],
    style: &RichStyle,
    multiline: bool,
) {
    for token in tokens {
        match token {
            InlineToken::Strong(children) => {
                let mut next = style.clone();
                next.bold = true;
                append_inline_tokens(line, children, &next, multiline);
            }
            InlineToken::Em(children) => {
                let mut next = style.clone();
                next.italic = true;
                append_inline_tokens(line, children, &next, multiline);
            }
            InlineToken::Del(children) => {
                let mut next = style.clone();
                next.strikethrough = true;
                append_inline_tokens(line, children, &next, multiline);
            }
            InlineToken::Codespan { raw, text } => {
                let mut next = style.clone();
                next.cls = TokenClass::String;
                line.append(&codespan_display_text(raw, text, multiline), &next);
            }
            InlineToken::Link { raw, href, tokens } => {
                line.hide_source();
                let start = line.text.len();
                let mut next = style.clone();
                next.cls = TokenClass::CallName;
                next.underline = true;
                next.href = Some(href.clone());
                append_inline_tokens(line, tokens, &next, multiline);
                append_hidden_line_breaks(line, raw, start, style);
            }
            InlineToken::Image { raw, tokens } => {
                line.hide_source();
                let start = line.text.len();
                line.append("▧ ", &RichStyle::plain(TokenClass::Punctuation));
                let content_start = line.text.len();
                let mut next = style.clone();
                next.cls = TokenClass::CallName;
                next.italic = true;
                append_inline_tokens(line, tokens, &next, multiline);
                if line.text.len() == content_start {
                    line.append("image", &next);
                }
                append_hidden_line_breaks(line, raw, start, style);
            }
            InlineToken::Escape(text) => {
                line.append(&decode_inline_text(text), style);
            }
            InlineToken::Html(raw) => {
                line.hide_source();
                let visible = decode_inline_text(&strip_html_tags(raw));
                line.append(&visible, style);
            }
            InlineToken::Br => {
                if multiline {
                    line.break_hard(style);
                }
            }
            InlineToken::Text(text) => {
                line.append(&decode_inline_text(text), style);
            }
        }
    }
}

fn append_hidden_line_breaks(
    line: &mut RichLine,
    raw: &str,
    rendered_start: usize,
    style: &RichStyle,
) {
    let raw_breaks = raw.bytes().filter(|&b| b == b'\n').count();
    let rendered_breaks = line.text[rendered_start..]
        .bytes()
        .filter(|&b| b == b'\n')
        .count();
    if raw_breaks > rendered_breaks {
        line.append(&"\n".repeat(raw_breaks - rendered_breaks), style);
    }
}

fn normalize_codespan_single_line(inner: &str) -> String {
    let collapsed = inner.replace('\n', " ");
    if collapsed.len() >= 2
        && collapsed.starts_with(' ')
        && collapsed.ends_with(' ')
        && collapsed.bytes().any(|b| b != b' ')
    {
        collapsed[1..collapsed.len() - 1].to_owned()
    } else {
        collapsed
    }
}

fn codespan_display_text(raw: &str, single_line_text: &str, multiline: bool) -> String {
    if !multiline || !raw.contains('\n') {
        return single_line_text.to_owned();
    }
    let tick_len = raw.bytes().take_while(|&b| b == b'`').count();
    if tick_len == 0 || !raw.ends_with(&"`".repeat(tick_len)) || raw.len() < tick_len * 2 {
        return single_line_text.to_owned();
    }
    let inner = &raw[tick_len..raw.len() - tick_len];
    if inner.len() >= 2
        && inner.starts_with(' ')
        && inner.ends_with(' ')
        && inner.bytes().any(|b| b != b' ' && b != b'\n')
    {
        inner[1..inner.len() - 1].to_owned()
    } else {
        inner.to_owned()
    }
}

fn decode_entities_strict(input: &str) -> String {
    let first = decode_html_entities(input);
    if !first.contains("&#") {
        return first.into_owned();
    }
    let bytes = first.as_bytes();
    let mut out = String::with_capacity(first.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' && bytes.get(i + 1) == Some(&b'#') {
            let is_hex = matches!(bytes.get(i + 2), Some(b'x' | b'X'));
            let digits_start = if is_hex { i + 3 } else { i + 2 };
            let mut p = digits_start;
            while p < bytes.len()
                && ((is_hex && bytes[p].is_ascii_hexdigit())
                    || (!is_hex && bytes[p].is_ascii_digit()))
            {
                p += 1;
            }
            if p > digits_start && bytes.get(p) == Some(&b';') {
                let radix = if is_hex { 16 } else { 10 };
                let ch = u32::from_str_radix(&first[digits_start..p], radix)
                    .ok()
                    .filter(|&n| n != 0 && !(0xD800..=0xDFFF).contains(&n) && n <= 0x10FFFF)
                    .and_then(char::from_u32)
                    .unwrap_or('\u{FFFD}');
                out.push(ch);
                i = p + 1;
                continue;
            }
        }
        let ch = first[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_inline_text(text: &str) -> String {
    text.split('\n')
        .map(|source_line| {
            let unescaped = decode_entities_strict(source_line);
            let mut decoded = String::with_capacity(unescaped.len());
            for ch in unescaped.chars() {
                let code = ch as u32;
                if ch == '\r' || ch == '\n' || code == 0x2028 || code == 0x2029 {
                    decoded.push(' ');
                } else if code < 0x20 {
                    decoded.push(char::from_u32(0x2400 + code).unwrap_or('␦'));
                } else if code == 0x7f {
                    decoded.push('␡');
                } else if (0x80..=0x9f).contains(&code) {
                    decoded.push('␦');
                } else {
                    decoded.push(ch);
                }
            }
            decoded
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone)]
enum InlineAtom {
    Token(InlineToken),
    Delim {
        ch: char,
        count: usize,
        orig_count: usize,
        can_open: bool,
        can_close: bool,
    },
}

fn is_markdown_punct(ch: char) -> bool {
    if ch.is_ascii_punctuation() {
        return true;
    }
    let code = ch as u32;
    !ch.is_whitespace() && !ch.is_alphanumeric() && code > 0x1f && !(0x7f..=0x9f).contains(&code)
}

fn push_text_atom(atoms: &mut Vec<InlineAtom>, s: &str) {
    if s.is_empty() {
        return;
    }
    if let Some(InlineAtom::Token(InlineToken::Text(prev))) = atoms.last_mut() {
        prev.push_str(s);
    } else {
        atoms.push(InlineAtom::Token(InlineToken::Text(s.to_owned())));
    }
}

fn parse_angle_autolink(s: &str) -> Option<(String, String, usize)> {
    static URI_RE: OnceLock<Regex> = OnceLock::new();
    static EMAIL_RE: OnceLock<Regex> = OnceLock::new();
    if !s.starts_with('<') {
        return None;
    }
    let uri_re = URI_RE.get_or_init(|| {
        Regex::new(r"\A<([A-Za-z][A-Za-z0-9+.-]{1,31}:[^\s<>]*)>").expect("uri autolink regex")
    });
    if let Some(caps) = uri_re.captures(s) {
        let url = caps[1].to_owned();
        let len = caps.get(0).unwrap().end();
        return Some((url.clone(), url, len));
    }
    let email_re = EMAIL_RE.get_or_init(|| {
        Regex::new(
            r"\A<([A-Za-z0-9.!#$%&'*+/=?^_`{|}~-]+@[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)*)>",
        )
        .expect("email autolink regex")
    });
    if let Some(caps) = email_re.captures(s) {
        let addr = caps[1].to_owned();
        let href = format!("mailto:{addr}");
        let len = caps.get(0).unwrap().end();
        return Some((addr, href, len));
    }
    None
}

fn parse_bare_gfm_url(source: &str, pos: usize) -> Option<(String, String, usize)> {
    if pos > 0 {
        let prev = source[..pos].chars().next_back().unwrap_or(' ');
        if prev.is_alphanumeric() || matches!(prev, '_' | '/' | ':') {
            return None;
        }
    }
    let rest = &source[pos..];
    let prefix_len = if rest.starts_with("https://") {
        8
    } else if rest.starts_with("http://") {
        7
    } else if rest.starts_with("www.") {
        4
    } else {
        return None;
    };

    let end = rest
        .find(|c: char| c.is_whitespace() || c == '<')
        .unwrap_or(rest.len());
    let mut url = &rest[..end];

    loop {
        if let Some(stripped) = url.strip_suffix(['?', '!', '.', ',', ':', '*', '_', '~']) {
            url = stripped;
            continue;
        }
        if let Some(stripped) = url.strip_suffix(')') {
            let opens = stripped.bytes().filter(|&b| b == b'(').count();
            let closes = stripped.bytes().filter(|&b| b == b')').count();
            if closes >= opens {
                url = stripped;
                continue;
            }
        }
        if url.ends_with(';')
            && let Some(amp) = url.rfind('&')
            && url[amp + 1..url.len() - 1]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric())
            && url.len() > amp + 2
        {
            url = &url[..amp];
            continue;
        }
        break;
    }

    if url.len() <= prefix_len {
        return None;
    }
    let host_part = &url[prefix_len..];
    if !host_part.contains('.')
        && !host_part
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    let href = if url.starts_with("www.") {
        format!("http://{url}")
    } else {
        url.to_owned()
    };
    Some((url.to_owned(), href, pos + url.len()))
}

fn find_bracket_label_end(source: &str, open_bracket: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut i = open_bracket + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 1;
                if i < bytes.len() {
                    i += source[i..].chars().next().map_or(1, char::len_utf8);
                }
            }
            b'`' => {
                let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                i += ticks;
                while i < bytes.len() {
                    if bytes[i] == b'`' {
                        let m = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                        i += m;
                        if m == ticks {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    None
}

fn parse_inline_link_destination(source: &str, open_paren: usize) -> Option<(String, usize)> {
    let bytes = source.as_bytes();
    let mut i = open_paren + 1;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b')' {
        return Some((String::new(), i + 1));
    }

    let raw_href;
    if bytes[i] == b'<' {
        i += 1;
        let start = i;
        let mut found = None;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'\n' || bytes[i] == b'<' {
                return None;
            }
            if bytes[i] == b'>' {
                found = Some(i);
                break;
            }
            i += 1;
        }
        let gt = found?;
        raw_href = &source[start..gt];
        i = gt + 1;
    } else {
        let start = i;
        let mut parens = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'\\' {
                i += 1;
                if i < bytes.len() {
                    i += source[i..].chars().next().map_or(1, char::len_utf8);
                }
                continue;
            }
            if matches!(b, b' ' | b'\t' | b'\n') || b < 0x20 || b == 0x7f {
                break;
            }
            if b == b'(' {
                parens += 1;
                if parens > 32 {
                    return None;
                }
                i += 1;
            } else if b == b')' {
                if parens == 0 {
                    break;
                }
                parens -= 1;
                i += 1;
            } else {
                i += 1;
            }
        }
        if parens != 0 {
            return None;
        }
        raw_href = &source[start..i];
    }

    let before_ws = i;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
        i += 1;
    }
    if i < bytes.len() && bytes[i] != b')' {
        if i == before_ws {
            return None;
        }
        let open_q = bytes[i];
        let close_q = match open_q {
            b'"' => b'"',
            b'\'' => b'\'',
            b'(' => b')',
            _ => return None,
        };
        i += 1;
        let mut closed = false;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if open_q == b'(' && bytes[i] == b'(' {
                return None;
            }
            if bytes[i] == close_q {
                closed = true;
                i += 1;
                break;
            }
            i += 1;
        }
        if !closed {
            return None;
        }
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
            i += 1;
        }
    }

    if bytes.get(i) != Some(&b')') {
        return None;
    }
    let href = decode_entities_strict(&unescape_markdown_punct(raw_href));
    Some((href, i + 1))
}

const MAX_INLINE_NESTING: usize = 64;

fn resolve_bracketed_target<'a>(
    source: &'a str,
    open_bracket: usize,
    refs: &RefMap,
) -> Option<(&'a str, String, usize)> {
    let close_bracket = find_bracket_label_end(source, open_bracket)?;
    let label = &source[open_bracket + 1..close_bracket];
    let after_label = close_bracket + 1;
    let bytes = source.as_bytes();
    let (href, end_pos) = match bytes.get(after_label) {
        Some(b'(') => parse_inline_link_destination(source, after_label),
        Some(b'[') => find_bracket_label_end(source, after_label).and_then(|ref_close| {
            let ref_label = &source[after_label + 1..ref_close];
            let key = normalize_ref_label(if ref_label.is_empty() { label } else { ref_label });
            refs.get(&key).map(|h| (h.clone(), ref_close + 1))
        }),
        _ => None,
    }
    .or_else(|| {
        refs.get(&normalize_ref_label(label))
            .map(|h| (h.clone(), after_label))
    })?;
    Some((label, href, end_pos))
}

fn try_parse_link_or_image(
    source: &str,
    pos: usize,
    refs: &RefMap,
    allow_links: bool,
    depth: usize,
) -> Option<(InlineToken, usize)> {
    if depth >= MAX_INLINE_NESTING {
        return None;
    }
    let bytes = source.as_bytes();
    let is_image = bytes[pos] == b'!' && bytes.get(pos + 1) == Some(&b'[');
    if !is_image && (!allow_links || bytes[pos] != b'[') {
        return None;
    }
    let open_bracket = if is_image { pos + 1 } else { pos };
    let (label, href, end_pos) = resolve_bracketed_target(source, open_bracket, refs)?;
    if !is_image && contains_unescaped_inline_link(label, refs) {
        return None;
    }
    let raw = source[pos..end_pos].to_owned();
    let children = lex_inline_depth(label, refs, is_image, depth + 1);
    let tok = if is_image {
        InlineToken::Image {
            raw,
            tokens: children,
        }
    } else {
        InlineToken::Link {
            raw,
            href,
            tokens: children,
        }
    };
    Some((tok, end_pos))
}

fn contains_unescaped_inline_link(label: &str, refs: &RefMap) -> bool {
    let bytes = label.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => {
                if bytes.get(pos + 1).is_some_and(u8::is_ascii_punctuation) {
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            b'`' => {
                let n = bytes[pos..].iter().take_while(|&&c| c == b'`').count();
                let mut j = pos + n;
                let mut close = None;
                while j < bytes.len() {
                    if bytes[j] == b'`' {
                        let m = bytes[j..].iter().take_while(|&&c| c == b'`').count();
                        if m == n {
                            close = Some(j + m);
                            break;
                        }
                        j += m;
                    } else {
                        j += 1;
                    }
                }
                pos = close.unwrap_or(pos + n);
            }
            b'!' if bytes.get(pos + 1) == Some(&b'[') => {
                if let Some((_, _, end)) = resolve_bracketed_target(label, pos + 1, refs) {
                    pos = end;
                } else {
                    pos += 2;
                }
            }
            b'[' => {
                if resolve_bracketed_target(label, pos, refs).is_some() {
                    return true;
                }
                pos += 1;
            }
            b'<' => {
                if parse_angle_autolink(&label[pos..]).is_some() {
                    return true;
                }
                if label[pos..].starts_with("<!--")
                    && let Some(rel) = label[pos + 4..].find("-->")
                {
                    pos += 4 + rel + 3;
                } else if label[pos..].starts_with("<![CDATA[")
                    && let Some(rel) = label[pos + 9..].find("]]>")
                {
                    pos += 9 + rel + 3;
                } else if let Some(end) = html_markup_end(label, pos) {
                    pos = end;
                } else {
                    pos += 1;
                }
            }
            _ => {
                pos += 1;
            }
        }
    }
    false
}

fn lex_inline(source: &str, refs: &RefMap, allow_links: bool) -> Vec<InlineToken> {
    lex_inline_depth(source, refs, allow_links, 0)
}

fn lex_inline_depth(
    source: &str,
    refs: &RefMap,
    allow_links: bool,
    depth: usize,
) -> Vec<InlineToken> {
    let bytes = source.as_bytes();
    let mut atoms: Vec<InlineAtom> = Vec::new();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let b = bytes[pos];
        match b {
            b'\\' => {
                if bytes.get(pos + 1) == Some(&b'\n') {
                    atoms.push(InlineAtom::Token(InlineToken::Br));
                    pos += 2;
                } else if let Some(&next) = bytes.get(pos + 1)
                    && next.is_ascii_punctuation()
                {
                    atoms.push(InlineAtom::Token(InlineToken::Escape(
                        (next as char).to_string(),
                    )));
                    pos += 2;
                } else {
                    push_text_atom(&mut atoms, "\\");
                    pos += 1;
                }
            }
            b' ' => {
                let spaces = bytes[pos..].iter().take_while(|&&c| c == b' ').count();
                if spaces >= 2 && bytes.get(pos + spaces) == Some(&b'\n') {
                    atoms.push(InlineAtom::Token(InlineToken::Br));
                    pos += spaces + 1;
                } else {
                    push_text_atom(&mut atoms, &source[pos..pos + spaces]);
                    pos += spaces;
                }
            }
            b'`' => {
                let n = bytes[pos..].iter().take_while(|&&c| c == b'`').count();
                let mut j = pos + n;
                let mut close = None;
                while j < bytes.len() {
                    if bytes[j] == b'`' {
                        let m = bytes[j..].iter().take_while(|&&c| c == b'`').count();
                        if m == n {
                            close = Some(j + m);
                            break;
                        }
                        j += m;
                    } else {
                        j += 1;
                    }
                }
                if let Some(end) = close {
                    let raw = source[pos..end].to_owned();
                    let text = normalize_codespan_single_line(&source[pos + n..end - n]);
                    atoms.push(InlineAtom::Token(InlineToken::Codespan { raw, text }));
                    pos = end;
                } else {
                    push_text_atom(&mut atoms, &source[pos..pos + n]);
                    pos += n;
                }
            }
            b'!' if bytes.get(pos + 1) == Some(&b'[') => {
                if let Some((tok, next_pos)) =
                    try_parse_link_or_image(source, pos, refs, allow_links, depth)
                {
                    atoms.push(InlineAtom::Token(tok));
                    pos = next_pos;
                } else {
                    push_text_atom(&mut atoms, "![");
                    pos += 2;
                }
            }
            b'[' => {
                if let Some((tok, next_pos)) =
                    try_parse_link_or_image(source, pos, refs, allow_links, depth)
                {
                    atoms.push(InlineAtom::Token(tok));
                    pos = next_pos;
                } else {
                    push_text_atom(&mut atoms, "[");
                    pos += 1;
                }
            }
            b'<' => {
                if allow_links && let Some((display, href, len)) = parse_angle_autolink(&source[pos..]) {
                    atoms.push(InlineAtom::Token(InlineToken::Link {
                        raw: source[pos..pos + len].to_owned(),
                        href,
                        tokens: vec![InlineToken::Text(display)],
                    }));
                    pos += len;
                } else if source[pos..].starts_with("<!--")
                    && let Some(rel) = source[pos + 4..].find("-->")
                {
                    let end = pos + 4 + rel + 3;
                    atoms.push(InlineAtom::Token(InlineToken::Html(
                        source[pos..end].to_owned(),
                    )));
                    pos = end;
                } else if source[pos..].starts_with("<![CDATA[")
                    && let Some(rel) = source[pos + 9..].find("]]>")
                {
                    let end = pos + 9 + rel + 3;
                    atoms.push(InlineAtom::Token(InlineToken::Html(
                        source[pos..end].to_owned(),
                    )));
                    pos = end;
                } else if let Some(end) = html_markup_end(source, pos) {
                    atoms.push(InlineAtom::Token(InlineToken::Html(
                        source[pos..end].to_owned(),
                    )));
                    pos = end;
                } else {
                    push_text_atom(&mut atoms, "<");
                    pos += 1;
                }
            }
            b'*' | b'_' | b'~' => {
                let ch = b as char;
                let count = bytes[pos..].iter().take_while(|&&c| c == b).count();
                let run_end = pos + count;
                if b == b'~' && count >= 3 {
                    push_text_atom(&mut atoms, &source[pos..run_end]);
                    pos = run_end;
                    continue;
                }
                let before_ch = source[..pos].chars().next_back().unwrap_or(' ');
                let after_ch = source[run_end..].chars().next().unwrap_or(' ');
                let before_ws = before_ch.is_whitespace();
                let after_ws = after_ch.is_whitespace();
                let before_punct = is_markdown_punct(before_ch);
                let after_punct = is_markdown_punct(after_ch);
                let left_flanking = !after_ws && (!after_punct || before_ws || before_punct);
                let right_flanking = !before_ws && (!before_punct || after_ws || after_punct);
                let (can_open, can_close) = if ch == '_' {
                    (
                        left_flanking && (!right_flanking || before_punct),
                        right_flanking && (!left_flanking || after_punct),
                    )
                } else {
                    (left_flanking, right_flanking)
                };
                atoms.push(InlineAtom::Delim {
                    ch,
                    count,
                    orig_count: count,
                    can_open,
                    can_close,
                });
                pos = run_end;
            }
            b'h' | b'w' if allow_links => {
                if let Some((url, href, next_pos)) = parse_bare_gfm_url(source, pos) {
                    atoms.push(InlineAtom::Token(InlineToken::Link {
                        raw: url.clone(),
                        href,
                        tokens: vec![InlineToken::Text(url)],
                    }));
                    pos = next_pos;
                } else {
                    push_text_atom(&mut atoms, &source[pos..pos + 1]);
                    pos += 1;
                }
            }
            _ => {
                let start = pos;
                pos += source[pos..].chars().next().map_or(1, char::len_utf8);
                while pos < bytes.len()
                    && !matches!(
                        bytes[pos],
                        b'\\' | b' ' | b'`' | b'!' | b'[' | b'<' | b'*' | b'_' | b'~' | b'h' | b'w'
                    )
                {
                    pos += source[pos..].chars().next().map_or(1, char::len_utf8);
                }
                push_text_atom(&mut atoms, &source[start..pos]);
            }
        }
    }

    resolve_delimiters(atoms)
}

fn resolve_delimiters(mut atoms: Vec<InlineAtom>) -> Vec<InlineToken> {
    let mut closer_idx = 0usize;
    while closer_idx < atoms.len() {
        let (ch, closer_count, closer_orig, closer_open, closer_close) = match atoms[closer_idx] {
            InlineAtom::Delim {
                ch,
                count,
                orig_count,
                can_open,
                can_close,
            } if can_close && count > 0 => (ch, count, orig_count, can_open, can_close),
            _ => {
                closer_idx += 1;
                continue;
            }
        };

        let mut found_opener = None;
        let mut search = closer_idx;
        while search > 0 {
            search -= 1;
            if let InlineAtom::Delim {
                ch: op_ch,
                count: op_count,
                orig_count: op_orig,
                can_open: op_open,
                can_close: op_close,
            } = atoms[search]
                && op_open
                && op_count > 0
                && op_ch == ch
            {
                if ch == '~' && op_count != closer_count {
                    continue;
                }
                if ch != '~'
                    && ((op_open && op_close) || (closer_open && closer_close))
                    && (op_orig + closer_orig) % 3 == 0
                    && (op_orig % 3 != 0 || closer_orig % 3 != 0)
                {
                    continue;
                }
                found_opener = Some((search, op_count));
                break;
            }
        }

        let Some((opener_idx, opener_count)) = found_opener else {
            closer_idx += 1;
            continue;
        };

        let use_count = if ch == '~' {
            closer_count
        } else if opener_count >= 2 && closer_count >= 2 {
            2
        } else {
            1
        };

        let inner_atoms: Vec<InlineAtom> = atoms.drain(opener_idx + 1..closer_idx).collect();
        let inner_tokens = atoms_to_tokens(inner_atoms);
        let wrapped = if ch == '~' {
            InlineToken::Del(inner_tokens)
        } else if use_count == 2 {
            InlineToken::Strong(inner_tokens)
        } else {
            InlineToken::Em(inner_tokens)
        };

        // `closer_idx` shifted left by the drained inner elements to `opener_idx + 1`.
        let new_closer_idx = opener_idx + 1;
        if let InlineAtom::Delim { count, .. } = &mut atoms[new_closer_idx] {
            *count -= use_count;
        }
        if let InlineAtom::Delim { count, .. } = &mut atoms[opener_idx] {
            *count -= use_count;
        }

        let remove_closer =
            matches!(atoms[new_closer_idx], InlineAtom::Delim { count: 0, .. });
        if remove_closer {
            atoms.remove(new_closer_idx);
        }
        atoms.insert(opener_idx + 1, InlineAtom::Token(wrapped));
        let remove_opener = matches!(atoms[opener_idx], InlineAtom::Delim { count: 0, .. });
        if remove_opener {
            atoms.remove(opener_idx);
            closer_idx = opener_idx + 1;
        } else {
            closer_idx = opener_idx + 2;
        }
    }

    atoms_to_tokens(atoms)
}

fn atoms_to_tokens(atoms: Vec<InlineAtom>) -> Vec<InlineToken> {
    let mut out: Vec<InlineToken> = Vec::with_capacity(atoms.len());
    for atom in atoms {
        match atom {
            InlineAtom::Token(InlineToken::Text(t)) => {
                if let Some(InlineToken::Text(prev)) = out.last_mut() {
                    prev.push_str(&t);
                } else if !t.is_empty() {
                    out.push(InlineToken::Text(t));
                }
            }
            InlineAtom::Token(tok) => out.push(tok),
            InlineAtom::Delim { ch, count, .. } if count > 0 => {
                let s = ch.to_string().repeat(count);
                if let Some(InlineToken::Text(prev)) = out.last_mut() {
                    prev.push_str(&s);
                } else {
                    out.push(InlineToken::Text(s));
                }
            }
            InlineAtom::Delim { .. } => {}
        }
    }
    out
}

//
// Language implementation
//

pub struct MarkdownLanguage;

static MARKDOWN_METADATA: LanguageMetadata = LanguageMetadata {
    extensions: &[".md", ".markdown", ".mdown", ".mkd", ".mdx"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["md"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for MarkdownLanguage {
    fn id(&self) -> &str {
        "markdown"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &MARKDOWN_METADATA
    }

    fn has_renderer(&self) -> bool {
        true
    }

    fn render_needs_complete_file(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        markdown_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_markdown_lines(text)
    }

    fn render_lines(
        &self,
        text: &str,
        _file_name: Option<&str>,
        _extent: Option<RenderInputExtent>,
    ) -> Option<Vec<Line>> {
        Some(render_markdown_lines(text))
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_markdown_highlighter(text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        markdown_heading_nodes(
            &ctx.doc.flat_structure,
            ctx.line_to_diff,
            ctx.hunk_end,
            ctx.diff_line_starts,
            ctx.raw_lines,
        )
    }
}

pub static MARKDOWN_LANGUAGE: MarkdownLanguage = MarkdownLanguage;

pub fn markdown_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(MarkdownLanguage)).clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::{can_render_diff_lines, rendered_lines_for};

    #[test]
    fn source_highlighting_and_heading_navigation_tree() {
        let src = [
            "# Title",
            "",
            "- a list item with `code` and [docs](http://x)",
            "```bash",
            "# shell comment inside fence",
            "```",
            "> a quote",
            "## Section Two",
            "",
        ]
        .join("\n");
        let doc = markdown_document(&src);
        assert_eq!(doc.lines[0].spans[0].cls, TokenClass::SectionHeader);
        assert_eq!(doc.lines[2].spans[0].cls, TokenClass::Punctuation);
        assert!(
            doc.lines[2]
                .spans
                .iter()
                .any(|s| s.cls == TokenClass::String && s.text == "`code`")
        );
        assert!(
            doc.lines[2]
                .spans
                .iter()
                .any(|s| s.cls == TokenClass::String && s.text == "http://x")
        );
        assert_eq!(doc.lines[3].spans[0].cls, TokenClass::Punctuation);
        assert_eq!(doc.lines[4].spans[0].cls, TokenClass::String);
        assert_eq!(doc.lines[5].spans[0].cls, TokenClass::Punctuation);
        assert_eq!(doc.lines[6].spans[0].cls, TokenClass::MarkdownQuote);

        let labels: Vec<&str> = doc.flat_structure.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(labels, vec!["# Title", "## Section Two"]);
        assert_eq!(doc.structure.len(), 1);
        assert_eq!(doc.structure[0].children[0].label, "## Section Two");
    }

    #[test]
    fn hunk_heading_projection_handles_bom_and_deeper_first_windows() {
        let doc = markdown_document("# Top\n\n### Deep\ndeep\n\n## Mid\nmid\n");
        let diff_lines = [
            "@@ -3,5 +3,5 @@",
            " \u{FEFF}### Deep",
            "-old",
            "+deep",
            " ",
            " ## Mid",
            " mid",
            "-trailing deleted",
        ];
        let diff_text = diff_lines.join("\n");
        let diff_starts = compute_line_starts(&diff_text);
        let mut line_to_diff = HashMap::new();
        line_to_diff.insert(2, 1);
        line_to_diff.insert(3, 3);
        line_to_diff.insert(4, 4);
        line_to_diff.insert(5, 5);
        line_to_diff.insert(6, 6);

        let nodes = markdown_heading_nodes(
            &doc.flat_structure,
            &line_to_diff,
            7,
            &diff_starts,
            &diff_lines,
        );
        assert_eq!(nodes.len(), 2);
        assert_eq!((nodes[0].label.as_str(), nodes[0].depth), ("### Deep", 2));
        assert_eq!((nodes[1].label.as_str(), nodes[1].depth), ("## Mid", 2));
        assert_eq!(nodes[1].end_line, 6);

        let bom_doc = markdown_document("# Title\nbody\n");
        let bom_raw = ["@@ -1,2 +1,2 @@", " \u{FEFF}# Title", "+body"];
        let bom_diff = bom_raw.join("\n");
        let bom_starts = compute_line_starts(&bom_diff);
        let mut bom_map = HashMap::new();
        bom_map.insert(0, 1);
        bom_map.insert(1, 2);
        let bom_nodes = markdown_heading_nodes(
            &bom_doc.flat_structure,
            &bom_map,
            2,
            &bom_starts,
            &bom_raw,
        );
        assert_eq!(bom_nodes[0].start_col, 2);
        assert_eq!(bom_nodes[0].start_offset, bom_diff.find("# Title").unwrap());
    }

    #[test]
    fn rendered_view_preserves_topology_for_headings_quotes_lists_tables_and_code() {
        let md = [
            "# **Title** &amp;",
            "",
            "> A *quote* with [link](https://example.com) and `code`.",
            "- [x] Done",
            "1) First",
            "",
            "| Name | Value |",
            "| :--- | ---: |",
            "| one | **two** |",
            "",
            "```ts",
            "const x = 1;",
            "```",
        ]
        .join("\n");

        assert!(can_render_diff_lines(&MARKDOWN_LANGUAGE));
        let lines = rendered_lines_for(&MARKDOWN_LANGUAGE, &md, Some("notes.md"), None)
            .expect("valid topology")
            .expect("has renderer");
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "Title &",
                "",
                "│ A quote with link and code.",
                "☑ Done",
                "1. First",
                "",
                "│ Name │ Value │",
                "├──────┼───────┤",
                "│ one  │   two │",
                "",
                "",
                "const x = 1;",
                "",
            ]
        );
        assert!(lines[0].spans.iter().any(|s| s.bold));
        assert!(lines[0].rendered_source_hidden);
        assert!(lines[2].spans.iter().any(|s| s.italic));
        assert!(
            lines[2]
                .spans
                .iter()
                .any(|s| s.underline && s.href.as_deref() == Some("https://example.com"))
        );
        assert!(lines[6].preformatted);
        assert!(lines[6].table.as_ref().is_some_and(|t| t.header));
        assert!(lines[7].table.as_ref().is_some_and(|t| t.cells.is_none()));
        assert!(lines[11].preformatted);
    }

    #[test]
    fn rendered_view_handles_setext_ref_links_bare_urls_continues_hang_and_html() {
        let complex = [
            "[target]: https://example.com",
            "> > nested **[quote][target]**",
            "- bullet",
            "2. [ ] pending",
            "    indented code",
            "",
            "Setext heading &copy;",
            "==============",
            "![diagram](diagram.png) and ~~retired~~ and https://example.org/x.",
            "<section",
            "  class=\"note\">",
            "**visible**",
            "</section>",
            "<!DOCTYPE svg [",
            "<!ELEMENT svg ANY>",
            "]>",
            "<p>after decl</p>",
        ]
        .join("\n");

        let lines = rendered_lines_for(&MARKDOWN_LANGUAGE, &complex, Some("doc.md"), None)
            .expect("valid topology")
            .expect("rendered");
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "",
                "│ │ nested quote",
                "• bullet",
                "2. ☐ pending",
                "      indented code",
                "",
                "Setext heading ©",
                "",
                "▧ diagram and retired and https://example.org/x.",
                "",
                "",
                "visible",
                "",
                "",
                "",
                "",
                "after decl",
            ]
        );
        assert!(
            lines[1]
                .spans
                .iter()
                .any(|s| s.underline && s.href.as_deref() == Some("https://example.com"))
        );
        assert!(lines[8].spans.iter().any(|s| s.strikethrough));
        assert!(
            lines[8]
                .spans
                .iter()
                .any(|s| s.text == "https://example.org/x"
                    && s.href.as_deref() == Some("https://example.org/x"))
        );
        assert!(lines[9].rendered_source_hidden);
        assert!(lines[10].rendered_source_hidden);
        assert!(!lines[11].rendered_source_hidden);
        assert!(lines[12].rendered_source_hidden);

        let soft_hard = render_markdown_lines("one\ntwo  \nthree\n\n- first\n  more\n> - quoted\n>   on");
        assert_eq!(
            soft_hard
                .iter()
                .take(3)
                .map(|l| (l.text.as_str(), l.continues))
                .collect::<Vec<_>>(),
            vec![("one", false), ("two", true), ("three", false)]
        );
        assert_eq!(
            soft_hard[4..8]
                .iter()
                .map(|l| (l.text.as_str(), l.hang.as_deref(), l.continues))
                .collect::<Vec<_>>(),
            vec![
                ("• first", Some("  "), false),
                ("  more", Some("  "), true),
                ("│ • quoted", Some("│   "), false),
                ("│   on", Some("│   "), true),
            ]
        );

        let controls = &render_markdown_lines("safe&#27;[31mred&#7;&#127;\u{0085}")[0];
        assert_eq!(controls.text, "safe␛[31mred␇␡␦");
        assert_eq!(render_markdown_lines("_a_😀\\😀")[0].text, "a😀\\😀");
    }

    #[test]
    fn inline_links_handle_deep_brackets_code_spans_and_reject_nested_inline_links() {
        let balanced = format!("{}x{}", "[".repeat(64), "]".repeat(64));
        let balanced_doc = markdown_document(&balanced);
        assert_eq!(balanced_doc.lines.len(), 1);
        let balanced_rendered = render_markdown_lines(&balanced);
        assert_eq!(balanced_rendered[0].text, balanced);
        assert!(balanced_rendered[0].spans.iter().all(|s| s.href.is_none()));

        let unclosed_chain = format!("{}](https://example.com)", "[a ".repeat(60));
        let chain_doc = markdown_document(&unclosed_chain);
        assert_eq!(chain_doc.lines.len(), 1);
        let chain_rendered = render_markdown_lines(&unclosed_chain);
        assert_eq!(chain_rendered[0].text, format!("{}a ", "[a ".repeat(59)));
        assert_eq!(chain_rendered[0].spans[0].href, None);
        assert_eq!(
            chain_rendered[0].spans[1].href.as_deref(),
            Some("https://example.com")
        );

        let outer_with_code = "[outer `[code](https://inner)`](https://outer)";
        let code_line = &render_markdown_lines(outer_with_code)[0];
        assert_eq!(code_line.text, "outer [code](https://inner)");
        assert!(
            code_line
                .spans
                .iter()
                .all(|s| s.href.as_deref() == Some("https://outer"))
        );

        let nested_inline_links = "[outer [inner](https://inner)](https://outer)";
        let nested_line = &render_markdown_lines(nested_inline_links)[0];
        assert_eq!(nested_line.text, "[outer inner](https://outer)");
        assert_eq!(nested_line.spans[0].text, "[outer ");
        assert_eq!(nested_line.spans[0].href, None);
        assert!(
            nested_line
                .spans
                .iter()
                .any(|s| s.text == "inner" && s.href.as_deref() == Some("https://inner"))
        );

        let ref_cases = [
            "[ref]: https://ref.example",
            "[img]: https://img.example/pic.png",
            "[collapsed][ref] and [ref][] and [ref] and [![logo][img]](https://outer)",
            "[outer [ref]](https://outer)",
        ]
        .join("\n");
        let ref_lines = render_markdown_lines(&ref_cases);
        assert_eq!(
            ref_lines[2].text,
            "collapsed and ref and ref and ▧ logo"
        );
        assert!(
            ref_lines[2]
                .spans
                .iter()
                .any(|s| s.text == "collapsed" && s.href.as_deref() == Some("https://ref.example"))
        );
        assert!(
            ref_lines[2]
                .spans
                .iter()
                .any(|s| s.text == "logo" && s.href.as_deref() == Some("https://outer"))
        );
        assert_eq!(ref_lines[3].text, "[outer ref](https://outer)");
        assert_eq!(ref_lines[3].spans[0].href, None);
        assert!(
            ref_lines[3]
                .spans
                .iter()
                .any(|s| s.text == "ref" && s.href.as_deref() == Some("https://ref.example"))
        );
    }
}
