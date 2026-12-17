use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    StructureEntry, SyntaxNode, TreeSitterGrammar, all_children, collapse_whitespace,
    create_highlighter, descendants_of_type, highlight_lines, named_children, node_text,
    parse_document,
};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r###"
[(line_comment (doc_comment)) (block_comment (doc_comment))] @docComment
[(inner_doc_comment_marker) (outer_doc_comment_marker)] @docComment
[(shebang) (line_comment) (block_comment)] @comment

[(string_literal) (raw_string_literal) (char_literal)] @string
[(integer_literal) (float_literal)] @number (boolean_literal) @boolean

; Declared names are matched by the keyword before them, which also finds the
; name of an item the parser could not finish.
(["fn" "macro_rules!"] . (identifier) @functionName)
(["enum" "mod" "struct" "trait" "type" "union"] .
  [(identifier) (type_identifier)] @interfaceName)
(enum_variant name: (identifier) @propertyName)

(_ function: [(identifier) @callName (scoped_identifier name: (identifier) @callName)
  (field_expression field: (field_identifier) @callName)])
(macro_invocation
  macro: [(identifier) @callName (scoped_identifier name: (identifier) @callName)]
  "!" @callName)
(attribute . [(identifier) @callName (scoped_identifier name: (identifier) @callName)])
(tuple_struct_pattern
  type: [(identifier) @callName (scoped_identifier name: (identifier) @callName)])

(parameter pattern: [(identifier) @parameter (_ (identifier) @parameter)])
(closure_parameters [(identifier) @parameter (_ (identifier) @parameter)])
(metavariable) @parameter

[(const_item name: (identifier) @binding) (static_item name: (identifier) @binding)]
; A capitalized name in a pattern is a constant or a variant, not a binding.
([
  (_ pattern: (identifier) @binding) (reference_pattern (identifier) @binding)
  (match_pattern . (identifier) @binding) (mut_pattern (identifier) @binding)
  (ref_pattern (identifier) @binding) (tuple_pattern (identifier) @binding)
  (slice_pattern (identifier) @binding) (captured_pattern (identifier) @binding)
  (tuple_struct_pattern (identifier) @binding) (or_pattern (identifier) @binding)
  (field_pattern (shorthand_field_identifier) @binding)
] (#match? @binding "^[^A-Z]"))

[(field_identifier) (shorthand_field_identifier)] @propertyName
(label) @propertyName (label (identifier) @propertyName)
(lifetime) @typeName (lifetime (identifier) @typeName)
(type_identifier) @typeName
((_ path: [(identifier) @typeName (scoped_identifier name: (identifier) @typeName)])
  (#match? @typeName "^[A-Z]"))
[(primitive_type) (never_type) (fragment_specifier)] @typeKeyword
(abstract_type "impl" @typeKeyword) (dynamic_type "dyn" @typeKeyword)

(impl_item "for" @keyword) (for_lifetimes "for" @keyword)
(higher_ranked_trait_bound "for" @keyword)
(visibility_modifier "in" @keyword) (pointer_type "const" @keyword)
[
  "const" "enum" "extern" "fn" "impl" "let" "macro_rules!" "mod" "static"
  "struct" "trait" "type" "union" "use"
] @storageKeyword
[
  "break" "continue" "else" "for" "if" "in" "loop" "match" "return" "try"
  "while" "yield"
] @controlKeyword
[
  "as" "async" "await" "default" "dyn" "gen" "move" "pub" "raw" "ref" "unsafe"
  "where" "_" (crate) (mutable_specifier) (self) (super)
] @keyword

(type_arguments ["<" ">"] @punctuation) (type_parameters ["<" ">"] @punctuation)
(bracketed_type ["<" ">"] @punctuation) (for_lifetimes ["<" ">"] @punctuation)
(closure_parameters "|" @punctuation)
[
  "!" "!=" "#" "$" "%" "%=" "&" "&&" "&=" "*" "*=" "+" "+=" "-" "-=" "->"
  ".." "..." "..=" "/" "/=" "<" "<<" "<<=" "<=" "=" "==" "=>" ">" ">=" ">>"
  ">>=" "?" "@" "^" "^=" "|" "|=" "||"
] @operator

["(" ")" "[" "]" "{" "}"] @bracket
["," ":" "::" ";" "."] @punctuation

(identifier) @identifier
"###;

static STRUCTURE_PARENTS: &[&str] = &[
    "source_file",
    "declaration_list",
    "mod_item",
    "impl_item",
    "trait_item",
    "foreign_mod_item",
    "struct_item",
    "union_item",
    "enum_item",
    "enum_variant_list",
    "enum_variant",
    "field_declaration_list",
    "function_item",
    "block",
    "expression_statement",
    "unsafe_block",
    "ERROR",
];

fn ts_language() -> tree_sitter::Language {
    tree_sitter_rust::LANGUAGE.into()
}

fn named_item(kind: &str) -> Option<(StructureKind, &'static str)> {
    Some(match kind {
        "function_item" | "function_signature_item" => (StructureKind::Function, "fn"),
        "struct_item" => (StructureKind::Class, "struct"),
        "enum_item" => (StructureKind::Class, "enum"),
        "union_item" => (StructureKind::Class, "union"),
        "trait_item" => (StructureKind::Interface, "trait"),
        "type_item" | "associated_type" => (StructureKind::TypeAlias, "type"),
        "mod_item" => (StructureKind::Object, "mod"),
        "macro_definition" => (StructureKind::Function, "macro_rules!"),
        "const_item" => (StructureKind::Variable, "const"),
        "static_item" => (StructureKind::Variable, "static"),
        "enum_variant" | "field_declaration" => (StructureKind::Variable, ""),
        _ => return None,
    })
}

fn named_entry<'tree>(
    kind: StructureKind,
    keyword: &str,
    name: Option<SyntaxNode<'tree>>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let name = name?;
    let text = node_text(name, source);
    if text.is_empty() || text == "_" {
        return None;
    }
    let label = if keyword.is_empty() {
        text.to_owned()
    } else {
        format!("{keyword} {text}")
    };
    Some(StructureEntry {
        kind,
        label,
        name: Some(text.to_owned()),
        name_offset: Some(name.start_byte()),
        extent: None,
    })
}

fn impl_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> StructureEntry<'tree> {
    let trait_node = node.child_by_field_name("trait");
    let type_node = node.child_by_field_name("type");
    let not = if all_children(node).iter().any(|c| c.kind() == "!") {
        "!"
    } else {
        ""
    };
    let mut parts = vec!["impl".to_owned()];
    if let Some(tr) = trait_node {
        parts.push(format!("{not}{} for", node_text(tr, source)));
    }
    if let Some(ty) = type_node {
        let ty_text = node_text(ty, source);
        if !ty_text.is_empty() {
            parts.push(ty_text.to_owned());
        }
    }
    let label = collapse_whitespace(&parts.join(" "));

    let parameters: Vec<&str> = node
        .child_by_field_name("type_parameters")
        .map(|tp| {
            named_children(tp)
                .into_iter()
                .filter_map(|p| p.child_by_field_name("name").map(|n| node_text(n, source)))
                .collect()
        })
        .unwrap_or_default();

    let name_node = type_node.and_then(|ty| {
        descendants_of_type(ty, &["type_identifier"], None)
            .into_iter()
            .find(|part| !parameters.contains(&node_text(*part, source)))
    });

    if let Some(base) = named_entry(StructureKind::Class, "", name_node, source) {
        StructureEntry { label, ..base }
    } else {
        StructureEntry {
            kind: StructureKind::Class,
            label,
            name: None,
            name_offset: None,
            extent: None,
        }
    }
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    if node.kind() == "impl_item" {
        return Some(impl_entry(node, source));
    }
    let (kind, keyword) = named_item(node.kind())?;
    let owner = node
        .parent()
        .and_then(|p| p.parent())
        .map(|gp| gp.kind())
        .unwrap_or("");
    let is_method = keyword == "fn" && matches!(owner, "impl_item" | "trait_item");
    named_entry(
        if is_method {
            StructureKind::Method
        } else {
            kind
        },
        keyword,
        node.child_by_field_name("name"),
        source,
    )
}

pub static RUST_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "rust",
    ts_language,
    HIGHLIGHT_QUERY,
    Some(STRUCTURE_PARENTS),
    structure_entry,
    None,
    None,
    None,
    None,
);

static RUST_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".rs"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["rs"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

pub struct RustLanguage;

impl Language for RustLanguage {
    fn id(&self) -> &str {
        "rust"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &RUST_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn doc_comments_are_code(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(&RUST_GRAMMAR, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&RUST_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&RUST_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn rust_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(RustLanguage)).clone()
}
