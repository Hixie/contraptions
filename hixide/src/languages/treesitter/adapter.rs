use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::{Arc, OnceLock};

use streaming_iterator::StreamingIterator;
use tree_sitter::{InputEdit, Language as TsLanguage, Node, ParseOptions, Parser, Point, Query, QueryCursor, Tree};

use crate::languages::Highlighter;
use crate::languages::classes::{lines_from_classes, lines_from_classes_with_starts};
use crate::languages::structure::{LocatedEntry, StructureSource};
use crate::lines::{compute_line_starts, line_index_of};
use crate::model::{Document, Line, StructureKind, StructureNode, TokenClass, flatten_structure};

/// One node of a grammar's syntax tree.
pub type SyntaxNode<'tree> = Node<'tree>;

/// Structure entry declared by a syntax node.
#[derive(Debug, Clone)]
pub struct StructureEntry<'tree> {
    pub kind: StructureKind,
    pub label: String,
    pub name: Option<String>,
    pub name_offset: Option<usize>,
    pub extent: Option<SyntaxNode<'tree>>,
}

/// UTF-8 byte range in source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceRange {
    pub start: usize,
    pub end: usize,
}

/// UTF-8 byte offset together with its 0-based line and byte column on that line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourcePoint {
    pub index: usize,
    pub row: usize,
    pub column: usize,
}

impl SourcePoint {
    pub fn point(self) -> Point {
        Point::new(self.row, self.column)
    }
}

/// Rule finding comments that end earlier in the language than in the grammar's parse.
pub trait ShortComments: Send + Sync {
    fn next(
        &self,
        root: SyntaxNode<'_>,
        source: &str,
        from: SourcePoint,
    ) -> Option<SourceRange>;
}

/// Token classes for each byte of an embedded language stretch.
pub type EmbeddedClasses = Arc<[Option<TokenClass>]>;

/// Incremental updater carried by an embedded language coloring during live editing.
pub trait EmbeddedUpdater: Send {
    fn update(self: Box<Self>, text: &str) -> EmbeddedColoring;
}

/// Token classes of an embedded language stretch, with an optional incremental updater.
pub struct EmbeddedColoring {
    pub classes: EmbeddedClasses,
    pub updater: Option<Box<dyn EmbeddedUpdater>>,
}

/// A stretch of host source colored by another language.
pub struct EmbeddedStretch {
    pub start: usize,
    pub end: usize,
    pub key: String,
    pub slot: String,
    pub color: Box<dyn FnOnce(bool, Option<EmbeddedColoring>) -> Option<EmbeddedColoring>>,
}

struct EmbeddedMemo {
    classes: HashMap<String, EmbeddedClasses>,
    colorings: HashMap<String, EmbeddedColoring>,
}

impl EmbeddedMemo {
    fn new() -> Self {
        Self {
            classes: HashMap::new(),
            colorings: HashMap::new(),
        }
    }
}

struct CompiledGrammar {
    language: TsLanguage,
    query: Query,
    capture_classes: Box<[TokenClass]>,
}

/// Language definition running on the shared Tree-sitter adapter.
pub struct TreeSitterGrammar {
    pub id: &'static str,
    pub language: fn() -> TsLanguage,
    pub highlight_query: &'static str,
    pub structure_parents: Option<&'static [&'static str]>,
    pub structure_entry: for<'tree, 'src> fn(SyntaxNode<'tree>, &'src str) -> Option<StructureEntry<'tree>>,
    pub doc_comments: Option<fn(SyntaxNode<'_>, &str) -> Vec<SourceRange>>,
    pub insignificant_line_breaks: Option<fn(&str) -> Cow<'_, str>>,
    pub short_comments: Option<&'static dyn ShortComments>,
    pub embedded: Option<fn(SyntaxNode<'_>, &str) -> Vec<EmbeddedStretch>>,
    compiled: OnceLock<CompiledGrammar>,
}

impl TreeSitterGrammar {
    #[expect(clippy::too_many_arguments)]
    pub const fn new(
        id: &'static str,
        language: fn() -> TsLanguage,
        highlight_query: &'static str,
        structure_parents: Option<&'static [&'static str]>,
        structure_entry: for<'tree, 'src> fn(SyntaxNode<'tree>, &'src str) -> Option<StructureEntry<'tree>>,
        doc_comments: Option<fn(SyntaxNode<'_>, &str) -> Vec<SourceRange>>,
        insignificant_line_breaks: Option<fn(&str) -> Cow<'_, str>>,
        short_comments: Option<&'static dyn ShortComments>,
        embedded: Option<fn(SyntaxNode<'_>, &str) -> Vec<EmbeddedStretch>>,
    ) -> Self {
        Self {
            id,
            language,
            highlight_query,
            structure_parents,
            structure_entry,
            doc_comments,
            insignificant_line_breaks,
            short_comments,
            embedded,
            compiled: OnceLock::new(),
        }
    }

    fn compiled(&self) -> &CompiledGrammar {
        self.compiled.get_or_init(|| {
            let language = (self.language)();
            let query = Query::new(&language, self.highlight_query).unwrap_or_else(|err| {
                panic!("hixide: invalid {} highlight query: {err}", self.id);
            });
            let mut capture_classes = Vec::with_capacity(query.capture_names().len());
            for &name in query.capture_names() {
                let cls = TokenClass::from_name(name).unwrap_or_else(|| {
                    panic!(
                        "hixide: the {} highlight query captures \"{name}\", which is not a token class.",
                        self.id
                    );
                });
                capture_classes.push(cls);
            }
            CompiledGrammar {
                language,
                query,
                capture_classes: capture_classes.into_boxed_slice(),
            }
        })
    }

    fn new_parser(&self, compiled: &CompiledGrammar) -> Parser {
        let mut parser = Parser::new();
        parser
            .set_language(&compiled.language)
            .unwrap_or_else(|err| panic!("hixide: failed to set {} language: {err}", self.id));
        parser
    }

    /// Force compilation and validation of the grammar and its highlight query.
    pub fn validate(&self) {
        let _ = self.compiled();
    }
}

/// Source text slice covered by `node`.
#[inline]
pub fn node_text<'a>(node: SyntaxNode<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}

/// All children of `node` in document order.
pub fn all_children<'tree>(node: SyntaxNode<'tree>) -> Vec<SyntaxNode<'tree>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).collect()
}

/// Named children of `node` in document order.
pub fn named_children<'tree>(node: SyntaxNode<'tree>) -> Vec<SyntaxNode<'tree>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

/// Collapse runs of Unicode whitespace into single ASCII spaces and trim ends.
pub fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_ws = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                in_ws = true;
            }
        } else {
            if in_ws {
                out.push(' ');
                in_ws = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Collect `root` and its descendants matching any kind in `types` in pre-order,
/// iteratively without call-stack recursion. When `from` is given, subtrees ending
/// strictly before `from` are skipped.
pub fn descendants_of_type<'tree>(
    root: SyntaxNode<'tree>,
    types: &[&str],
    from: Option<Point>,
) -> Vec<SyntaxNode<'tree>> {
    let mut out = Vec::new();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        let include = match from {
            Some(pt) => node.end_position() >= pt,
            None => true,
        };
        if include && types.contains(&node.kind()) {
            out.push(node);
        }
        let descended = if !include {
            false
        } else if let Some(pt) = from {
            cursor.goto_first_child_for_point(pt).is_some()
        } else {
            cursor.goto_first_child()
        };
        if descended {
            continue;
        }
        loop {
            if cursor.depth() == 0 {
                return out;
            }
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return out;
            }
        }
    }
}

struct Parse {
    plain: String,
    source: String,
    line_starts: Vec<usize>,
    plain_tree: Tree,
    comments: Vec<SourceRange>,
    tree: Tree,
}

const SHORT_COMMENT_WORK: f64 = 4.0;
const SHORT_COMMENT_FLOOR: f64 = 4096.0;

fn parser_text<'a>(grammar: &TreeSitterGrammar, text: &'a str) -> Cow<'a, str> {
    match grammar.insignificant_line_breaks {
        Some(transform) => transform(text),
        None => Cow::Borrowed(text),
    }
}

fn parse_with_work(parser: &mut Parser, text: &str, old_tree: Option<&Tree>, work: &mut usize) -> Tree {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut progress = |_: &tree_sitter::ParseState| -> ControlFlow<()> {
        *work += 1;
        ControlFlow::Continue(())
    };
    let options = ParseOptions::new().progress_callback(&mut progress);
    parser
        .parse_with_options(
            &mut |i, _| if i < len { &bytes[i..] } else { &[][..] },
            old_tree,
            Some(options),
        )
        .expect("hixide: Tree-sitter returned no tree.")
}

fn reparse(parser: &mut Parser, tree: &Tree, edit: &InputEdit, source: &str) -> Tree {
    let mut edited = tree.clone();
    edited.edit(edit);
    parser
        .parse(source, Some(&edited))
        .expect("hixide: Tree-sitter returned no tree.")
}

#[derive(Clone, Copy)]
struct TextEdit {
    start: usize,
    old_end: usize,
    new_end: usize,
}

fn text_edit(before: &str, after: &str) -> TextEdit {
    let before_bytes = before.as_bytes();
    let after_bytes = after.as_bytes();
    let shortest = before_bytes.len().min(after_bytes.len());
    let mut start = 0usize;
    while start < shortest && before_bytes[start] == after_bytes[start] {
        start += 1;
    }
    while start > 0 && !before.is_char_boundary(start) {
        start -= 1;
    }
    let mut tail = 0usize;
    while tail < shortest - start
        && before_bytes[before_bytes.len() - 1 - tail] == after_bytes[after_bytes.len() - 1 - tail]
    {
        tail += 1;
    }
    while tail > 0
        && (!before.is_char_boundary(before_bytes.len() - tail)
            || !after.is_char_boundary(after_bytes.len() - tail))
    {
        tail -= 1;
    }
    TextEdit {
        start,
        old_end: before_bytes.len() - tail,
        new_end: after_bytes.len() - tail,
    }
}

fn point(line_starts: &[usize], offset: usize) -> Point {
    let row = line_index_of(line_starts, offset);
    Point::new(row, offset - line_starts[row])
}

fn source_point(line_starts: &[usize], index: usize) -> SourcePoint {
    let pt = point(line_starts, index);
    SourcePoint {
        index,
        row: pt.row,
        column: pt.column,
    }
}

fn tree_edit(edit: TextEdit, before_starts: &[usize], after_starts: &[usize]) -> InputEdit {
    InputEdit {
        start_byte: edit.start,
        old_end_byte: edit.old_end,
        new_end_byte: edit.new_end,
        start_position: point(before_starts, edit.start),
        old_end_position: point(before_starts, edit.old_end),
        new_end_position: point(after_starts, edit.new_end),
    }
}

fn blank_range_preserving_newlines(source: &str, start: usize, end: usize) -> String {
    let mut bytes = source.as_bytes().to_vec();
    for b in &mut bytes[start..end] {
        if *b != b'\r' && *b != b'\n' {
            *b = b' ';
        }
    }
    String::from_utf8(bytes).expect("blanking ASCII spaces between UTF-8 boundaries preserves UTF-8")
}

fn parse_source(
    grammar: &TreeSitterGrammar,
    parser: &mut Parser,
    text: &str,
    previous: Option<&Parse>,
) -> Parse {
    let plain = parser_text(grammar, text).into_owned();
    let line_starts = compute_line_starts(&plain);
    let mut plain_work = 0usize;
    let mut plain_tree = match previous {
        None => parse_with_work(parser, &plain, None, &mut plain_work),
        Some(prev) => {
            let edit = tree_edit(
                text_edit(&prev.plain, &plain),
                &prev.line_starts,
                &line_starts,
            );
            reparse(parser, &prev.plain_tree, &edit, &plain)
        }
    };

    if let (Some(rule), Some(prev)) = (grammar.short_comments, previous)
        && (!prev.comments.is_empty()
            || plain_tree.root_node().has_error()
            || rule
                .next(plain_tree.root_node(), &plain, source_point(&line_starts, 0))
                .is_some())
    {
        plain_tree = parse_with_work(parser, &plain, None, &mut plain_work);
    }

    let mut comments = Vec::new();
    let mut source = plain.clone();
    let mut tree = plain_tree.clone();

    if let Some(rule) = grammar.short_comments {
        let round = 1.0 + (plain_work as f64) / 16.0;
        let mut work = SHORT_COMMENT_WORK * (plain_work as f64) + SHORT_COMMENT_FLOOR;
        let mut from = 0usize;
        loop {
            work -= round;
            if work < 0.0 {
                break;
            }
            let Some(comment) = rule.next(tree.root_node(), &source, source_point(&line_starts, from))
            else {
                break;
            };
            assert!(
                comment.start >= from && comment.end > comment.start,
                "hixide: the {} grammar gave a short comment from {} to {}, which does not follow {from}.",
                grammar.id,
                comment.start,
                comment.end,
            );
            let blanked = blank_range_preserving_newlines(&source, comment.start, comment.end);
            let mut edited = tree.clone();
            edited.edit(&tree_edit(
                TextEdit {
                    start: comment.start,
                    old_end: comment.end,
                    new_end: comment.end,
                },
                &line_starts,
                &line_starts,
            ));

            let blanked_bytes = blanked.as_bytes();
            let blanked_len = blanked_bytes.len();
            let mut progress = |_: &tree_sitter::ParseState| -> ControlFlow<()> {
                work -= 1.0;
                if work < 0.0 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            };
            let options = ParseOptions::new().progress_callback(&mut progress);
            let next_tree = parser.parse_with_options(
                &mut |i, _| if i < blanked_len { &blanked_bytes[i..] } else { &[][..] },
                Some(&edited),
                Some(options),
            );
            let Some(next_tree) = next_tree else {
                parser.reset();
                break;
            };
            tree = next_tree;
            source = blanked;
            comments.push(comment);
            from = comment.end;
        }
    }

    Parse {
        plain,
        source,
        line_starts,
        plain_tree,
        comments,
        tree,
    }
}

struct RawCapture {
    start: usize,
    end: usize,
    pattern_index: usize,
    cls: TokenClass,
}

fn classify(
    grammar: &TreeSitterGrammar,
    compiled: &CompiledGrammar,
    parse: &Parse,
    text: &str,
    memo: Option<&mut EmbeddedMemo>,
    mut previous: Option<&mut EmbeddedMemo>,
) -> Vec<Option<TokenClass>> {
    let length = text.len();
    let mut classes = vec![None; length];

    let mut cursor = QueryCursor::new();
    let mut raw_captures = Vec::new();
    {
        let mut stream =
            cursor.captures(&compiled.query, parse.tree.root_node(), parse.source.as_bytes());
        while let Some((mat, capture_idx)) = stream.next() {
            let cap = mat.captures()[*capture_idx];
            raw_captures.push(RawCapture {
                start: cap.node.start_byte(),
                end: cap.node.end_byte(),
                pattern_index: mat.pattern_index,
                cls: compiled.capture_classes[cap.index as usize],
            });
        }
    }

    raw_captures.sort_by(|left, right| {
        left.start
            .cmp(&right.start)
            .then_with(|| right.end.cmp(&left.end))
            .then_with(|| left.pattern_index.cmp(&right.pattern_index))
    });

    let mut claimed_start = usize::MAX;
    let mut claimed_end = usize::MAX;
    for cap in raw_captures {
        if cap.start == claimed_start && cap.end == claimed_end {
            continue;
        }
        claimed_start = cap.start;
        claimed_end = cap.end;
        let end = cap.end.min(length);
        if cap.start < end {
            classes[cap.start..end].fill(Some(cap.cls));
        }
    }

    for range in &parse.comments {
        let end = range.end.min(length);
        if range.start < end {
            classes[range.start..end].fill(Some(TokenClass::Comment));
        }
    }

    if let Some(doc_comments) = grammar.doc_comments {
        for range in doc_comments(parse.tree.root_node(), text) {
            let end = range.end.min(length);
            if range.start < end {
                classes[range.start..end].fill(Some(TokenClass::DocComment));
            }
        }
    }

    if let Some(embedded_fn) = grammar.embedded {
        let editing = memo.is_some();
        let mut local_memo = EmbeddedMemo::new();
        let seen = match memo {
            Some(m) => m,
            None => &mut local_memo,
        };
        for stretch in embedded_fn(parse.tree.root_node(), text) {
            let earlier = previous
                .as_deref_mut()
                .and_then(|p| p.colorings.remove(&stretch.slot));
            let cached = seen
                .classes
                .get(&stretch.key)
                .cloned()
                .or_else(|| previous.as_ref().and_then(|p| p.classes.get(&stretch.key).cloned()));
            let embedded_classes = match cached {
                Some(found) => {
                    if let Some(earlier) = earlier {
                        seen.colorings.insert(stretch.slot, earlier);
                    }
                    found
                }
                None => {
                    let Some(coloring) = (stretch.color)(editing, earlier) else {
                        continue;
                    };
                    let found = coloring.classes.clone();
                    seen.colorings.insert(stretch.slot, coloring);
                    found
                }
            };
            let expected_len = stretch.end.saturating_sub(stretch.start);
            assert!(
                embedded_classes.len() == expected_len,
                "hixide: the {} grammar gave {} classes for a stretch of {} bytes.",
                grammar.id,
                embedded_classes.len(),
                expected_len,
            );
            seen.classes.insert(stretch.key, embedded_classes.clone());
            for (idx, &cls) in embedded_classes.iter().enumerate() {
                classes[stretch.start + idx] = cls;
            }
        }
    }

    classes
}

fn color_lines(
    grammar: &TreeSitterGrammar,
    compiled: &CompiledGrammar,
    parse: &Parse,
    text: &str,
    memo: Option<&mut EmbeddedMemo>,
    previous: Option<&mut EmbeddedMemo>,
) -> Vec<Line> {
    let classes = classify(grammar, compiled, parse, text, memo, previous);
    if parse.plain == text {
        lines_from_classes_with_starts(text, &classes, &parse.line_starts)
    } else {
        lines_from_classes(text, &classes)
    }
}

fn can_descend(grammar: &TreeSitterGrammar, node: SyntaxNode<'_>) -> bool {
    node.child_count() > 0
        && grammar
            .structure_parents
            .is_none_or(|parents| parents.contains(&node.kind()))
}

/// Walk the syntax tree iteratively with a single cursor to build `StructureNode` entries.
fn structure_nodes(
    grammar: &TreeSitterGrammar,
    root: SyntaxNode<'_>,
    text: &str,
    source: &mut StructureSource,
) -> Vec<StructureNode> {
    struct Frame {
        depth: usize,
        entry_mark: Option<usize>,
    }

    if !can_descend(grammar, root) {
        return Vec::new();
    }

    let mut cursor = root.walk();
    if !cursor.goto_first_child() {
        return Vec::new();
    }

    let mut stack = vec![Frame {
        depth: 0,
        entry_mark: None,
    }];
    let mut built: Vec<StructureNode> = Vec::new();

    loop {
        let child = cursor.node();
        let depth = stack.last().expect("non-empty frame stack").depth;

        let (next_depth, entry_mark) = if let Some(entry) = (grammar.structure_entry)(child, text) {
            let extent = entry.extent.unwrap_or(child);
            let node = source.place_entry(
                LocatedEntry {
                    kind: entry.kind,
                    label: entry.label,
                    name: entry.name,
                    name_offset: entry.name_offset,
                    start_offset: extent.start_byte(),
                    end_offset: extent.end_byte(),
                    ast_kind: child.kind().to_owned(),
                    meta: None,
                },
                depth,
            );
            let mark = built.len();
            built.push(node);
            (depth + 1, Some(mark))
        } else {
            (depth, None)
        };

        if can_descend(grammar, child) && cursor.goto_first_child() {
            stack.push(Frame {
                depth: next_depth,
                entry_mark,
            });
            continue;
        }

        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            let finished = stack.pop().expect("non-empty frame stack");
            if let Some(mark) = finished.entry_mark {
                let children = built.split_off(mark + 1);
                built[mark].children = children;
            }
            if stack.is_empty() || !cursor.goto_parent() {
                return built;
            }
        }
    }
}

/// Token classes for each byte of `text` through `grammar`.
pub fn token_classes(grammar: &TreeSitterGrammar, text: &str) -> Vec<Option<TokenClass>> {
    let compiled = grammar.compiled();
    let mut parser = grammar.new_parser(compiled);
    let parse = parse_source(grammar, &mut parser, text, None);
    classify(grammar, compiled, &parse, text, None, None)
}

/// Highlight `text` into display lines through `grammar`.
pub fn highlight_lines(grammar: &TreeSitterGrammar, text: &str) -> Vec<Line> {
    let compiled = grammar.compiled();
    let mut parser = grammar.new_parser(compiled);
    let parse = parse_source(grammar, &mut parser, text, None);
    color_lines(grammar, compiled, &parse, text, None, None)
}

/// Parse `text` into colored lines, structure tree, flattened structure, and definitions.
pub fn parse_document(grammar: &TreeSitterGrammar, text: &str) -> Document {
    parse_document_with(grammar, text, |_, _, _| {})
}

/// Parse `text` like `parse_document`, with `adjust` rearranging the structure tree
/// that the syntax tree's root describes before it is flattened.
pub fn parse_document_with(
    grammar: &TreeSitterGrammar,
    text: &str,
    adjust: impl FnOnce(SyntaxNode<'_>, &mut Vec<StructureNode>, &mut StructureSource),
) -> Document {
    let compiled = grammar.compiled();
    let mut parser = grammar.new_parser(compiled);
    let parse = parse_source(grammar, &mut parser, text, None);
    let mut source = StructureSource::new(text);
    let mut structure = structure_nodes(grammar, parse.tree.root_node(), text, &mut source);
    adjust(parse.tree.root_node(), &mut structure, &mut source);
    let flat_structure = flatten_structure(&structure);
    let lines = color_lines(grammar, compiled, &parse, text, None, None);
    Document {
        text: Arc::from(text),
        lines,
        structure,
        flat_structure,
        definitions: source.definitions,
    }
}

/// Incremental highlighter backed by Tree-sitter's `Tree::edit` and re-parsing.
pub struct TreeSitterHighlighter {
    grammar: &'static TreeSitterGrammar,
    parser: Parser,
    text: String,
    parse: Parse,
    memo: EmbeddedMemo,
    lines: Vec<Line>,
}

impl Highlighter for TreeSitterHighlighter {
    fn lines(&self) -> &[Line] {
        &self.lines
    }

    fn update(&mut self, next: &str) -> &[Line] {
        if next == self.text {
            return &self.lines;
        }
        let compiled = self.grammar.compiled();
        let next_parse = parse_source(self.grammar, &mut self.parser, next, Some(&self.parse));
        self.parse = next_parse;
        self.text.clear();
        self.text.push_str(next);
        let mut previous_memo = std::mem::replace(&mut self.memo, EmbeddedMemo::new());
        self.lines = color_lines(
            self.grammar,
            compiled,
            &self.parse,
            &self.text,
            Some(&mut self.memo),
            Some(&mut previous_memo),
        );
        &self.lines
    }
}

pub fn create_highlighter(
    grammar: &'static TreeSitterGrammar,
    initial: &str,
) -> Box<dyn Highlighter> {
    let compiled = grammar.compiled();
    let mut parser = grammar.new_parser(compiled);
    let parse = parse_source(grammar, &mut parser, initial, None);
    let mut memo = EmbeddedMemo::new();
    let lines = color_lines(grammar, compiled, &parse, initial, Some(&mut memo), None);
    Box::new(TreeSitterHighlighter {
        grammar,
        parser,
        text: initial.to_owned(),
        parse,
        memo,
        lines,
    })
}
