use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    StructureEntry, SyntaxNode, TreeSitterGrammar, create_highlighter, highlight_lines,
    named_children, node_text, parse_document,
};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r#"
; A directive to the Go toolchain, such as a `//go:build` constraint, as
; `go/ast` recognizes one.
((comment) @keyword
  (#match? @keyword "^//(line |extern |export |[a-z0-9]+:[a-z0-9])"))
; The comments between `import "C"` and the declaration before it, which
; include the preamble that cgo compiles as C.
((comment)+ @keyword . (import_declaration
  (import_spec path: (interpreted_string_literal) @string))
  (#eq? @string "\"C\""))
(comment) @comment

[(interpreted_string_literal) (raw_string_literal) (rune_literal)] @string

[(int_literal) (float_literal) (imaginary_literal)] @number
[(true) (false)] @boolean
[(nil) (iota)] @keyword

(package_clause (package_identifier) @interfaceName)
(type_spec name: (type_identifier) @interfaceName)
(type_alias name: (type_identifier) @interfaceName)
(type_parameter_declaration name: (identifier) @typeName)
; A type switch's case reads `nil` as a type.
((type_identifier) @keyword (#eq? @keyword "nil"))
(type_identifier) @typeName
(function_declaration name: (identifier) @functionName)
(method_declaration name: (field_identifier) @functionName)
(method_elem name: (field_identifier) @functionName)
(call_expression function: (identifier) @callName)
(call_expression
  function: (selector_expression field: (field_identifier) @callName))
(field_identifier) @propertyName
(parameter_declaration name: (identifier) @parameter)
(variadic_parameter_declaration name: (identifier) @parameter)
; The grammar gives the comma between two names the name field as well.
(const_spec (identifier) @binding)
(var_spec (identifier) @binding)
(short_var_declaration left: (expression_list (identifier) @binding))
(range_clause left: (expression_list (identifier) @binding) ":=")
(receive_statement left: (expression_list (identifier) @binding) ":=")
(type_switch_statement alias: (expression_list (identifier) @binding))
(import_spec name: (_) @binding)
(label_name) @identifier

(type_switch_statement "type" @keyword)
["const" "func" "interface" "struct" "type" "var"] @storageKeyword
["chan" "map"] @typeKeyword
[
  "break" "case" "continue" "default" "defer" "else" "fallthrough" "for" "go"
  "goto" "if" "range" "return" "select" "switch"
] @controlKeyword
["import" "package"] @keyword

[
  "-" "--" "-=" ":=" "!" "!=" "..." "*" "*=" "/" "/=" "&" "&&" "&=" "&^" "&^="
  "%" "%=" "^" "^=" "+" "++" "+=" "<-" "<" "<<" "<<=" "<=" "=" "==" ">" ">="
  ">>" ">>=" "|" "|=" "||" "~"
] @operator

["(" ")" "[" "]" "{" "}"] @bracket
["," ";" "." ":"] @punctuation

[(identifier) (package_identifier)] @identifier
"#;

static STRUCTURE_PARENTS: &[&str] = &[
    "source_file",
    "type_declaration",
    "type_spec",
    "type_alias",
    "struct_type",
    "field_declaration_list",
    "interface_type",
    "const_declaration",
    "var_declaration",
    "var_spec_list",
    "ERROR",
];

fn ts_language() -> tree_sitter::Language {
    tree_sitter_go::LANGUAGE.into()
}

fn named<'tree>(
    kind: StructureKind,
    keyword: &str,
    name: Option<SyntaxNode<'tree>>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let name = name?;
    let text = node_text(name, source);
    if text.is_empty() {
        return None;
    }
    Some(StructureEntry {
        kind,
        label: format!("{keyword} {text}"),
        name: Some(text.to_owned()),
        name_offset: Some(name.start_byte()),
        extent: None,
    })
}

fn spec_entry<'tree>(spec: SyntaxNode<'tree>, keyword: &str, source: &str) -> StructureEntry<'tree> {
    let mut cursor = spec.walk();
    let names: Vec<SyntaxNode<'tree>> = spec
        .children_by_field_name("name", &mut cursor)
        .filter(|n| n.is_named())
        .collect();
    let declared = names.iter().copied().find(|n| node_text(*n, source) != "_");
    let tag = spec.child_by_field_name("tag");
    let label = if !names.is_empty() {
        let joined: Vec<&str> = names.iter().map(|n| node_text(*n, source)).collect();
        format!("{keyword}{}", joined.join(", "))
    } else {
        let end = tag.map_or(spec.end_byte(), |t| t.start_byte());
        source[spec.start_byte()..end.max(spec.start_byte())]
            .trim()
            .to_owned()
    };
    match declared {
        None => StructureEntry {
            kind: StructureKind::Variable,
            label,
            name: None,
            name_offset: None,
            extent: None,
        },
        Some(decl) => StructureEntry {
            kind: StructureKind::Variable,
            label,
            name: Some(node_text(decl, source).to_owned()),
            name_offset: Some(decl.start_byte()),
            extent: None,
        },
    }
}

fn type_kind(spec: SyntaxNode<'_>) -> StructureKind {
    match spec.child_by_field_name("type").map(|t| t.kind()) {
        Some("struct_type") => StructureKind::Class,
        Some("interface_type") => StructureKind::Interface,
        _ => StructureKind::TypeAlias,
    }
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    match node.kind() {
        "package_clause" => named(
            StructureKind::Object,
            "package",
            named_children(node)
                .into_iter()
                .find(|part| part.kind() == "package_identifier"),
            source,
        ),
        "type_spec" | "type_alias" => {
            named(type_kind(node), "type", node.child_by_field_name("name"), source)
        }
        "function_declaration" => named(
            StructureKind::Function,
            "func",
            node.child_by_field_name("name"),
            source,
        ),
        "method_declaration" => {
            let receiver = node
                .child_by_field_name("receiver")
                .and_then(|r| {
                    named_children(r)
                        .into_iter()
                        .find(|part| part.kind() == "parameter_declaration")
                })
                .and_then(|p| p.child_by_field_name("type"))
                .map(|t| node_text(t, source))
                .unwrap_or("");
            named(
                StructureKind::Method,
                &format!("func ({receiver})"),
                node.child_by_field_name("name"),
                source,
            )
        }
        "method_elem" => named(
            StructureKind::Method,
            "func",
            node.child_by_field_name("name"),
            source,
        ),
        "field_declaration" => Some(spec_entry(node, "", source)),
        "const_spec" => Some(spec_entry(node, "const ", source)),
        "var_spec" => Some(spec_entry(node, "var ", source)),
        _ => None,
    }
}

pub static GO_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "go",
    ts_language,
    HIGHLIGHT_QUERY,
    Some(STRUCTURE_PARENTS),
    structure_entry,
    None,
    None,
    None,
    None,
);

static GO_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".go"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["golang"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

pub struct GoLanguage;

impl Language for GoLanguage {
    fn id(&self) -> &str {
        "go"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &GO_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(&GO_GRAMMAR, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&GO_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&GO_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn go_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(GoLanguage)).clone()
}
