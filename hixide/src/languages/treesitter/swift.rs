use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    StructureEntry, SyntaxNode, TreeSitterGrammar, create_highlighter, descendants_of_type,
    highlight_lines, named_children, node_text, parse_document,
};
use crate::languages::{
    Highlighter, HunkStructureContext, InterpreterRule, Language, LanguageMetadata, WordMatcher,
};
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r###"
(shebang_line) @comment
(shebang_line ["#" "!"] @comment)
((comment) @docComment (#match? @docComment "^///([^/]|$)"))
((multiline_comment) @docComment (#match? @docComment "^/[*][*][^*/]"))
[(comment) (multiline_comment)] @comment

[(line_string_literal) (multi_line_string_literal) (raw_string_literal)] @string
(str_escaped_char) @string
(line_string_literal ["\\(" ")"] @punctuation)
(multi_line_string_literal ["\\(" ")"] @punctuation)
(raw_str_interpolation [(raw_str_interpolation_start) ")"] @punctuation)
(regex_literal) @regex
(regex_literal "#" @regex)

[
  (integer_literal) (hex_literal) (oct_literal) (bin_literal) (real_literal)
] @number
(boolean_literal) @boolean
[
  (nil_literal) (self_expression) (super_expression) (special_literal)
  (wildcard_pattern)
] @keyword

; The grammar reads these two statements as bare names.
((simple_identifier) @controlKeyword
  (#any-of? @controlKeyword "defer" "fallthrough"))

; Declared names and callees are matched by the token beside them.
("func" . (simple_identifier) @functionName)
(
  ["actor" "class" "enum" "extension" "protocol" "struct" "typealias"]
  .
  [(type_identifier) (user_type)] @interfaceName
)
(attribute (user_type (type_identifier) @callName))
[
  "arch" "available" "canImport" "colorLiteral" "compiler" "fileLiteral"
  "imageLiteral" "keyPath" "os" "selector" "swift" "targetEnvironment"
  "unavailable"
] @callName
([
  (simple_identifier) @callName
  (prefix_expression (simple_identifier) @callName)
  (navigation_expression (navigation_suffix (simple_identifier) @callName))
] . (call_suffix))
(navigation_suffix suffix: (simple_identifier) @propertyName)
(value_argument_label (simple_identifier) @propertyName)
(statement_label) @propertyName
(parameter external_name: (simple_identifier) @propertyName)
(parameter name: (simple_identifier) @parameter)
(lambda_parameter (simple_identifier) @parameter)
(_ bound_identifier: (simple_identifier) @binding)
(type_identifier) @typeName
["some" "any"] @typeKeyword

["@" "#"] @operator
(type_parameters ["<" ">"] @punctuation)
(type_arguments ["<" ">"] @punctuation)
[
  "!" "!=" "!==" "%" "%=" "&" "&&" "*" "*=" "+" "++" "+=" "-" "--" "-=" "->"
  "..." "..<" "/" "/=" "<" "<<" "<=" "=" "==" "===" ">" ">=" ">>" "?" "??" "^"
  "|" "||" "~" (bang) (custom_operator)
] @operator

(enum_entry "case" @storageKeyword)
[
  "actor" "associatedtype" "class" "deinit" "enum" "extension" "func"
  "import" "init" "let" "macro" "operator" "precedencegroup" "protocol"
  "struct" "subscript" "typealias" "var"
] @storageKeyword
[
  "break" "case" "continue" "do" "for" "guard" "if" "repeat" "return" "switch" "while"
  "yield" (else) (default_keyword) (throw_keyword) (catch_keyword)
] @controlKeyword
[
  "as" "async" "await" "didSet" "in" "indirect" "infix" "is" "postfix"
  "prefix" "try" "willSet" (as_operator) (throws) (where_keyword)
  (getter_specifier) (setter_specifier) (modify_specifier)
  (visibility_modifier) (member_modifier) (function_modifier)
  (property_modifier) (parameter_modifier) (inheritance_modifier)
  (mutation_modifier) (ownership_modifier) (property_behavior_modifier)
  "#if" "#elseif" "#else" "#endif" (diagnostic)
] @keyword

["(" ")" "[" "]" "{" "}"] @bracket
["," ":" ";" "."] @punctuation

(simple_identifier) @identifier
"###;

fn ts_language() -> tree_sitter::Language {
    tree_sitter_swift::LANGUAGE.into()
}

fn is_type_body(kind: &str) -> bool {
    matches!(kind, "class_body" | "enum_class_body" | "protocol_body")
}

fn named_entry<'tree>(
    kind: StructureKind,
    keyword: &str,
    declared: Option<SyntaxNode<'tree>>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let declared = declared?;
    let name = if declared.kind() == "user_type" {
        named_children(declared)
            .into_iter()
            .rfind(|part| part.kind() == "type_identifier")?
    } else {
        declared
    };
    let name_str = node_text(name, source);
    if name_str.is_empty() {
        return None;
    }
    Some(StructureEntry {
        kind,
        label: format!("{keyword} {}", node_text(declared, source)),
        name: Some(name_str.to_owned()),
        name_offset: Some(name.start_byte()),
        extent: None,
    })
}

fn property_entry<'tree>(
    node: SyntaxNode<'tree>,
    in_type: bool,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    if !in_type && node.parent().map(|p| p.kind()) != Some("source_file") {
        return None;
    }
    let pattern = node.child_by_field_name("name")?;
    let binding = named_children(node)
        .into_iter()
        .chain(named_children(pattern))
        .find(|child| child.kind() == "value_binding_pattern")?;
    let name = descendants_of_type(pattern, &["simple_identifier"], None)
        .into_iter()
        .next();
    named_entry(StructureKind::Variable, node_text(binding, source), name, source)
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    let in_type = node.parent().is_some_and(|p| is_type_body(p.kind()));
    match node.kind() {
        "class_declaration" => {
            let decl_kind = node.child_by_field_name("declaration_kind")?;
            named_entry(
                StructureKind::Class,
                node_text(decl_kind, source),
                node.child_by_field_name("name"),
                source,
            )
        }
        "protocol_declaration" => named_entry(
            StructureKind::Interface,
            "protocol",
            node.child_by_field_name("name"),
            source,
        ),
        "typealias_declaration" => named_entry(
            StructureKind::TypeAlias,
            "typealias",
            node.child_by_field_name("name"),
            source,
        ),
        "function_declaration" | "protocol_function_declaration" => named_entry(
            if in_type {
                StructureKind::Method
            } else {
                StructureKind::Function
            },
            "func",
            node.child_by_field_name("name"),
            source,
        ),
        "init_declaration" | "deinit_declaration" | "subscript_declaration" => {
            Some(StructureEntry {
                kind: StructureKind::Method,
                label: node
                    .kind()
                    .strip_suffix("_declaration")
                    .unwrap_or(node.kind())
                    .to_owned(),
                name: None,
                name_offset: None,
                extent: None,
            })
        }
        "property_declaration" | "protocol_property_declaration" => {
            property_entry(node, in_type, source)
        }
        _ => None,
    }
}

pub static SWIFT_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "swift",
    ts_language,
    HIGHLIGHT_QUERY,
    None,
    structure_entry,
    None,
    None,
    None,
    None,
);

static SWIFT_INTERPRETERS: &[InterpreterRule] = &[
    InterpreterRule(&[WordMatcher::Exact("swift")]),
    InterpreterRule(&[WordMatcher::Exact("xcrun"), WordMatcher::Exact("swift")]),
];

static SWIFT_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".swift", ".swiftinterface"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &[],
    interpreters: SWIFT_INTERPRETERS,
    signatures: &[],
    shared_extensions: &[],
};

pub struct SwiftLanguage;

impl Language for SwiftLanguage {
    fn id(&self) -> &str {
        "swift"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &SWIFT_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(&SWIFT_GRAMMAR, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&SWIFT_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&SWIFT_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn swift_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(SwiftLanguage)).clone()
}
