use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::diffremap::remap_structure;
use crate::languages::classes::{RecoloringHighlighter, lines_from_classes};
use crate::languages::structure::{LocatedEntry, TreeEntry, scanned_document};
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageInputKind, LanguageMetadata,
    lookup_language_by_name,
};
use crate::lines::first_index_at_least;
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass};

fn tags_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^:(?:[\p{L}\p{N}_@#%]+:)+$").expect("tags regex"))
}

fn drawer_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[ \t]*:[\p{L}\p{N}_-]+:[ \t]*$").expect("drawer regex"))
}

fn timestamp_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\A(?:<[0-9]{4}-[0-9]{2}-[0-9]{2}(?: [^<>\[\]\n]*)?>|\[[0-9]{4}-[0-9]{2}-[0-9]{2}(?: [^<>\[\]\n]*)?\])",
        )
        .expect("timestamp regex")
    })
}

fn planning_word_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b(?:SCHEDULED|DEADLINE|CLOSED|CLOCK):").expect("planning word regex")
    })
}

fn is_literal_block_name(name: &str) -> bool {
    matches!(name, "src" | "example" | "export" | "comment")
}

fn is_before_code(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '-' | '(' | '{' | '\'' | '"')
}

fn is_after_code(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '-' | '.' | ',' | ';' | ':' | '!' | '?' | '\'' | ')' | '}' | '[' | '"' | '\\'
        )
}

fn skip_space(line: &str, from: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = from;
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    i
}

fn first_at_or_after(values: &[usize], from: usize) -> Option<usize> {
    values.get(first_index_at_least(values, from)).copied()
}

struct ForwardSearch<'a> {
    values: &'a [usize],
    next: usize,
}

impl<'a> ForwardSearch<'a> {
    fn new(values: &'a [usize]) -> Self {
        Self { values, next: 0 }
    }

    fn find(&mut self, from: usize) -> Option<usize> {
        while self.next < self.values.len() && self.values[self.next] < from {
            self.next += 1;
        }
        self.values.get(self.next).copied()
    }
}

struct SourceLine<'a> {
    text: &'a str,
    start: usize,
}

struct ParsedBlock<'a> {
    delimiter: &'a str,
    raw_name: &'a str,
    rest: &'a str,
    is_begin: bool,
}

fn headline_level(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let stars = bytes.iter().take_while(|&&b| b == b'*').count();
    if stars > 0 && bytes.get(stars) == Some(&b' ') {
        Some(stars)
    } else {
        None
    }
}

fn parse_block_line(line: &str) -> Option<ParsedBlock<'_>> {
    let ws = skip_space(line, 0);
    let after_ws = &line[ws..];
    let (prefix_len, is_begin) = if after_ws
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("#+begin_"))
    {
        (8, true)
    } else if after_ws
        .get(..6)
        .is_some_and(|s| s.eq_ignore_ascii_case("#+end_"))
    {
        (6, false)
    } else {
        return None;
    };
    let delim_end = ws + prefix_len;
    let after_delim = &line[delim_end..];
    let name_len = after_delim
        .find(char::is_whitespace)
        .unwrap_or(after_delim.len());
    if name_len == 0 {
        return None;
    }
    Some(ParsedBlock {
        delimiter: &line[..delim_end],
        raw_name: &line[delim_end..delim_end + name_len],
        rest: &line[delim_end + name_len..],
        is_begin,
    })
}

fn parse_todo_declaration(line: &str) -> Option<&str> {
    let ws = skip_space(line, 0);
    let after = &line[ws..];
    for prefix in ["#+todo:", "#+seq_todo:", "#+typ_todo:"] {
        if after
            .get(..prefix.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
        {
            return Some(&after[prefix.len()..]);
        }
    }
    None
}

fn strip_todo_fast_key(word: &str) -> &str {
    if !word.ends_with(')') {
        return word;
    }
    let without_close = &word[..word.len() - 1];
    let Some(open) = without_close.rfind('(') else {
        return word;
    };
    if without_close[open + 1..].contains(['(', ')']) {
        return word;
    }
    &word[..open]
}

fn parse_keyword_line(line: &str) -> Option<usize> {
    let ws = skip_space(line, 0);
    let after = &line[ws..];
    if !after.starts_with("#+") {
        return None;
    }
    let key_body = &after[2..];
    for (len, (idx, ch)) in key_body.char_indices().enumerate() {
        if ch == ':' {
            return (len > 0).then_some(ws + 2 + idx + 1);
        }
        if ch.is_whitespace() {
            return None;
        }
    }
    None
}

fn is_comment_line(line: &str) -> bool {
    let ws = skip_space(line, 0);
    let bytes = line.as_bytes();
    bytes.get(ws) == Some(&b'#') && matches!(bytes.get(ws + 1), None | Some(b' ' | b'\t'))
}

fn is_fixed_width_line(line: &str) -> bool {
    let ws = skip_space(line, 0);
    let bytes = line.as_bytes();
    bytes.get(ws) == Some(&b':') && matches!(bytes.get(ws + 1), None | Some(b' ' | b'\t'))
}

fn is_drawer_end(line: &str) -> bool {
    line.trim_matches([' ', '\t'])
        .eq_ignore_ascii_case(":end:")
}

fn is_properties_drawer_start(line: &str) -> bool {
    let after = &line[skip_space(line, 0)..];
    after
        .get(..":properties:".len())
        .is_some_and(|s| s.eq_ignore_ascii_case(":properties:"))
}

fn parse_property_name_end(line: &str) -> Option<usize> {
    let ws = skip_space(line, 0);
    let after = &line[ws..];
    if !after.starts_with(':') {
        return None;
    }
    let mut has_chars = false;
    for (idx, ch) in after[1..].char_indices() {
        if ch == ':' {
            return has_chars.then_some(ws + 1 + idx + 1);
        }
        if ch.is_whitespace() {
            return None;
        }
        has_chars = true;
    }
    None
}

fn is_planning_line(line: &str) -> bool {
    let after = &line[skip_space(line, 0)..];
    after.starts_with("SCHEDULED:")
        || after.starts_with("DEADLINE:")
        || after.starts_with("CLOSED:")
        || after.starts_with("CLOCK:")
}

fn is_rule_line(line: &str) -> bool {
    let trimmed = line.trim_matches([' ', '\t']);
    trimmed.len() >= 5 && trimmed.bytes().all(|b| b == b'-')
}

fn is_table_rule(line: &str) -> bool {
    line[skip_space(line, 0)..].starts_with("|-")
}

fn is_table_row(line: &str) -> bool {
    line[skip_space(line, 0)..].starts_with('|')
}

fn parse_priority(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'['
        && bytes[1] == b'#'
        && bytes[2].is_ascii_alphanumeric()
        && bytes[3] == b']'
        && matches!(bytes.get(4), None | Some(b' ' | b'\t'))
    {
        Some(4)
    } else {
        None
    }
}

fn parse_bullet(line: &str) -> Option<usize> {
    let ws = skip_space(line, 0);
    let bytes = line.as_bytes();
    let b = *bytes.get(ws)?;
    let end = if b == b'-' || b == b'+' || (b == b'*' && ws > 0) {
        ws + 1
    } else if b.is_ascii_digit() {
        let digits = bytes[ws..].iter().take_while(|c| c.is_ascii_digit()).count();
        if matches!(bytes.get(ws + digits), Some(b'.' | b')')) {
            ws + digits + 1
        } else {
            return None;
        }
    } else {
        return None;
    };
    matches!(bytes.get(end), None | Some(b' ' | b'\t')).then_some(end)
}

fn parse_checkbox(rest: &str) -> Option<usize> {
    let ws = skip_space(rest, 0);
    if ws == 0 {
        return None;
    }
    let bytes = rest.as_bytes();
    if bytes.get(ws) == Some(&b'[')
        && matches!(bytes.get(ws + 1), Some(b' ' | b'X' | b'x' | b'-'))
        && bytes.get(ws + 2) == Some(&b']')
        && matches!(bytes.get(ws + 3), None | Some(b' ' | b'\t'))
    {
        Some(ws + 3)
    } else {
        None
    }
}

fn parse_description(rest: &str) -> Option<(usize, usize)> {
    let ws = skip_space(rest, 0);
    if ws == 0 {
        return None;
    }
    let first_ch = rest[ws..].chars().next()?;
    if first_ch.is_whitespace() {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut pos = ws + first_ch.len_utf8();
    while pos + 2 <= bytes.len() {
        if bytes[pos] == b':'
            && bytes[pos + 1] == b':'
            && matches!(bytes[pos - 1], b' ' | b'\t')
            && pos - 1 > ws
            && matches!(bytes.get(pos + 2), None | Some(b' ' | b'\t'))
        {
            return Some((ws, pos - 1));
        }
        pos += 1;
    }
    None
}

fn unescape_org_block_line(dedented: &str) -> Cow<'_, str> {
    let ws = skip_space(dedented, 0);
    if dedented.as_bytes().get(ws) != Some(&b',') {
        return Cow::Borrowed(dedented);
    }
    let after_commas = dedented[ws + 1..].trim_start_matches(',');
    if after_commas.starts_with('*') || after_commas.starts_with("#+") {
        let mut out = String::with_capacity(dedented.len() - 1);
        out.push_str(&dedented[..ws]);
        out.push_str(&dedented[ws + 1..]);
        Cow::Owned(out)
    } else {
        Cow::Borrowed(dedented)
    }
}

struct Scanner<'a> {
    classes: Vec<Option<TokenClass>>,
    entries: Vec<TreeEntry>,
    lines: Vec<SourceLine<'a>>,
    todo: HashSet<String>,
    open: Vec<(usize, TreeEntry)>,
    headlines: Vec<usize>,
    ends: HashMap<String, Vec<usize>>,
    drawer_ends: Vec<usize>,
    in_properties: bool,
    content_end: usize,
}

impl<'a> Scanner<'a> {
    fn scan(text: &'a str) -> Self {
        let mut lines = Vec::new();
        let mut headlines = Vec::new();
        let mut drawer_ends = Vec::new();
        let mut ends: HashMap<String, Vec<usize>> = HashMap::new();

        let bytes = text.as_bytes();
        let mut start = 0usize;
        while start <= text.len() {
            let next = text[start..]
                .find('\n')
                .map_or(text.len(), |rel| start + rel);
            let end = if next > start && bytes[next - 1] == b'\r' {
                next - 1
            } else {
                next
            };
            let line = &text[start..end];
            let line_idx = lines.len();
            if headline_level(line).is_some() {
                headlines.push(line_idx);
            }
            if is_drawer_end(line) {
                drawer_ends.push(line_idx);
            }
            if let Some(block) = parse_block_line(line)
                && !block.is_begin
                && block.rest.trim().is_empty()
            {
                ends.entry(block.raw_name.to_ascii_lowercase())
                    .or_default()
                    .push(line_idx);
            }
            lines.push(SourceLine { text: line, start });
            start = next + 1;
        }

        let mut scanner = Self {
            classes: vec![None; text.len()],
            entries: Vec::new(),
            lines,
            todo: HashSet::new(),
            open: Vec::new(),
            headlines,
            ends,
            drawer_ends,
            in_properties: false,
            content_end: 0,
        };
        scanner.todo = scanner.collect_todo_keywords();

        let mut index = 0usize;
        while index < scanner.lines.len() {
            let next = scanner.scan_line(index);
            while index < next {
                let sl = &scanner.lines[index];
                if !sl.text.trim().is_empty() {
                    scanner.content_end = sl.start + sl.text.len();
                }
                index += 1;
            }
        }
        scanner.close_headlines(0);
        scanner
    }

    fn collect_todo_keywords(&self) -> HashSet<String> {
        let mut declared = Vec::new();
        let mut index = 0usize;
        while index < self.lines.len() {
            let line = self.lines[index].text;
            if let Some(block) = parse_block_line(line) {
                if let Some(end) = self.literal_end(index, &block) {
                    index = end + 1;
                    continue;
                }
                index += 1;
                continue;
            }
            if let Some(decl) = parse_todo_declaration(line) {
                for word in decl.split_whitespace() {
                    if !word.is_empty() && word != "|" {
                        declared.push(strip_todo_fast_key(word).to_owned());
                    }
                }
            }
            index += 1;
        }
        if declared.is_empty() {
            HashSet::from(["TODO".to_owned(), "DONE".to_owned()])
        } else {
            declared.into_iter().collect()
        }
    }

    fn mark(&mut self, cls: TokenClass, at: usize, from: usize, to: usize) {
        if to > from {
            self.classes[at + from..at + to].fill(Some(cls));
        }
    }

    fn scan_line(&mut self, index: usize) -> usize {
        let line = self.lines[index].text;
        let at = self.lines[index].start;

        if let Some(level) = headline_level(line) {
            self.scan_headline(line, at, level);
            return index + 1;
        }

        if let Some(block) = parse_block_line(line)
            && (block.is_begin || block.rest.trim().is_empty())
        {
            return self.scan_block(index, &block);
        }

        if let Some(key_end) = parse_keyword_line(line) {
            self.mark(TokenClass::Keyword, at, 0, key_end);
            self.mark(TokenClass::String, at, skip_space(line, key_end), line.len());
        } else if is_comment_line(line) {
            self.mark(TokenClass::Comment, at, 0, line.len());
        } else if is_fixed_width_line(line) {
            self.mark(TokenClass::String, at, 0, line.len());
        } else if self.in_properties
            && !is_drawer_end(line)
            && let Some(prop_end) = parse_property_name_end(line)
        {
            self.mark(TokenClass::PropertyName, at, 0, prop_end);
            self.mark(
                TokenClass::String,
                at,
                skip_space(line, prop_end),
                line.len(),
            );
        } else if drawer_regex().is_match(line) {
            self.mark(TokenClass::Keyword, at, 0, line.len());
            let end = first_at_or_after(&self.drawer_ends, index + 1);
            let headline = first_at_or_after(&self.headlines, index + 1);
            self.in_properties = is_properties_drawer_start(line)
                && end.is_some_and(|e| headline.is_none_or(|h| e < h));
        } else if is_planning_line(line) {
            self.scan_inline(line, at, 0, line.len());
            for m in planning_word_regex().find_iter(line) {
                self.mark(TokenClass::Keyword, at, m.start(), m.end());
            }
        } else if is_rule_line(line) || is_table_rule(line) {
            self.mark(TokenClass::Punctuation, at, 0, line.len());
        } else if is_table_row(line) {
            let mut cell = 0usize;
            while let Some(rel) = line[cell..].find('|') {
                let bar = cell + rel;
                self.scan_inline(line, at, cell, bar);
                self.classes[at + bar] = Some(TokenClass::Punctuation);
                cell = bar + 1;
            }
            self.scan_inline(line, at, cell, line.len());
        } else {
            self.scan_item(line, at);
        }

        index + 1
    }

    fn scan_headline(&mut self, line: &str, at: usize, level: usize) {
        self.close_headlines(level);
        self.in_properties = false;
        self.mark(TokenClass::SectionHeader, at, 0, line.len());

        let mut from = skip_space(line, level + 1);
        let first_word_len = line[from..]
            .find([' ', '\t'])
            .unwrap_or(line.len() - from);
        if first_word_len > 0 {
            let word = &line[from..from + first_word_len];
            if self.todo.contains(word) {
                self.mark(TokenClass::Keyword, at, from, from + first_word_len);
                from = skip_space(line, from + first_word_len);
            }
        }

        if let Some(prio_len) = parse_priority(&line[from..]) {
            self.mark(TokenClass::Keyword, at, from, from + prio_len);
            from = skip_space(line, from + prio_len);
        }

        let trimmed = line.trim_end().len();
        let last_word = line[..trimmed]
            .rfind([' ', '\t'])
            .map_or(0, |pos| pos + 1);
        let tagged = last_word >= from
            && last_word < trimmed
            && tags_regex().is_match(&line[last_word..trimmed]);
        let title_end = if tagged { last_word } else { line.len() };
        if tagged {
            self.mark(TokenClass::TypeName, at, last_word, trimmed);
        }
        self.scan_inline(line, at, from, title_end);

        let title = line[from..title_end].trim();
        let (label, name, name_offset) = if title.is_empty() {
            (line[..level].to_owned(), None, None)
        } else {
            (
                format!("{} {title}", &line[..level]),
                Some(title.to_owned()),
                Some(at + from),
            )
        };
        let entry = TreeEntry {
            entry: LocatedEntry {
                kind: StructureKind::Section,
                label,
                name,
                name_offset,
                start_offset: at,
                end_offset: at + line.len(),
                ast_kind: "headline".to_owned(),
                meta: None,
            },
            children: Vec::new(),
        };
        self.open.push((level, entry));
    }

    fn close_headlines(&mut self, level: usize) {
        while self.open.last().is_some_and(|(lvl, _)| *lvl >= level) {
            let (_, mut finished) = self.open.pop().unwrap();
            finished.entry.end_offset = self.content_end;
            if let Some((_, parent)) = self.open.last_mut() {
                parent.children.push(finished);
            } else {
                self.entries.push(finished);
            }
        }
    }

    fn scan_block(&mut self, index: usize, block: &ParsedBlock<'_>) -> usize {
        let at = self.lines[index].start;
        let name_end = block.delimiter.len() + block.raw_name.len();
        self.mark(TokenClass::Keyword, at, 0, name_end);
        let name = block.raw_name.to_ascii_lowercase();

        let mut params: Vec<(usize, &str)> = Vec::new();
        let mut cursor = 0usize;
        while cursor < block.rest.len() {
            let Some(non_ws) = block.rest[cursor..].find(|c: char| !c.is_whitespace()) else {
                break;
            };
            let word_start = cursor + non_ws;
            let word_len = block.rest[word_start..]
                .find(char::is_whitespace)
                .unwrap_or(block.rest.len() - word_start);
            params.push((word_start, &block.rest[word_start..word_start + word_len]));
            cursor = word_start + word_len;
        }

        let first_offset = params.first().map(|(off, _)| *off);
        for &(offset, word) in &params {
            let from = name_end + offset;
            let cls = if word.starts_with(':') {
                TokenClass::PropertyName
            } else if word.starts_with('-') {
                TokenClass::Keyword
            } else if block.is_begin && name == "src" && Some(offset) == first_offset {
                TokenClass::TypeName
            } else {
                TokenClass::String
            };
            self.mark(cls, at, from, from + word.len());
        }

        let Some(end) = self.literal_end(index, block) else {
            return index + 1;
        };
        if end == index + 1 {
            return end;
        }

        let lang_param = if name == "src" {
            params.first().map(|(_, w)| *w)
        } else {
            None
        };
        let colored_embedded = lang_param.is_some_and(|lang| self.scan_embedded(lang, index + 1, end));
        if !colored_embedded {
            let fill_cls = if name == "comment" {
                TokenClass::Comment
            } else {
                TokenClass::String
            };
            for body in index + 1..end {
                let b_start = self.lines[body].start;
                let b_len = self.lines[body].text.len();
                self.mark(fill_cls, b_start, 0, b_len);
            }
        }
        end
    }

    fn literal_end(&self, index: usize, block: &ParsedBlock<'_>) -> Option<usize> {
        let name = block.raw_name.to_ascii_lowercase();
        if !block.is_begin || !is_literal_block_name(&name) {
            return None;
        }
        let end = first_at_or_after(self.ends.get(&name).map_or(&[], Vec::as_slice), index + 1)?;
        let headline = first_at_or_after(&self.headlines, index + 1);
        headline.is_none_or(|h| end < h).then_some(end)
    }

    fn scan_embedded(&mut self, name: &str, first: usize, end: usize) -> bool {
        let Some(language) = lookup_language_by_name(&name.to_ascii_lowercase()) else {
            return false;
        };
        if language.input_kind() != LanguageInputKind::Text || language.id() == "org" {
            return false;
        }

        let indent = self.lines[first..end]
            .iter()
            .filter(|sl| !sl.text.trim().is_empty())
            .map(|sl| skip_space(sl.text, 0))
            .min()
            .unwrap_or(usize::MAX);

        let mut starts = Vec::with_capacity(end - first);
        let mut view_lines = Vec::with_capacity(end - first);
        for sl in &self.lines[first..end] {
            let cut = skip_space(sl.text, 0).min(indent);
            let dedented = &sl.text[cut..];
            let unescaped = unescape_org_block_line(dedented);
            starts.push(sl.start + sl.text.len() - unescaped.len());
            view_lines.push(unescaped);
        }

        let joined: String = view_lines
            .iter()
            .map(|s| s.as_ref())
            .collect::<Vec<_>>()
            .join("\n");
        let colored_lines = language.highlight_lines(&joined, None, false);
        let max_len = self.classes.len();
        for (i, colored) in colored_lines.iter().enumerate() {
            let Some(&line_start) = starts.get(i) else {
                break;
            };
            let mut offset = line_start;
            for span in &colored.spans {
                if !matches!(span.cls, TokenClass::Plain | TokenClass::Whitespace) {
                    let length = span.text.len().max(1);
                    let to = (offset + length).min(max_len);
                    if to > offset {
                        self.classes[offset..to].fill(Some(span.cls));
                    }
                }
                offset += span.text.len();
            }
        }
        true
    }

    fn scan_item(&mut self, line: &str, at: usize) {
        let Some(bullet_end) = parse_bullet(line) else {
            self.scan_inline(line, at, 0, line.len());
            return;
        };
        let indent = skip_space(line, 0);
        self.mark(TokenClass::Punctuation, at, indent, bullet_end);
        let mut from = bullet_end;

        if let Some(cb_len) = parse_checkbox(&line[from..]) {
            self.mark(TokenClass::Keyword, at, from + cb_len - 3, from + cb_len);
            from += cb_len;
        }
        if let Some((rel_start, rel_end)) = parse_description(&line[from..]) {
            let term_start = from + rel_start;
            let term_end = from + rel_end;
            self.mark(TokenClass::PropertyName, at, term_start, term_end);
            self.mark(TokenClass::Operator, at, term_end + 1, term_end + 3);
        }
        self.scan_inline(line, at, from, line.len());
    }

    fn scan_inline(&mut self, line: &str, at: usize, from: usize, to: usize) {
        let bytes = line.as_bytes();
        let mut openings = Vec::new();
        let mut brackets = Vec::new();
        let mut link_ends = Vec::new();
        let mut tilde_closers = Vec::new();
        let mut eq_closers = Vec::new();

        for i in from..to {
            let b = bytes[i];
            if b == b'[' {
                openings.push(i);
            } else if b == b']' {
                brackets.push(i);
                if i + 1 < to && bytes[i + 1] == b']' {
                    link_ends.push(i);
                }
            } else if (b == b'~' || b == b'=') && i > from {
                let prev_non_ws = line[from..i]
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_whitespace());
                let valid_after = i + 1 == to
                    || line[i + 1..to]
                        .chars()
                        .next()
                        .is_some_and(is_after_code);
                if prev_non_ws && valid_after {
                    if b == b'~' {
                        tilde_closers.push(i);
                    } else {
                        eq_closers.push(i);
                    }
                }
            }
        }

        let mut next_bracket = ForwardSearch::new(&brackets);
        let mut next_opening = ForwardSearch::new(&openings);
        let mut next_link_end = ForwardSearch::new(&link_ends);
        let mut next_tilde = ForwardSearch::new(&tilde_closers);
        let mut next_eq = ForwardSearch::new(&eq_closers);

        let mut i = from;
        while i < to {
            let b = bytes[i];
            if b == b'[' && i + 1 < to && bytes[i + 1] == b'[' {
                let target = next_bracket.find(i + 2);
                let opening = next_opening.find(i + 2);
                let close = match target {
                    None => None,
                    Some(t) if opening.is_some_and(|o| o < t) => None,
                    Some(t) if t + 1 < to && bytes[t + 1] == b']' => Some(t),
                    Some(t) if t + 1 < to && bytes[t + 1] == b'[' => next_link_end.find(t + 2),
                    _ => None,
                };
                if let (Some(t), Some(c)) = (target, close) {
                    self.mark(TokenClass::Punctuation, at, i, i + 2);
                    self.mark(TokenClass::String, at, i + 2, t);
                    self.mark(TokenClass::Punctuation, at, t, t + 2);
                    self.mark(TokenClass::Punctuation, at, c, c + 2);
                    if c > t {
                        self.scan_inline(line, at, t + 2, c);
                    }
                    i = c + 2;
                    continue;
                }
            }

            if (b == b'<' || b == b'[')
                && let Some(m) = timestamp_regex().find(&line[i..to]) {
                    let end = i + m.end();
                    self.mark(TokenClass::Number, at, i, end);
                    i = end;
                    continue;
                }

            if (b == b'~' || b == b'=') && i + 1 < to {
                let next_non_ws = line[i + 1..to]
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_whitespace());
                let valid_before = i == from
                    || line[from..i]
                        .chars()
                        .next_back()
                        .is_some_and(is_before_code);
                if next_non_ws && valid_before {
                    let close = if b == b'~' {
                        next_tilde.find(i + 2)
                    } else {
                        next_eq.find(i + 2)
                    };
                    if let Some(c) = close {
                        self.mark(TokenClass::String, at, i, c + 1);
                        i = c + 1;
                        continue;
                    }
                }
            }

            i += line[i..to].chars().next().map_or(1, char::len_utf8);
        }
    }
}

pub fn org_lines(text: &str) -> Vec<Line> {
    let scanner = Scanner::scan(text);
    lines_from_classes(text, &scanner.classes)
}

pub fn org_document(text: &str) -> Document {
    let scanner = Scanner::scan(text);
    scanned_document(text, &scanner.classes, &scanner.entries)
}

pub fn create_org_highlighter(initial: &str) -> Box<dyn Highlighter> {
    Box::new(RecoloringHighlighter::new(initial, org_lines))
}

pub struct OrgLanguage;

static ORG_METADATA: LanguageMetadata = LanguageMetadata {
    extensions: &[".org"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["orgmode"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for OrgLanguage {
    fn id(&self) -> &str {
        "org"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &ORG_METADATA
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        org_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        org_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_org_highlighter(text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub static ORG_LANGUAGE: OrgLanguage = OrgLanguage;

pub fn org_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(OrgLanguage)).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans_of(source: &str, line: usize) -> Vec<(String, TokenClass)> {
        org_lines(source)[line]
            .spans
            .iter()
            .filter(|s| s.cls != TokenClass::Whitespace)
            .map(|s| (s.text.clone(), s.cls))
            .collect()
    }

    fn verbatim(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn colors_headlines_todo_declarations_and_builds_nested_sections() {
        assert_eq!(
            spans_of("** TODO [#A] Ship ~hixide~ :cli:org:", 0),
            vec![
                ("**".into(), TokenClass::SectionHeader),
                ("TODO".into(), TokenClass::Keyword),
                ("[#A]".into(), TokenClass::Keyword),
                ("Ship".into(), TokenClass::SectionHeader),
                ("~hixide~".into(), TokenClass::String),
                (":cli:org:".into(), TokenClass::TypeName),
            ]
        );

        let custom_todo = [
            "#+TODO: WAIT(w) NEXT",
            "#+SEQ_TODO: | FIXED(f!)",
            "* WAIT first",
            "* TODO fourth",
        ]
        .join("\n");
        assert_eq!(
            spans_of(&custom_todo, 2)[1],
            ("WAIT".into(), TokenClass::Keyword)
        );
        assert_eq!(
            spans_of(&custom_todo, 3)[1],
            ("TODO".into(), TokenClass::SectionHeader)
        );

        let doc_src = [
            "#+TITLE: Plan",
            "* Goal",
            "text",
            "",
            "** DONE Part [#B] one :a:",
            "*** Detail",
            "",
            "** Part two",
            "* ",
            "*** Deep",
            "body",
            "",
        ]
        .join("\n");
        let doc = org_document(&doc_src);
        let outline: Vec<(String, Option<String>, usize, usize, usize)> = doc
            .flat_structure
            .iter()
            .map(|n| {
                (
                    n.label.clone(),
                    n.name.clone(),
                    n.depth,
                    n.start_line,
                    n.end_line,
                )
            })
            .collect();
        assert_eq!(
            outline,
            vec![
                ("* Goal".into(), Some("Goal".into()), 0, 1, 7),
                (
                    "** Part [#B] one".into(),
                    Some("Part [#B] one".into()),
                    1,
                    4,
                    5
                ),
                ("*** Detail".into(), Some("Detail".into()), 2, 5, 5),
                ("** Part two".into(), Some("Part two".into()), 1, 7, 7),
                ("*".into(), None, 0, 8, 10),
                ("*** Deep".into(), Some("Deep".into()), 1, 9, 10),
            ]
        );
        assert_eq!(doc.definitions.get("Detail").map(Vec::len), Some(1));
    }

    #[test]
    fn colors_drawers_properties_planning_lists_tables_and_inline_markup() {
        let src = [
            "#+TITLE: The plan",
            "# a comment",
            ": fixed width",
            ":PROPERTIES:",
            ":ID:       abc-123",
            ":END:",
            "SCHEDULED: <2026-11-13 Fri> DEADLINE: <2026-11-20 Fri>",
            "- [X] done item",
            "3) ~term~ :: its description",
            "| ~a|b~ | =c= |",
            "See [[https://example.com][the ~site~]] and (=x=) not a~b~.",
        ]
        .join("\n");
        assert_eq!(
            spans_of(&src, 0),
            vec![
                ("#+TITLE:".into(), TokenClass::Keyword),
                ("The plan".into(), TokenClass::String),
            ]
        );
        assert_eq!(spans_of(&src, 1), vec![("# a comment".into(), TokenClass::Comment)]);
        assert_eq!(
            spans_of(&src, 4),
            vec![
                (":ID:".into(), TokenClass::PropertyName),
                ("abc-123".into(), TokenClass::String),
            ]
        );
        assert_eq!(spans_of(&src, 6)[0], ("SCHEDULED:".into(), TokenClass::Keyword));
        assert_eq!(spans_of(&src, 6)[1], ("<2026-11-13".into(), TokenClass::Number));
        assert_eq!(
            spans_of(&src, 7),
            vec![
                ("-".into(), TokenClass::Punctuation),
                ("[X]".into(), TokenClass::Keyword),
                ("done".into(), TokenClass::Plain),
                ("item".into(), TokenClass::Plain),
            ]
        );
        assert_eq!(
            spans_of(&src, 8),
            vec![
                ("3)".into(), TokenClass::Punctuation),
                ("~term~".into(), TokenClass::String),
                ("::".into(), TokenClass::Operator),
                ("its".into(), TokenClass::Plain),
                ("description".into(), TokenClass::Plain),
            ]
        );
        assert_eq!(
            spans_of(&src, 9),
            vec![
                ("|".into(), TokenClass::Punctuation),
                ("~a".into(), TokenClass::Plain),
                ("|".into(), TokenClass::Punctuation),
                ("b~".into(), TokenClass::Plain),
                ("|".into(), TokenClass::Punctuation),
                ("=c=".into(), TokenClass::String),
                ("|".into(), TokenClass::Punctuation),
            ]
        );
        let inline = spans_of(&src, 10);
        assert!(inline.contains(&("https://example.com".into(), TokenClass::String)));
        assert!(inline.contains(&("~site~".into(), TokenClass::String)));
        assert!(inline.contains(&("=x=".into(), TokenClass::String)));
        assert!(inline.contains(&("a~b~.".into(), TokenClass::Plain)));
    }

    #[test]
    fn preserves_carriage_returns_and_literal_blocks() {
        let crlf = "#+TITLE: a\rb\r\n#+begin_example\r\n- literal\r\n#+end_example\r";
        let lines = org_lines(crlf);
        assert_eq!(verbatim(&lines), crlf);
        assert_eq!(spans_of(crlf, 2), vec![("- literal".into(), TokenClass::String)]);
    }

    #[test]
    fn handles_long_multibyte_utf8_property_drawer_keys_on_char_boundaries() {
        let long_key = format!(":প্রপার্টি_ключ_{}:", "é".repeat(40));
        let src = format!(
            "* Heading\n:PROPERTIES:\n{long_key} café-value\n:ключ с пробелом: plain\n:: empty\n:END:\n:outside_ключ: plain"
        );
        let doc = org_document(&src);
        assert_eq!(verbatim(&doc.lines), src);
        for (line_idx, line) in doc.lines.iter().enumerate() {
            let mut col = 0usize;
            for span in &line.spans {
                assert_eq!(span.col, col, "line {line_idx} column boundary mismatch");
                col += span.text.chars().count();
            }
        }
        assert_eq!(
            spans_of(&src, 2),
            vec![
                (long_key, TokenClass::PropertyName),
                ("café-value".into(), TokenClass::String),
            ]
        );
        assert!(
            spans_of(&src, 3)
                .iter()
                .all(|(_, cls)| *cls == TokenClass::Plain)
        );
        assert!(
            spans_of(&src, 4)
                .iter()
                .all(|(_, cls)| *cls == TokenClass::Plain)
        );
        assert!(
            spans_of(&src, 6)
                .iter()
                .all(|(_, cls)| *cls == TokenClass::Plain)
        );
    }

    #[test]
    fn handles_multibyte_utf8_drawer_headers_and_embedded_indents() {
        let custom_drawer = ":ключ12з:\n:ID: 1\n:end:\n   #+begin_src json\n   {\"a\": 1}\n\u{00a0}\u{00a0}\n   #+end_src";
        let custom_lines = org_lines(custom_drawer);
        assert_eq!(verbatim(&custom_lines), custom_drawer);
        assert_eq!(
            spans_of(custom_drawer, 0),
            vec![(":ключ12з:".into(), TokenClass::Keyword)]
        );
        assert!(
            spans_of(custom_drawer, 1)
                .iter()
                .all(|(_, cls)| *cls == TokenClass::Plain)
        );
        assert_eq!(
            spans_of(custom_drawer, 2),
            vec![(":end:".into(), TokenClass::Keyword)]
        );

        let props_drawer = ":PROPERTIES:\n:ID: 1\n:END:";
        let props_lines = org_lines(props_drawer);
        assert_eq!(verbatim(&props_lines), props_drawer);
        assert_eq!(
            spans_of(props_drawer, 0),
            vec![(":PROPERTIES:".into(), TokenClass::Keyword)]
        );
        assert_eq!(
            spans_of(props_drawer, 1),
            vec![
                (":ID:".into(), TokenClass::PropertyName),
                ("1".into(), TokenClass::String),
            ]
        );
    }
}
