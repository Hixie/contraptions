use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    StructureEntry, SyntaxNode, TreeSitterGrammar, collapse_whitespace, create_highlighter,
    descendants_of_type, highlight_lines, named_children, node_text, parse_document,
};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r###"
; CSS has no line comments. The grammar reads `//` and the rest of its line as
; one, which a browser does not, so that text is left uncolored.
(comment) @comment

(string_value) @string
(attribute_selector (plain_value) @string)
((call_expression
  (function_name) @callName
  (arguments (plain_value) @string))
  (#match? @callName "^[uU][rR][lL]$"))
[(integer_value) (float_value) (color_value)] @number

; The grammar reads `14px/1.5` in a `font` shorthand as the number `14` and
; then the value `px/1.5`, so a value that follows a number and starts with a
; unit and a slash is colored as the size it continues.
(_ [(integer_value) (float_value)] . ((plain_value) @number
  (#match? @number "^[a-zA-Z%]+/")))

; A custom property's name where a value refers to it, as in `var(--gap)`, or
; where `@property` registers it.
([(plain_value) (keyword_query)] @identifier (#match? @identifier "^--"))

; The name an at-rule such as `@layer` or `@container` declares.
(at_rule (keyword_query) @interfaceName)

; A keyword value, such as `none` or `flex`, is a constant, as the literals
; beside it are.
[(plain_value) (keyword_query)] @boolean

(pseudo_class_selector ":" @keyword (class_name) @keyword)
(pseudo_element_selector "::" @keyword (tag_name) @keyword)
(tag_name) @typeName
(class_selector "." @interfaceName)
(id_selector "#" @interfaceName)
(class_selector (class_name) @interfaceName)
[(id_name) (keyframes_name) (namespace_name)] @interfaceName
[(nesting_selector) (universal_selector)] @operator
[(attribute_name) (property_name) (feature_name)] @propertyName
(function_name) @callName

[
  "@media" "@import" "@charset" "@namespace" "@supports" "@keyframes" "@scope"
  (at_keyword) (important) (important_value) (from) (to)
] @keyword
; These words are keywords only where the grammar reads them in a query or a
; selector. That leaves them uncolored inside most longer words it cannot parse,
; such as the `or` in `! important`.
(binary_query ["and" "or"] @keyword)
(unary_query ["not" "only"] @keyword)
(selector_query "selector" @keyword)
(arguments "of" @keyword)
(scope_statement "to" @keyword)

[
  ">" "~" "+" "-" "*" "/" "|" "=" "~=" "^=" "|=" "*=" "$="
] @operator

["(" ")" "[" "]" "{" "}"] @bracket
["," ";" ":"] @punctuation
"###;

static STRUCTURE_PARENTS: &[&str] = &[
    "stylesheet",
    "block",
    "rule_set",
    "at_rule",
    "keyframes_statement",
    "keyframe_block_list",
    "keyframe_block",
    "ERROR",
    "media_statement",
    "supports_statement",
    "scope_statement",
];

fn ts_language() -> tree_sitter::Language {
    tree_sitter_css::LANGUAGE.into()
}

fn is_condition(kind: &str) -> bool {
    matches!(
        kind,
        "media_statement" | "supports_statement" | "scope_statement"
    )
}

fn label(node: SyntaxNode<'_>, end: usize, source: &str) -> String {
    let slice_end = end.min(node.end_byte()).max(node.start_byte());
    let slice = &source[node.start_byte()..slice_end];
    if !slice.contains("/*") {
        return collapse_whitespace(slice);
    }
    let mut raw = String::new();
    let mut from = 0usize;
    for comment in descendants_of_type(node, &["comment"], None) {
        let start = comment.start_byte().saturating_sub(node.start_byte());
        if start >= slice.len() {
            break;
        }
        if start > from {
            raw.push_str(&slice[from..start]);
        }
        raw.push(' ');
        from = comment
            .end_byte()
            .saturating_sub(node.start_byte())
            .min(slice.len());
    }
    raw.push_str(&slice[from..]);
    collapse_whitespace(&raw)
}

fn prelude(node: SyntaxNode<'_>, source: &str) -> String {
    let block = named_children(node)
        .into_iter()
        .find(|child| matches!(child.kind(), "block" | "keyframe_block_list"));
    let end = block.map_or(node.end_byte(), |b| b.start_byte());
    let rendered = label(node, end, source);
    if let Some(stripped) = rendered.strip_suffix(" ;") {
        stripped.to_owned()
    } else if let Some(stripped) = rendered.strip_suffix(';') {
        stripped.to_owned()
    } else {
        rendered
    }
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    match node.kind() {
        "rule_set" => {
            let first = node.named_child(0)?;
            let selectors = label(first, first.end_byte(), source);
            if selectors.is_empty() {
                None
            } else {
                Some(StructureEntry {
                    kind: StructureKind::Object,
                    label: selectors,
                    name: None,
                    name_offset: None,
                    extent: None,
                })
            }
        }
        "declaration" => {
            let property = node.named_child(0)?;
            let prop_text = node_text(property, source);
            if !prop_text.starts_with("--") {
                return None;
            }
            Some(StructureEntry {
                kind: StructureKind::Variable,
                label: prop_text.to_owned(),
                name: Some(prop_text.to_owned()),
                name_offset: Some(property.start_byte()),
                extent: None,
            })
        }
        "import_statement" | "namespace_statement" => Some(StructureEntry {
            kind: StructureKind::Import,
            label: prelude(node, source),
            name: None,
            name_offset: None,
            extent: None,
        }),
        "keyframes_statement" | "at_rule" => {
            let children = named_children(node);
            let keyword = *children.first()?;
            let name = children.get(1).copied();
            let at = node_text(keyword, source).to_ascii_lowercase();
            if at == "@property"
                && let Some(n) = name
                && node_text(n, source).starts_with("--")
            {
                let name_str = node_text(n, source).to_owned();
                Some(StructureEntry {
                    kind: StructureKind::Variable,
                    label: prelude(node, source),
                    name: Some(name_str),
                    name_offset: Some(n.start_byte()),
                    extent: None,
                })
            } else {
                Some(StructureEntry {
                    kind: if at == "@container" {
                        StructureKind::Control
                    } else {
                        StructureKind::Object
                    },
                    label: prelude(node, source),
                    name: None,
                    name_offset: None,
                    extent: None,
                })
            }
        }
        kind if is_condition(kind) => Some(StructureEntry {
            kind: StructureKind::Control,
            label: prelude(node, source),
            name: None,
            name_offset: None,
            extent: None,
        }),
        _ => None,
    }
}

pub static CSS_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "css",
    ts_language,
    HIGHLIGHT_QUERY,
    Some(STRUCTURE_PARENTS),
    structure_entry,
    None,
    None,
    None,
    None,
);

static CSS_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".css"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

pub struct CssLanguage;

impl Language for CssLanguage {
    fn id(&self) -> &str {
        "css"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &CSS_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(&CSS_GRAMMAR, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&CSS_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&CSS_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn css_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(CssLanguage)).clone()
}
