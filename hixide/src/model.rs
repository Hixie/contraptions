use std::collections::HashMap;
use std::sync::Arc;

/// Lexical and semantic classification of a contiguous run of source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenClass {
    Plain,
    Whitespace,
    Keyword,
    ControlKeyword,
    StorageKeyword,
    Operator,
    Punctuation,
    Bracket,
    String,
    Template,
    Number,
    Boolean,
    Regex,
    Comment,
    DocComment,
    MarkdownQuote,
    SectionHeader,
    TypeName,
    TypeKeyword,
    InterfaceName,
    FunctionName,
    CallName,
    Accent,
    SchemaKey,
    PropertyName,
    Parameter,
    Binding,
    Identifier,
    DiffAdd,
    DiffDel,
    DiffHunk,
    DiffMeta,
}

impl TokenClass {
    pub fn is_comment(self) -> bool {
        matches!(self, Self::Comment | Self::DocComment)
    }

    pub fn is_identifier_occurrence(self) -> bool {
        matches!(
            self,
            Self::Binding
                | Self::Parameter
                | Self::CallName
                | Self::FunctionName
                | Self::TypeName
                | Self::InterfaceName
                | Self::Identifier
        )
    }

    pub fn is_literal_content(self) -> bool {
        matches!(
            self,
            Self::String
                | Self::Template
                | Self::Regex
                | Self::Comment
                | Self::DocComment
                | Self::MarkdownQuote
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Whitespace => "whitespace",
            Self::Keyword => "keyword",
            Self::ControlKeyword => "controlKeyword",
            Self::StorageKeyword => "storageKeyword",
            Self::Operator => "operator",
            Self::Punctuation => "punctuation",
            Self::Bracket => "bracket",
            Self::String => "string",
            Self::Template => "template",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::Regex => "regex",
            Self::Comment => "comment",
            Self::DocComment => "docComment",
            Self::MarkdownQuote => "markdownQuote",
            Self::SectionHeader => "sectionHeader",
            Self::TypeName => "typeName",
            Self::TypeKeyword => "typeKeyword",
            Self::InterfaceName => "interfaceName",
            Self::FunctionName => "functionName",
            Self::CallName => "callName",
            Self::Accent => "accent",
            Self::SchemaKey => "schemaKey",
            Self::PropertyName => "propertyName",
            Self::Parameter => "parameter",
            Self::Binding => "binding",
            Self::Identifier => "identifier",
            Self::DiffAdd => "diffAdd",
            Self::DiffDel => "diffDel",
            Self::DiffHunk => "diffHunk",
            Self::DiffMeta => "diffMeta",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "plain" => Self::Plain,
            "whitespace" => Self::Whitespace,
            "keyword" => Self::Keyword,
            "controlKeyword" => Self::ControlKeyword,
            "storageKeyword" => Self::StorageKeyword,
            "operator" => Self::Operator,
            "punctuation" => Self::Punctuation,
            "bracket" => Self::Bracket,
            "string" => Self::String,
            "template" => Self::Template,
            "number" => Self::Number,
            "boolean" => Self::Boolean,
            "regex" => Self::Regex,
            "comment" => Self::Comment,
            "docComment" => Self::DocComment,
            "markdownQuote" => Self::MarkdownQuote,
            "sectionHeader" => Self::SectionHeader,
            "typeName" => Self::TypeName,
            "typeKeyword" => Self::TypeKeyword,
            "interfaceName" => Self::InterfaceName,
            "functionName" => Self::FunctionName,
            "callName" => Self::CallName,
            "accent" => Self::Accent,
            "schemaKey" => Self::SchemaKey,
            "propertyName" => Self::PropertyName,
            "parameter" => Self::Parameter,
            "binding" => Self::Binding,
            "identifier" => Self::Identifier,
            "diffAdd" => Self::DiffAdd,
            "diffDel" => Self::DiffDel,
            "diffHunk" => Self::DiffHunk,
            "diffMeta" => Self::DiffMeta,
            _ => return None,
        })
    }
}

/// Which representation of the underlying source the pager displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ViewMode {
    #[default]
    Source,
    Rendered,
}

/// Full-row background tint for diff views.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineBg {
    Add,
    Del,
}

const NO_BRACKET_DEPTH: u32 = u32::MAX;
const STYLE_BOLD: u8 = 1 << 0;
const STYLE_ITALIC: u8 = 1 << 1;
const STYLE_UNDERLINE: u8 = 1 << 2;
const STYLE_STRIKETHROUGH: u8 = 1 << 3;

fn update_boxed_default<T: Default + PartialEq>(
    slot: &mut Option<Box<T>>,
    mutate: impl FnOnce(&mut T),
) {
    let mut temp = match slot.take() {
        Some(boxed) => *boxed,
        None => T::default(),
    };
    mutate(&mut temp);
    if temp != T::default() {
        *slot = Some(Box::new(temp));
    }
}

/// Link and definition-target strings attached to spans that carry them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct SpanExtra {
    exact_definition_name: Option<String>,
    exact_definition_display_name: Option<String>,
    href: Option<String>,
}

/// A colored run of text on a single logical (pre-wrap) source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// 0-based Unicode scalar (`char`) column where this span starts on its line.
    pub col: usize,
    pub text: String,
    extra: Option<Box<SpanExtra>>,
    bracket_depth_raw: u32,
    pub cls: TokenClass,
    style_flags: u8,
}

impl Span {
    pub fn simple(col: usize, text: impl Into<String>, cls: TokenClass) -> Self {
        Self {
            col,
            text: text.into(),
            extra: None,
            bracket_depth_raw: NO_BRACKET_DEPTH,
            cls,
            style_flags: 0,
        }
    }

    pub fn bracket(col: usize, text: impl Into<String>, depth: usize) -> Self {
        let mut s = Self::simple(col, text, TokenClass::Bracket);
        s.set_bracket_depth(Some(depth));
        s
    }

    #[inline]
    pub fn bracket_depth(&self) -> Option<usize> {
        (self.bracket_depth_raw != NO_BRACKET_DEPTH).then(|| {
            usize::try_from(self.bracket_depth_raw).expect("bracket depth fits in usize")
        })
    }

    #[inline]
    pub fn set_bracket_depth(&mut self, depth: Option<usize>) {
        self.bracket_depth_raw = match depth {
            Some(d) => {
                let raw = u32::try_from(d).expect("bracket depth exceeds u32");
                assert!(raw != NO_BRACKET_DEPTH, "bracket depth exceeds u32");
                raw
            }
            None => NO_BRACKET_DEPTH,
        };
    }

    #[inline]
    fn set_style_flag(&mut self, mask: u8, enabled: bool) {
        if enabled {
            self.style_flags |= mask;
        } else {
            self.style_flags &= !mask;
        }
    }

    #[inline]
    pub fn bold(&self) -> bool {
        (self.style_flags & STYLE_BOLD) != 0
    }

    #[inline]
    pub fn set_bold(&mut self, v: bool) {
        self.set_style_flag(STYLE_BOLD, v);
    }

    #[inline]
    pub fn italic(&self) -> bool {
        (self.style_flags & STYLE_ITALIC) != 0
    }

    #[inline]
    pub fn set_italic(&mut self, v: bool) {
        self.set_style_flag(STYLE_ITALIC, v);
    }

    #[inline]
    pub fn underline(&self) -> bool {
        (self.style_flags & STYLE_UNDERLINE) != 0
    }

    #[inline]
    pub fn set_underline(&mut self, v: bool) {
        self.set_style_flag(STYLE_UNDERLINE, v);
    }

    #[inline]
    pub fn strikethrough(&self) -> bool {
        (self.style_flags & STYLE_STRIKETHROUGH) != 0
    }

    #[inline]
    pub fn set_strikethrough(&mut self, v: bool) {
        self.set_style_flag(STYLE_STRIKETHROUGH, v);
    }

    #[inline]
    pub fn exact_definition_name(&self) -> Option<&str> {
        self.extra
            .as_deref()
            .and_then(|e| e.exact_definition_name.as_deref())
    }

    #[inline]
    pub fn set_exact_definition_name(&mut self, name: Option<String>) {
        update_boxed_default(&mut self.extra, |e| e.exact_definition_name = name);
    }

    #[inline]
    pub fn exact_definition_display_name(&self) -> Option<&str> {
        self.extra
            .as_deref()
            .and_then(|e| e.exact_definition_display_name.as_deref())
    }

    #[inline]
    pub fn set_exact_definition_display_name(&mut self, name: Option<String>) {
        update_boxed_default(&mut self.extra, |e| e.exact_definition_display_name = name);
    }

    #[inline]
    pub fn href(&self) -> Option<&str> {
        self.extra.as_deref().and_then(|e| e.href.as_deref())
    }

    #[inline]
    pub fn set_href(&mut self, href: Option<String>) {
        update_boxed_default(&mut self.extra, |e| e.href = href);
    }
}

/// Column alignment in a rendered Markdown table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellAlign {
    Left,
    Center,
    Right,
}

/// A row of a rendered Markdown table, or the rule under its header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRow {
    pub cells: Option<Vec<Line>>,
    pub align: Vec<CellAlign>,
    pub header: bool,
}

/// Rendered Markdown layout properties for wrapped paragraphs, hanging indents, and tables.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct LineLayout {
    continues: bool,
    hang: Option<String>,
    preformatted: bool,
    table: Option<TableRow>,
}

/// One logical display line and its colored spans.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Line {
    pub text: String,
    pub spans: Vec<Span>,
    layout: Option<Box<LineLayout>>,
    pub bg: Option<LineBg>,
    pub comment_is_code: bool,
    pub rendered_source_hidden: bool,
}

impl Line {
    pub fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        let spans = if text.is_empty() {
            Vec::new()
        } else {
            vec![Span::simple(0, text.clone(), TokenClass::Plain)]
        };
        Self {
            text,
            spans,
            ..Self::default()
        }
    }

    pub fn single_span(text: impl Into<String>, cls: TokenClass) -> Self {
        let text = text.into();
        let spans = if text.is_empty() {
            Vec::new()
        } else {
            vec![Span::simple(0, text.clone(), cls)]
        };
        Self {
            text,
            spans,
            ..Self::default()
        }
    }

    pub fn with_spans(text: impl Into<String>, spans: Vec<Span>) -> Self {
        Self {
            text: text.into(),
            spans,
            ..Self::default()
        }
    }

    #[inline]
    pub fn continues(&self) -> bool {
        self.layout.as_deref().is_some_and(|l| l.continues)
    }

    #[inline]
    pub fn set_continues(&mut self, v: bool) {
        update_boxed_default(&mut self.layout, |l| l.continues = v);
    }

    #[inline]
    pub fn hang(&self) -> Option<&str> {
        self.layout.as_deref().and_then(|l| l.hang.as_deref())
    }

    #[inline]
    pub fn set_hang(&mut self, h: Option<String>) {
        update_boxed_default(&mut self.layout, |l| l.hang = h);
    }

    #[inline]
    pub fn preformatted(&self) -> bool {
        self.layout.as_deref().is_some_and(|l| l.preformatted)
    }

    #[inline]
    pub fn set_preformatted(&mut self, v: bool) {
        update_boxed_default(&mut self.layout, |l| l.preformatted = v);
    }

    #[inline]
    pub fn table(&self) -> Option<&TableRow> {
        self.layout.as_deref().and_then(|l| l.table.as_ref())
    }

    #[inline]
    pub fn set_table(&mut self, t: Option<TableRow>) {
        update_boxed_default(&mut self.layout, |l| l.table = t);
    }
}

/// Kinds of structural nodes surfaced in the navigation tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StructureKind {
    Section,
    Import,
    Function,
    Closure,
    Variable,
    Schema,
    Object,
    Interface,
    TypeAlias,
    Class,
    Method,
    Export,
    Return,
    Control,
    Statement,
    Node,
    Comment,
    Hunk,
}

impl StructureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Section => "section",
            Self::Import => "import",
            Self::Function => "function",
            Self::Closure => "closure",
            Self::Variable => "variable",
            Self::Schema => "schema",
            Self::Object => "object",
            Self::Interface => "interface",
            Self::TypeAlias => "typeAlias",
            Self::Class => "class",
            Self::Method => "method",
            Self::Export => "export",
            Self::Return => "return",
            Self::Control => "control",
            Self::Statement => "statement",
            Self::Node => "node",
            Self::Comment => "comment",
            Self::Hunk => "hunk",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaField {
    pub name: String,
    pub ty: String,
    pub required: bool,
    pub fields: Vec<SchemaField>,
}

impl Drop for SchemaField {
    fn drop(&mut self) {
        let mut stack = std::mem::take(&mut self.fields);
        while let Some(mut child) = stack.pop() {
            stack.append(&mut child.fields);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaMeta {
    pub root_type: String,
    pub required: Vec<String>,
    pub fields: Vec<SchemaField>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeMember {
    pub name: String,
    pub ty: String,
    pub optional: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeForm {
    Interface,
    Alias,
}

impl TypeForm {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interface => "interface",
            Self::Alias => "alias",
        }
    }
}

/// Kind-specific metadata extracted from the AST for the Enter info card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeMeta {
    Schema(SchemaMeta),
    Closure {
        params: Vec<String>,
        returns: Vec<String>,
        signature: Option<String>,
    },
    Variable {
        binds_to: String,
        type_text: Option<String>,
    },
    Type {
        form: TypeForm,
        members: Vec<TypeMember>,
        alias_text: Option<String>,
    },
    Import {
        names: Vec<String>,
        module: String,
    },
}

/// A node in the structure tree. Line numbers are 0-based and inclusive;
/// columns are 0-based `char` offsets on the line; offsets are UTF-8 byte offsets.
#[derive(Debug)]
pub struct StructureNode {
    pub kind: StructureKind,
    pub label: String,
    pub name: Option<String>,
    pub name_offset: Option<usize>,
    pub start_line: usize,
    pub end_line: usize,
    pub start_col: usize,
    pub end_col: usize,
    pub start_offset: usize,
    pub end_offset: usize,
    pub depth: usize,
    pub children: Vec<StructureNode>,
    pub meta: Option<Arc<NodeMeta>>,
    pub ast_kinds: Vec<String>,
}

impl StructureNode {
    pub(crate) fn clone_without_children(&self) -> Self {
        Self {
            kind: self.kind,
            label: self.label.clone(),
            name: self.name.clone(),
            name_offset: self.name_offset,
            start_line: self.start_line,
            end_line: self.end_line,
            start_col: self.start_col,
            end_col: self.end_col,
            start_offset: self.start_offset,
            end_offset: self.end_offset,
            depth: self.depth,
            children: Vec::new(),
            meta: self.meta.clone(),
            ast_kinds: self.ast_kinds.clone(),
        }
    }

    fn fields_eq_without_children(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.label == other.label
            && self.name == other.name
            && self.name_offset == other.name_offset
            && self.start_line == other.start_line
            && self.end_line == other.end_line
            && self.start_col == other.start_col
            && self.end_col == other.end_col
            && self.start_offset == other.start_offset
            && self.end_offset == other.end_offset
            && self.depth == other.depth
            && self.children.len() == other.children.len()
            && self.meta == other.meta
            && self.ast_kinds == other.ast_kinds
    }
}

impl Clone for StructureNode {
    fn clone(&self) -> Self {
        enum Step<'a> {
            Enter(&'a StructureNode),
            Leave(usize),
        }

        let mut steps = vec![Step::Enter(self)];
        let mut built: Vec<StructureNode> = Vec::new();
        while let Some(step) = steps.pop() {
            match step {
                Step::Enter(node) => {
                    let mut copy = node.clone_without_children();
                    if !node.children.is_empty() {
                        copy.children.reserve(node.children.len());
                        steps.push(Step::Leave(node.children.len()));
                        for child in node.children.iter().rev() {
                            steps.push(Step::Enter(child));
                        }
                    }
                    built.push(copy);
                }
                Step::Leave(count) => {
                    let split = built.len() - count;
                    let children = built.split_off(split);
                    if let Some(parent) = built.last_mut() {
                        parent.children = children;
                    }
                }
            }
        }
        built.pop().expect("cloned root StructureNode")
    }
}

impl PartialEq for StructureNode {
    fn eq(&self, other: &Self) -> bool {
        let mut stack = vec![(self, other)];
        while let Some((a, b)) = stack.pop() {
            if !a.fields_eq_without_children(b) {
                return false;
            }
            for (ca, cb) in a.children.iter().zip(b.children.iter()) {
                stack.push((ca, cb));
            }
        }
        true
    }
}

impl Eq for StructureNode {}

impl Drop for StructureNode {
    fn drop(&mut self) {
        if self.children.is_empty() {
            return;
        }
        let mut stack: Vec<StructureNode> = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            if !node.children.is_empty() {
                stack.append(&mut node.children);
            }
        }
    }
}

/// A named declaration indexed for go-to-definition peeks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub name: String,
    pub kind: StructureKind,
    pub start_line: usize,
    pub end_line: usize,
    pub start_offset: usize,
    pub end_offset: usize,
}

/// Flatten a structure tree into its pre-order sequence without recursion.
pub fn flatten_structure(nodes: &[StructureNode]) -> Vec<StructureNode> {
    let mut out = Vec::new();
    let mut stack: Vec<&StructureNode> = nodes.iter().rev().collect();
    while let Some(node) = stack.pop() {
        out.push(node.clone_without_children());
        for child in node.children.iter().rev() {
            stack.push(child);
        }
    }
    out
}

/// Fully parsed document handed to the renderer and pager.
#[derive(Debug, Clone, Eq)]
pub struct Document {
    pub text: Arc<str>,
    pub lines: Vec<Line>,
    pub structure: Vec<StructureNode>,
    pub flat_structure: Vec<StructureNode>,
    pub definitions: HashMap<String, Vec<Definition>>,
}

impl PartialEq for Document {
    fn eq(&self, other: &Self) -> bool {
        (Arc::ptr_eq(&self.text, &other.text) || self.text == other.text)
            && self.lines == other.lines
            && self.structure == other.structure
            && self.flat_structure == other.flat_structure
            && self.definitions == other.definitions
    }
}

impl Document {
    pub fn plain(text: impl Into<Arc<str>>) -> Self {
        let text = text.into();
        let lines = text.split('\n').map(Line::plain).collect();
        Self {
            text,
            lines,
            structure: Vec::new(),
            flat_structure: Vec::new(),
            definitions: HashMap::new(),
        }
    }
}

/// Exact line-ending information carried by a transformed editable row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnding {
    None,
    Lf,
    Crlf,
}

impl LineEnding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineEndingProvenance {
    pub ending: LineEnding,
    pub body_carries_crlf_ending: bool,
}

/// A file for `git blame` to attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileBlameRequest {
    pub cwd: String,
    pub path: String,
    pub rev: Option<String>,
    pub contents: Option<Vec<u8>>,
    pub object: Option<String>,
}

/// Either a file request or a commit-header/message attribution request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlameRequest {
    File(FileBlameRequest),
    Commit { cwd: String, rev: String },
}

pub const BLAME_WIDTH: usize = 20;

pub fn blame_key(request: &BlameRequest) -> String {
    match request {
        BlameRequest::File(f) => format!(
            "{}\0{}\0{}\0{}",
            f.cwd,
            f.path,
            f.rev.as_deref().unwrap_or(""),
            f.object.as_deref().unwrap_or("")
        ),
        BlameRequest::Commit { cwd, rev } => format!("{cwd}\0\0{rev}\0"),
    }
}

/// Where one displayed line comes from, for the blame column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameTarget {
    pub request: BlameRequest,
    pub line: usize,
    pub text: Option<String>,
}

/// One line's git blame attribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameLine {
    pub commit: String,
    pub author: String,
    pub time: i64,
    pub text: String,
    pub url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_schema_field_chain_drops_on_512k_stack_and_distinct_fields_differ() {
        let a = SchemaField {
            name: "id".to_owned(),
            ty: "string".to_owned(),
            required: true,
            fields: Vec::new(),
        };
        let same_as_a = SchemaField {
            name: "id".to_owned(),
            ty: "string".to_owned(),
            required: true,
            fields: Vec::new(),
        };
        let b = SchemaField {
            name: "id".to_owned(),
            ty: "number".to_owned(),
            required: true,
            fields: Vec::new(),
        };
        assert_eq!(a, same_as_a);
        assert_ne!(a, b);

        let handle = std::thread::Builder::new()
            .name("schema-drop-512k".to_owned())
            .stack_size(512 * 1024)
            .spawn(|| {
                let mut chain = SchemaField {
                    name: "leaf".to_owned(),
                    ty: "string".to_owned(),
                    required: true,
                    fields: Vec::new(),
                };
                for level in 0..12_000usize {
                    chain = SchemaField {
                        name: format!("level_{level}"),
                        ty: "object".to_owned(),
                        required: level % 2 == 0,
                        fields: vec![chain],
                    };
                }
                assert_eq!(chain.name, "level_11999");
                drop(chain);
                12_000usize
            })
            .expect("spawn 512 KiB stack thread");

        assert_eq!(handle.join().expect("iterative SchemaField drop"), 12_000);
    }

    #[test]
    fn flatten_structure_preserves_preorder_depths_and_strips_children() {
        fn make(kind: StructureKind, label: &str, line: usize, depth: usize, children: Vec<StructureNode>) -> StructureNode {
            StructureNode {
                kind,
                label: label.to_owned(),
                name: Some(label.to_owned()),
                name_offset: Some(line * 10),
                start_line: line,
                end_line: line,
                start_col: 0,
                end_col: label.len(),
                start_offset: line * 10,
                end_offset: line * 10 + label.len(),
                depth,
                children,
                meta: None,
                ast_kinds: Vec::new(),
            }
        }

        let grandchild = make(StructureKind::Return, "ret", 2, 2, Vec::new());
        let child_a = make(StructureKind::Method, "m1", 1, 1, vec![grandchild]);
        let child_b = make(StructureKind::Method, "m2", 3, 1, Vec::new());
        let root_a = make(StructureKind::Class, "First", 0, 0, vec![child_a, child_b]);
        let root_b = make(StructureKind::Function, "second", 4, 0, Vec::new());

        let tree = vec![root_a, root_b];
        let flat = flatten_structure(&tree);
        let empty = flatten_structure(&[]);
        assert!(empty.is_empty());
        assert_ne!(flat, empty);

        let summary: Vec<(&str, usize, bool)> = flat
            .iter()
            .map(|n| (n.label.as_str(), n.depth, n.children.is_empty()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("First", 0, true),
                ("m1", 1, true),
                ("ret", 2, true),
                ("m2", 1, true),
                ("second", 0, true),
            ]
        );
        assert_eq!(flat[0], tree[0].clone_without_children());
        assert_ne!(flat[0], tree[0]);
        assert_eq!(flat[4], tree[1]);

        let shared_meta = Arc::new(NodeMeta::Import {
            names: vec!["x".to_owned()],
            module: "./m".to_owned(),
        });
        let mut with_meta = make(StructureKind::Import, "imp", 5, 0, Vec::new());
        with_meta.meta = Some(Arc::clone(&shared_meta));
        let flat_meta = flatten_structure(std::slice::from_ref(&with_meta));
        assert!(Arc::ptr_eq(
            flat_meta[0].meta.as_ref().expect("flattened meta"),
            &shared_meta
        ));
        assert_ne!(flat_meta[0], flat[4]);
    }

    #[test]
    fn span_and_line_sizes_and_accessor_round_trips() {
        assert!(std::mem::size_of::<Span>() <= 48);
        assert!(std::mem::size_of::<Line>() <= 64);

        let base = Span::simple(2, "run", TokenClass::Identifier);
        let mut span = base.clone();
        assert!(span.extra.is_none());
        assert_eq!(span.bracket_depth(), None);
        assert_eq!(span.exact_definition_name(), None);
        assert_eq!(span.exact_definition_display_name(), None);
        assert_eq!(span.href(), None);

        // Clearing unset optional fields keeps `extra` unallocated.
        span.set_exact_definition_name(None);
        span.set_exact_definition_display_name(None);
        span.set_href(None);
        assert!(span.extra.is_none());
        assert_eq!(span, base);

        let b0 = Span::bracket(2, "(", 0);
        assert_eq!(b0.bracket_depth(), Some(0));
        assert_ne!(b0, Span::simple(2, "(", TokenClass::Bracket));

        let deep = Span::bracket(0, "(", 70_000);
        assert_eq!(deep.bracket_depth(), Some(70_000));
        assert_ne!(deep.bracket_depth(), Some(usize::from(u16::MAX - 1)));
        assert_ne!(deep, b0);

        span.set_bracket_depth(Some(17));
        assert_eq!(span.bracket_depth(), Some(17));
        assert_ne!(span, base);
        let max_depth = usize::try_from(u32::MAX - 1).expect("u32 fits in usize");
        span.set_bracket_depth(Some(usize::from(u16::MAX)));
        assert_eq!(span.bracket_depth(), Some(usize::from(u16::MAX)));
        span.set_bracket_depth(Some(70_000));
        assert_eq!(span.bracket_depth(), Some(70_000));
        span.set_bracket_depth(Some(max_depth));
        assert_eq!(span.bracket_depth(), Some(max_depth));
        span.set_bracket_depth(None);
        assert_eq!(span.bracket_depth(), None);
        assert_eq!(span, base);

        assert!(!span.bold() && !span.italic() && !span.underline() && !span.strikethrough());
        span.set_bold(true);
        assert!(span.bold() && !span.italic() && !span.underline() && !span.strikethrough());
        span.set_italic(true);
        span.set_underline(true);
        span.set_strikethrough(true);
        assert!(span.bold() && span.italic() && span.underline() && span.strikethrough());
        assert_ne!(span, base);
        span.set_bold(false);
        span.set_italic(false);
        span.set_underline(false);
        span.set_strikethrough(false);
        assert!(!span.bold() && !span.italic() && !span.underline() && !span.strikethrough());
        assert_eq!(span, base);

        span.set_exact_definition_name(Some("target".to_owned()));
        assert!(span.extra.is_some());
        assert_eq!(span.exact_definition_name(), Some("target"));
        assert_eq!(span.exact_definition_display_name(), None);
        assert_eq!(span.href(), None);
        assert_ne!(span, base);

        span.set_exact_definition_display_name(Some("obj.target".to_owned()));
        span.set_href(Some("https://example.com".to_owned()));
        assert_eq!(span.exact_definition_name(), Some("target"));
        assert_eq!(span.exact_definition_display_name(), Some("obj.target"));
        assert_eq!(span.href(), Some("https://example.com"));

        span.set_exact_definition_name(None);
        assert!(span.extra.is_some());
        assert_eq!(span.exact_definition_name(), None);
        assert_eq!(span.exact_definition_display_name(), Some("obj.target"));
        span.set_exact_definition_display_name(None);
        assert!(span.extra.is_some());
        assert_eq!(span.href(), Some("https://example.com"));
        span.set_href(None);
        assert!(span.extra.is_none());
        assert_eq!(span, base);

        let plain_line = Line::plain("hello");
        let mut line = plain_line.clone();
        assert!(line.layout.is_none());
        assert!(!line.continues());
        assert_eq!(line.hang(), None);
        assert!(!line.preformatted());
        assert_eq!(line.table(), None);

        line.set_continues(false);
        line.set_hang(None);
        line.set_preformatted(false);
        line.set_table(None);
        assert!(line.layout.is_none());
        assert_eq!(line, plain_line);

        let sample_table = TableRow {
            cells: Some(vec![Line::plain("cell")]),
            align: vec![CellAlign::Right],
            header: true,
        };
        line.set_continues(true);
        assert!(line.layout.is_some());
        assert!(line.continues());
        assert_ne!(line, plain_line);

        line.set_hang(Some("  ".to_owned()));
        line.set_preformatted(true);
        line.set_table(Some(sample_table.clone()));
        assert_eq!(line.hang(), Some("  "));
        assert!(line.preformatted());
        assert_eq!(line.table(), Some(&sample_table));

        line.set_continues(false);
        line.set_hang(None);
        assert!(line.layout.is_some());
        assert!(line.preformatted());
        line.set_preformatted(false);
        assert!(line.layout.is_some());
        assert_eq!(line.table(), Some(&sample_table));
        line.set_table(None);
        assert!(line.layout.is_none());
        assert_eq!(line, plain_line);
    }

    #[test]
    #[should_panic(expected = "bracket depth exceeds u32")]
    fn set_bracket_depth_panics_on_sentinel_overflow() {
        let mut span = Span::simple(0, "(", TokenClass::Bracket);
        span.set_bracket_depth(Some(usize::try_from(u32::MAX).expect("u32 fits in usize")));
    }

    #[test]
    fn document_plain_and_shared_arc_equality() {
        let shared: Arc<str> = Arc::from("alpha\nbeta");
        let from_arc = Document::plain(Arc::clone(&shared));
        let from_str = Document::plain("alpha\nbeta");
        let from_string = Document::plain(String::from("alpha\nbeta"));
        let different_text = Document::plain("alpha\ngamma");

        assert!(Arc::ptr_eq(&from_arc.text, &shared));
        assert!(!Arc::ptr_eq(&from_arc.text, &from_str.text));
        assert_eq!(&*from_arc.text, "alpha\nbeta");
        assert_eq!(from_arc, from_arc.clone());
        assert_eq!(from_arc, from_str);
        assert_eq!(from_str, from_string);
        assert_ne!(from_arc, different_text);

        let mut different_lines = from_arc.clone();
        different_lines.lines[0] = Line::single_span("alpha", TokenClass::Keyword);
        assert!(Arc::ptr_eq(&from_arc.text, &different_lines.text));
        assert_ne!(from_arc, different_lines);
    }
}
