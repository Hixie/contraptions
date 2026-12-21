use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::decoder::DecoderId;
use crate::languages::classes::{classes_from_lines, is_opening_bracket, lines_from_classes};
use crate::languages::structure::StructureSource;
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::lines::line_index_of;
use crate::model::{
    Definition, Document, Line, StructureNode, TokenClass, flatten_structure,
};

const NAME_DIGITS: &[u8] = b"02345678abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
const NUMBER_DIGITS: &[u8] = b"02345678";

/// A contiguous UTF-8 byte stretch `[start..end)` owned by a template syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemplateRegion {
    pub start: usize,
    pub end: usize,
    pub fill: char,
}

/// Regions and byte-indexed token classes produced by scanning template syntax.
#[derive(Debug, Clone)]
pub struct TemplateScan {
    pub regions: Vec<TemplateRegion>,
    pub classes: Vec<Option<TokenClass>>,
}

/// Declarative template syntax definition that layers over any text host `Language`.
#[derive(Clone, Copy)]
pub struct TemplateSyntax {
    pub id: &'static str,
    pub suffixes: &'static [&'static str],
    pub aliases: &'static [&'static str],
    scan_fn: fn(&str) -> TemplateScan,
}

impl std::fmt::Debug for TemplateSyntax {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TemplateSyntax")
            .field("id", &self.id)
            .field("suffixes", &self.suffixes)
            .field("aliases", &self.aliases)
            .finish()
    }
}

impl PartialEq for TemplateSyntax {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for TemplateSyntax {}

impl TemplateSyntax {
    pub const fn new(
        id: &'static str,
        suffixes: &'static [&'static str],
        aliases: &'static [&'static str],
        scan_fn: fn(&str) -> TemplateScan,
    ) -> Self {
        Self {
            id,
            suffixes,
            aliases,
            scan_fn,
        }
    }

    pub fn scan(&self, text: &str) -> TemplateScan {
        (self.scan_fn)(text)
    }
}

/// Strip a matching template suffix from `file_name` (case-insensitively), returning
/// the underlying host filename when present.
pub fn template_host_name(syntax: TemplateSyntax, file_name: &str) -> Option<&str> {
    for &suffix in syntax.suffixes {
        if file_name.len() >= suffix.len() {
            let cut = file_name.len() - suffix.len();
            if file_name.is_char_boundary(cut) && file_name[cut..].eq_ignore_ascii_case(suffix) {
                return Some(&file_name[..cut]);
            }
        }
    }
    None
}

/// Layer `syntax` over `host`. Over plain text the language id is `syntax.id`;
/// over any other host it is `"{syntax.id}-{host.id()}"`.
pub fn template_language(syntax: TemplateSyntax, host: Arc<dyn Language>) -> Arc<dyn Language> {
    Arc::new(TemplateLanguage::new(syntax, host))
}

pub struct TemplateLanguage {
    syntax: TemplateSyntax,
    host: Arc<dyn Language>,
    id: String,
    metadata: LanguageMetadata,
}

impl TemplateLanguage {
    pub fn new(syntax: TemplateSyntax, host: Arc<dyn Language>) -> Self {
        let plain = host.id() == "plain-text";
        let id = if plain {
            syntax.id.to_owned()
        } else {
            format!("{}-{}", syntax.id, host.id())
        };
        let metadata = LanguageMetadata {
            aliases: if plain { syntax.aliases } else { &[] },
            ..LanguageMetadata::default()
        };
        Self {
            syntax,
            host,
            id,
            metadata,
        }
    }

    fn host_file_name<'a>(&self, file_name: Option<&'a str>) -> Option<&'a str> {
        file_name.map(|name| template_host_name(self.syntax, name).unwrap_or(name))
    }
}

impl Language for TemplateLanguage {
    fn id(&self) -> &str {
        &self.id
    }

    fn metadata(&self) -> &LanguageMetadata {
        &self.metadata
    }

    fn decoder_id(&self) -> DecoderId {
        self.host.decoder_id()
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, file_name: Option<&str>, mid_file: bool) -> Document {
        let numbers = self.host.literal_values();
        let scan = self.syntax.scan(text);
        let marks = marks_of(text, &scan.regions, numbers);
        let hidden = hide(text, &scan.regions, &marks);
        let host_doc = self
            .host
            .parse_document(&hidden, self.host_file_name(file_name), mid_file);
        let lines = overlay(text, &scan, &host_doc.lines);
        let (structure, flat_structure, definitions) =
            reveal(&host_doc, text, &scan.regions, &marks, &hidden, numbers);
        Document {
            text: text.to_owned(),
            lines,
            structure,
            flat_structure,
            definitions,
        }
    }

    fn highlight_lines(&self, text: &str, file_name: Option<&str>, mid_file: bool) -> Vec<Line> {
        let numbers = self.host.literal_values();
        let scan = self.syntax.scan(text);
        let marks = same_marks(&scan.regions, numbers);
        let hidden = hide(text, &scan.regions, &marks);
        let host_lines =
            self.host
                .highlight_lines(&hidden, self.host_file_name(file_name), mid_file);
        overlay(text, &scan, &host_lines)
    }

    fn create_highlighter(&self, initial: &str, file_name: Option<&str>) -> Box<dyn Highlighter> {
        let numbers = self.host.literal_values();
        let scan = self.syntax.scan(initial);
        let marks = same_marks(&scan.regions, numbers);
        let hidden = hide(initial, &scan.regions, &marks);
        let host_highlighter = self
            .host
            .create_highlighter(&hidden, self.host_file_name(file_name));
        let lines = overlay(initial, &scan, host_highlighter.lines());
        Box::new(TemplateHighlighter {
            syntax: self.syntax,
            numbers,
            text: initial.to_owned(),
            host_highlighter,
            lines,
        })
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        self.host.hunk_structure(ctx)
    }
}

struct TemplateHighlighter {
    syntax: TemplateSyntax,
    numbers: bool,
    text: String,
    host_highlighter: Box<dyn Highlighter>,
    lines: Vec<Line>,
}

impl Highlighter for TemplateHighlighter {
    fn lines(&self) -> &[Line] {
        &self.lines
    }

    fn update(&mut self, next: &str) -> &[Line] {
        if next == self.text {
            return &self.lines;
        }
        self.text.clear();
        self.text.push_str(next);
        let scan = self.syntax.scan(next);
        let marks = same_marks(&scan.regions, self.numbers);
        let hidden = hide(next, &scan.regions, &marks);
        let host_lines = self.host_highlighter.update(&hidden);
        self.lines = overlay(next, &scan, host_lines);
        &self.lines
    }
}

fn is_word_fill(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn one_line(source: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\s*[\r\n]+\s*").expect("newline collapse regex"));
    re.replace_all(source, " ").into_owned()
}

fn name_mark_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"_[02-8a-zA-Z]*9").expect("name mark regex"))
}

fn number_mark_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"1[02-8]*9").expect("number mark regex"))
}

fn padded_name_mark_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"_[02-8a-zA-Z]*9+").expect("padded name mark regex"))
}

fn padded_number_mark_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"1[02-8]*9+").expect("padded number mark regex"))
}

fn has_word_char(s: &str) -> bool {
    s.bytes().any(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn marks_of(text: &str, regions: &[TemplateRegion], numbers: bool) -> Vec<Option<String>> {
    let (start_ch, digits, re) = if numbers {
        ('1', NUMBER_DIGITS, number_mark_regex())
    } else {
        ('_', NAME_DIGITS, name_mark_regex())
    };
    let in_source: HashSet<&str> = re.find_iter(text).map(|m| m.as_str()).collect();
    let mut count = 0usize;
    let mut next_mark = || -> String {
        let mut rest = count;
        count += 1;
        let mut index_bytes = Vec::new();
        loop {
            index_bytes.push(digits[rest % digits.len()]);
            rest /= digits.len();
            if rest == 0 {
                break;
            }
        }
        index_bytes.reverse();
        let mut mark = String::with_capacity(2 + index_bytes.len());
        mark.push(start_ch);
        for b in index_bytes {
            mark.push(b as char);
        }
        mark.push('9');
        mark
    };

    regions
        .iter()
        .map(|reg| {
            if !is_word_fill(reg.fill) {
                return None;
            }
            let mut mark = next_mark();
            while in_source.contains(mark.as_str()) {
                mark = next_mark();
            }
            Some(mark)
        })
        .collect()
}

fn same_marks(regions: &[TemplateRegion], numbers: bool) -> Vec<Option<String>> {
    let mark = if numbers { "1" } else { "_" };
    regions
        .iter()
        .map(|reg| is_word_fill(reg.fill).then(|| mark.to_owned()))
        .collect()
}

fn hide(text: &str, regions: &[TemplateRegion], marks: &[Option<String>]) -> String {
    let mut hidden = String::with_capacity(text.len());
    let mut at = 0usize;
    for (idx, reg) in regions.iter().enumerate() {
        hidden.push_str(&text[at..reg.start]);
        let length = reg.end - reg.start;
        match marks[idx].as_deref() {
            None => {
                for _ in 0..length {
                    hidden.push(reg.fill);
                }
            }
            Some(mark) => {
                if length > 0 {
                    if mark.len() <= length {
                        hidden.push_str(mark);
                        for _ in 0..(length - mark.len()) {
                            hidden.push('9');
                        }
                    } else {
                        hidden.push_str(&mark[..1]);
                        for _ in 0..(length - 1) {
                            hidden.push('9');
                        }
                    }
                }
            }
        }
        at = reg.end;
    }
    hidden.push_str(&text[at..]);
    hidden
}

fn overlay(text: &str, scan: &TemplateScan, host_lines: &[Line]) -> Vec<Line> {
    let mut classes: Vec<Option<TokenClass>> = classes_from_lines(host_lines)
        .into_iter()
        .map(|cls| match cls {
            Some(TokenClass::Plain | TokenClass::Whitespace) => None,
            other => other,
        })
        .collect();
    if classes.len() != text.len() {
        panic!("The host's lines do not reconstruct the hidden source");
    }

    for &TemplateRegion { start, end, .. } in &scan.regions {
        let mut depth: isize = 0;
        let mut balanced = true;
        for i in start..end {
            classes[i] = scan.classes[i];
            if classes[i] != Some(TokenClass::Bracket) || !text.is_char_boundary(i) {
                continue;
            }
            let ch = text[i..].chars().next().expect("char boundary");
            if is_opening_bracket(ch) {
                depth += 1;
            } else {
                depth -= 1;
                if depth < 0 {
                    balanced = false;
                }
            }
        }
        if !balanced || depth != 0 {
            for cls in &mut classes[start..end] {
                if *cls == Some(TokenClass::Bracket) {
                    *cls = Some(TokenClass::Punctuation);
                }
            }
        }
    }
    lines_from_classes(text, &classes)
}

fn is_cut_digit(b: u8, numbers: bool) -> bool {
    if numbers {
        matches!(b, b'0' | b'2'..=b'8')
    } else {
        matches!(b, b'0' | b'2'..=b'8' | b'a'..=b'z' | b'A'..=b'Z')
    }
}

fn reveal(
    document: &Document,
    text: &str,
    regions: &[TemplateRegion],
    marks: &[Option<String>],
    hidden: &str,
    numbers: bool,
) -> (
    Vec<StructureNode>,
    Vec<StructureNode>,
    HashMap<String, Vec<Definition>>,
) {
    let source = StructureSource::new(text);

    let first_region = |offset: usize| -> usize {
        let mut low = 0usize;
        let mut high = regions.len();
        while low < high {
            let mid = (low + high) / 2;
            if regions[mid].end <= offset {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low
    };

    let region_around = |offset: usize| -> Option<TemplateRegion> {
        let reg = regions.get(first_region(offset)).copied()?;
        (reg.start < offset).then_some(reg)
    };

    let spell_range = |from: usize, to: usize| -> String {
        let mut spelled = String::new();
        let mut at = from;
        let mut r = first_region(from);
        while r < regions.len() && regions[r].start < to {
            let reg = regions[r];
            let slice_start = at.max(reg.start);
            if slice_start > at {
                spelled.push_str(&text[at..slice_start]);
            }
            spelled.push_str(&one_line(&text[reg.start..reg.end]));
            at = reg.end;
            r += 1;
        }
        if at < to {
            spelled.push_str(&text[at..to]);
        }
        spelled
    };

    let mut region_of: HashMap<&str, TemplateRegion> = HashMap::new();
    for (idx, &reg) in regions.iter().enumerate() {
        if let Some(ref mark) = marks[idx] {
            region_of.insert(mark.as_str(), reg);
        }
    }

    let first_byte = if numbers { b'1' } else { b'_' };

    let spell_cuts = |value: &str, node: &StructureNode| -> String {
        if !value.contains('…') {
            return value.to_owned();
        }
        let vbytes = value.as_bytes();
        let mut out = String::with_capacity(value.len());
        let mut emitted = 0usize;
        let mut search = 0usize;
        while let Some(rel_ell) = value[search..].find('…') {
            let ell_pos = search + rel_ell;
            let mut p = ell_pos;
            while p > emitted && is_cut_digit(vbytes[p - 1], numbers) {
                p -= 1;
            }
            if p > emitted && vbytes[p - 1] == first_byte {
                let cut_start = p - 1;
                let before = &value[..cut_start];
                let cut = &value[cut_start..ell_pos];

                let region_at = |anchor: Option<usize>| -> Option<TemplateRegion> {
                    let anchor = anchor?;
                    let tail = hidden.get(anchor..)?;
                    if !tail.starts_with(before) {
                        return None;
                    }
                    let start = anchor + before.len();
                    if !hidden.get(start..)?.starts_with(cut) {
                        return None;
                    }
                    let r = first_region(start);
                    let reg = *regions.get(r)?;
                    let mark = marks.get(r)?.as_deref()?;
                    (reg.start == start && mark.starts_with(cut)).then_some(reg)
                };

                if let Some(reg) =
                    region_at(Some(node.start_offset)).or_else(|| region_at(node.name_offset))
                {
                    out.push_str(&value[emitted..cut_start]);
                    out.push_str(&one_line(&text[reg.start..reg.end]));
                    out.push('…');
                    emitted = ell_pos + '…'.len_utf8();
                    search = emitted;
                    continue;
                }
            }
            search = ell_pos + '…'.len_utf8();
        }
        out.push_str(&value[emitted..]);
        out
    };

    let padded_re = if numbers {
        padded_number_mark_regex()
    } else {
        padded_name_mark_regex()
    };

    let spell_marks = |value: &str| -> String {
        padded_re
            .replace_all(value, |caps: &regex::Captures<'_>| {
                let read = &caps[0];
                let nine_pos = read.find('9').expect("padded mark contains 9");
                let mark = &read[..=nine_pos];
                let Some(&reg) = region_of.get(mark) else {
                    return read.to_owned();
                };
                let padding =
                    (read.len() - mark.len()).min((reg.end - reg.start).saturating_sub(mark.len()));
                format!(
                    "{}{}",
                    one_line(&text[reg.start..reg.end]),
                    &read[mark.len() + padding..]
                )
            })
            .into_owned()
    };

    struct RevealNodeCtx<'a> {
        hidden: &'a str,
        source: &'a StructureSource,
        region_around: &'a dyn Fn(usize) -> Option<TemplateRegion>,
        spell_range: &'a dyn Fn(usize, usize) -> String,
        spell_cuts: &'a dyn Fn(&str, &StructureNode) -> String,
        spell_marks: &'a dyn Fn(&str) -> String,
        renamed: HashMap<(usize, String), StructureNode>,
    }

    impl RevealNodeCtx<'_> {
        fn reveal_single_node(
            &mut self,
            node: &StructureNode,
            children: Vec<StructureNode>,
        ) -> StructureNode {
            let mut label = (self.spell_cuts)(&node.label, node);
            let revealed_name = node.name.as_ref().map(|raw_name| {
                let mut earlier = 0usize;
                let found_at = node
                    .name_offset
                    .and_then(|noff| {
                        self.hidden
                            .get(noff..node.end_offset)
                            .and_then(|s| s.find(raw_name.as_str()).map(|rel| (noff, rel)))
                    })
                    .filter(|&(noff, rel)| !has_word_char(&self.hidden[noff..noff + rel]));

                let spelled = if let Some((noff, rel)) = found_at {
                    let start = noff + rel;
                    let sp = (self.spell_range)(start, start + raw_name.len());
                    if !raw_name.is_empty() && node.start_offset < start {
                        let mut search_from = node.start_offset;
                        while search_from < start
                            && let Some(rel_hit) = self.hidden[search_from..].find(raw_name.as_str())
                        {
                            let hit = search_from + rel_hit;
                            if hit >= start {
                                break;
                            }
                            earlier += 1;
                            let step = self.hidden[hit..].chars().next().map_or(1, char::len_utf8);
                            search_from = hit + step;
                        }
                    }
                    sp
                } else {
                    (self.spell_marks)(&(self.spell_cuts)(raw_name, node))
                };

                if !raw_name.is_empty() {
                    let mut search_pos = 0usize;
                    let mut target_index = None;
                    let mut remaining = earlier;
                    while search_pos <= label.len()
                        && let Some(rel_idx) = label[search_pos..].find(raw_name.as_str())
                    {
                        let idx = search_pos + rel_idx;
                        if remaining == 0 {
                            target_index = Some(idx);
                            break;
                        }
                        remaining -= 1;
                        let step = label[idx..].chars().next().map_or(1, char::len_utf8);
                        search_pos = idx + step;
                    }
                    if let Some(idx) = target_index {
                        let mut next_label =
                            String::with_capacity(label.len() - raw_name.len() + spelled.len());
                        next_label.push_str(&label[..idx]);
                        next_label.push_str(&spelled);
                        next_label.push_str(&label[idx + raw_name.len()..]);
                        label = next_label;
                    }
                }
                spelled
            });

            label = (self.spell_marks)(&label);
            let start_offset = (self.region_around)(node.start_offset)
                .map_or(node.start_offset, |r| r.start);
            let end_offset = (self.region_around)(node.end_offset)
                .map_or(node.end_offset, |r| r.end);
            let start_line = line_index_of(&self.source.line_starts, start_offset);
            let end_probe = end_offset.saturating_sub(1).max(start_offset);
            let end_line = line_index_of(&self.source.line_starts, end_probe);

            let revealed = StructureNode {
                kind: node.kind,
                label,
                name: revealed_name,
                name_offset: node.name_offset,
                start_line,
                end_line,
                start_col: self.source.columns.column_of(start_line, start_offset),
                end_col: self.source.columns.column_of(end_line, end_offset),
                start_offset,
                end_offset,
                depth: node.depth,
                children,
                meta: node.meta.clone(),
                ast_kinds: node.ast_kinds.clone(),
            };
            if let Some(ref orig_name) = node.name {
                self.renamed.insert(
                    (node.start_offset, orig_name.clone()),
                    revealed.clone_without_children(),
                );
            }
            revealed
        }
    }

    enum RevealStep<'a> {
        Enter(&'a StructureNode),
        Build(&'a StructureNode, usize),
    }

    let mut reveal_ctx = RevealNodeCtx {
        hidden,
        source: &source,
        region_around: &region_around,
        spell_range: &spell_range,
        spell_cuts: &spell_cuts,
        spell_marks: &spell_marks,
        renamed: HashMap::new(),
    };
    let mut work: Vec<RevealStep<'_>> = document
        .structure
        .iter()
        .rev()
        .map(RevealStep::Enter)
        .collect();
    let mut built_nodes: Vec<StructureNode> = Vec::new();
    while let Some(step) = work.pop() {
        match step {
            RevealStep::Enter(node) => {
                work.push(RevealStep::Build(node, node.children.len()));
                for child in node.children.iter().rev() {
                    work.push(RevealStep::Enter(child));
                }
            }
            RevealStep::Build(node, child_count) => {
                let split_at = built_nodes.len() - child_count;
                let children = built_nodes.split_off(split_at);
                built_nodes.push(reveal_ctx.reveal_single_node(node, children));
            }
        }
    }
    let renamed = reveal_ctx.renamed;
    let structure = built_nodes;
    let flat_structure = flatten_structure(&structure);

    let mut definitions: HashMap<String, Vec<Definition>> = HashMap::new();
    for declarations in document.definitions.values() {
        for decl in declarations {
            let revealed = match renamed.get(&(decl.start_offset, decl.name.clone())) {
                Some(node) => Definition {
                    name: node.name.clone().unwrap_or_else(|| decl.name.clone()),
                    kind: decl.kind,
                    start_line: node.start_line,
                    end_line: node.end_line,
                    start_offset: node.start_offset,
                    end_offset: node.end_offset,
                },
                None => {
                    let start_line = line_index_of(&source.line_starts, decl.start_offset);
                    let end_probe = decl.end_offset.saturating_sub(1).max(decl.start_offset);
                    let end_line = line_index_of(&source.line_starts, end_probe);
                    Definition {
                        name: decl.name.clone(),
                        kind: decl.kind,
                        start_line,
                        end_line,
                        start_offset: decl.start_offset,
                        end_offset: decl.end_offset,
                    }
                }
            };
            definitions
                .entry(revealed.name.clone())
                .or_default()
                .push(revealed);
        }
    }

    (structure, flat_structure, definitions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::jinja::JINJA_SYNTAX;
    use crate::languages::registry::{
        MAX_TEMPLATE_LAYERS, filename_settles_language, language_for_file, language_for_name,
    };
    use crate::languages::scanned::lean_language;

    #[test]
    fn template_layer_detection_stops_at_max_template_layers() {
        assert_eq!(language_for_file(Some("page.html.j2")).id(), "jinja-html");
        assert!(filename_settles_language(Some("page.html.j2")));
        let at_limit = format!("page.html{}", ".j2".repeat(MAX_TEMPLATE_LAYERS));
        let expected_at_limit = format!("{}html", "jinja-".repeat(MAX_TEMPLATE_LAYERS));
        assert_eq!(language_for_file(Some(&at_limit)).id(), expected_at_limit);
        assert_eq!(
            language_for_name(&expected_at_limit).unwrap().id(),
            expected_at_limit
        );

        let capped_id = ["jinja"; MAX_TEMPLATE_LAYERS].join("-");
        assert_eq!(
            language_for_file(Some("x.j2.j2.j2.j2.j2.j2")).id(),
            capped_id
        );
        assert_eq!(
            language_for_file(Some("page.html.j2.j2.j2.j2.j2.j2")).id(),
            capped_id
        );
        assert!(!filename_settles_language(Some("x.j2.j2.j2.j2.j2.j2")));
        let over_limit_name = format!("{}html", "jinja-".repeat(MAX_TEMPLATE_LAYERS + 1));
        assert!(language_for_name(&over_limit_name).is_none());
    }

    #[test]
    fn iterative_reveal_restores_deep_structure_trees_and_definitions() {
        let depth = 300usize;
        let lean_tmpl = template_language(JINJA_SYNTAX, lean_language());
        let src = format!(
            "{}def {{{{ fn_name }}}} := 1\n{}",
            "namespace N\n".repeat(depth),
            "end N\n".repeat(depth)
        );
        let doc = lean_tmpl.parse_document(&src, Some("Deep.lean.j2"), false);
        assert_eq!(doc.flat_structure.len(), depth + 1);
        assert_eq!(doc.flat_structure[0].label, "namespace N");
        let leaf = doc.flat_structure.last().unwrap();
        assert_eq!(leaf.depth, depth);
        assert_eq!(leaf.label, "def {{ fn_name }}");
        assert_eq!(leaf.name.as_deref(), Some("{{ fn_name }}"));
        assert!(doc.definitions.contains_key("{{ fn_name }}"));
        assert!(!doc.definitions.keys().any(|k| k.starts_with('_')));
    }
}
