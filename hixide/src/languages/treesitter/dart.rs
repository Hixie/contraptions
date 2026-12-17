use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    StructureEntry, SyntaxNode, TreeSitterGrammar, all_children, collapse_whitespace,
    create_highlighter, descendants_of_type, highlight_lines, named_children, node_text,
    parse_document,
};
use crate::languages::{
    Highlighter, HunkStructureContext, InterpreterRule, Language, LanguageMetadata, WordMatcher,
};
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r#"
(script_tag) @comment
(documentation_comment) @docComment
(comment) @comment

(string_literal) @string
(escape_sequence) @string
(template_substitution ["$" "{" "}"] @punctuation)
(template_substitution (identifier_dollar_escaped) @identifier)

[
  (decimal_integer_literal)
  (hex_integer_literal)
  (decimal_floating_point_literal)
] @number
[(true) (false)] @boolean
(null_literal) @keyword
(symbol_literal) @propertyName

(class_definition name: (identifier) @interfaceName)
(mixin_application_class (identifier) @interfaceName)
(mixin_declaration (identifier) @interfaceName)
(enum_declaration name: (identifier) @interfaceName)
(extension_declaration name: (identifier) @interfaceName)
(extension_type_declaration name: (identifier) @interfaceName)
(type_alias "typedef" . (type_identifier) @interfaceName)
(type_alias (type_identifier) @interfaceName . [(type_parameters) (formal_parameter_list)])

(function_signature name: (identifier) @functionName)
(getter_signature name: (identifier) @functionName)
(setter_signature name: (identifier) @functionName)
(constructor_signature name: (identifier) @functionName)
(constant_constructor_signature (identifier) @functionName)
(factory_constructor_signature (identifier) @functionName)
(redirecting_factory_constructor_signature (identifier) @functionName)

(annotation
  "@" @operator
  name: [
    (identifier) @callName
    (scoped_identifier name: (identifier) @callName)
  ])

(method_invocation function: (identifier) @callName)
(method_invocation
  function: (unconditional_assignable_selector (identifier) @callName .))
(method_invocation
  function: (conditional_assignable_selector (identifier) @callName .))
(method_invocation
  function: (cascade_selector (identifier) @callName))
((identifier) @callName . (selector . (argument_part)))
(new_expression (type_identifier) @callName)
(const_object_expression (type_identifier) @callName)
(constructor_invocation (type_identifier) @callName)
(constructor_invocation (identifier) @callName)

(formal_parameter (identifier) @parameter)
(constructor_param (identifier) @parameter)
(super_formal_parameter (identifier) @parameter)
(catch_parameters (identifier) @parameter)
(representation_declaration name: (identifier) @parameter)
(named_argument (label (identifier) @propertyName))

(initialized_variable_definition name: (identifier) @binding)
(initialized_identifier (identifier) @binding)
(static_final_declaration (identifier) @binding)
(variable_pattern (identifier) @binding)
(enum_constant name: (identifier) @binding)
(identifier_list (identifier) @binding)

(unconditional_assignable_selector (identifier) @propertyName)
(conditional_assignable_selector (identifier) @propertyName)
(cascade_selector (identifier) @propertyName)
(field_initializer (identifier) @propertyName)
(dot_shorthand (identifier) @propertyName)
(label (identifier) @propertyName)

[(void_type) (inferred_type)] @typeKeyword
((type_identifier) @typeKeyword
  (#any-of? @typeKeyword "int" "double" "num" "bool" "dynamic" "Never"))
(type_identifier) @typeName
"Function" @typeKeyword

[
  "class" "enum" "extension" "factory" "import" "export" "library" "operator"
  "part" "typedef" (part_of_builtin) (mixin) (const_builtin) (final_builtin)
] @storageKeyword

[
  "await" "catch" "continue" "default" "do" "else" "finally" "for" "if"
  "return" "switch" "throw" "try" "when" "while" "yield"
  (assert_builtin) (break_builtin) (case_builtin) (rethrow_builtin)
] @controlKeyword

[
  "as" "async" "async*" "covariant" "deferred" "extends" "external" "get"
  "hide" "implements" "in" "is" "late" "native" "new" "on" "required" "set"
  "show" "static" "sync*" "with" (abstract) (base) (interface) (sealed)
  (this) (super) (as_operator) (is_operator)
] @keyword

(type_arguments ["<" ">"] @punctuation)
(type_parameters ["<" ">"] @punctuation)
(nullable_type) @punctuation
(assignable_operator) @punctuation

[
  (assignment_operator)
  (equality_operator)
  (relational_operator)
  (shift_operator)
  (additive_operator)
  (multiplicative_operator)
  (bitwise_operator)
  (logical_and_operator)
  (logical_or_operator)
  (increment_operator)
  (prefix_operator)
  (null_assertion_operator)
  "@" "=>" "??" "?" ":" "&" "|" "^" "~" "*" "=" "..."
] @operator

["(" ")" "[" "]" "{" "}"] @bracket
[";" "." ","] @punctuation

(identifier) @identifier
"#;

static STRUCTURE_PARENTS: &[&str] = &[
    "program",
    "class_definition",
    "class_body",
    "mixin_declaration",
    "enum_declaration",
    "enum_body",
    "extension_declaration",
    "extension_body",
    "extension_type_declaration",
    "ERROR",
];

fn ts_language() -> tree_sitter::Language {
    tree_sitter_dart_orchard::LANGUAGE.into()
}

fn named_entry<'tree>(
    kind: StructureKind,
    prefix: &str,
    name: SyntaxNode<'tree>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let text = node_text(name, source);
    if text.is_empty() {
        return None;
    }
    let label = if prefix.is_empty() {
        text.to_owned()
    } else {
        format!("{prefix} {text}")
    };
    Some(StructureEntry {
        kind,
        label,
        name: Some(text.to_owned()),
        name_offset: Some(name.start_byte()),
        extent: None,
    })
}

fn constructor_entry_from_sig<'tree>(
    sig: SyntaxNode<'tree>,
    prefix: &str,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let ids: Vec<SyntaxNode<'tree>> = all_children(sig)
        .into_iter()
        .filter(|c| c.kind() == "identifier" || c.kind() == "new")
        .collect();
    let first = *ids.first()?;
    let last = *ids.last()?;
    let joined = if ids.len() >= 2 {
        format!("{}.{}", node_text(first, source), node_text(last, source))
    } else {
        node_text(first, source).to_owned()
    };
    let label = if prefix.is_empty() {
        format!("{joined}()")
    } else {
        format!("{prefix} {joined}()")
    };
    let indexed = if last.kind() == "identifier" {
        last
    } else {
        first
    };
    Some(StructureEntry {
        kind: StructureKind::Method,
        label,
        name: Some(node_text(indexed, source).to_owned()),
        name_offset: Some(indexed.start_byte()),
        extent: None,
    })
}

fn signature_entry<'tree>(
    sig: SyntaxNode<'tree>,
    in_type: bool,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let fn_kind = if in_type {
        StructureKind::Method
    } else {
        StructureKind::Function
    };
    match sig.kind() {
        "function_signature" => {
            let name = sig.child_by_field_name("name")?;
            let text = node_text(name, source);
            if text.is_empty() {
                return None;
            }
            Some(StructureEntry {
                kind: fn_kind,
                label: format!("{text}()"),
                name: Some(text.to_owned()),
                name_offset: Some(name.start_byte()),
                extent: None,
            })
        }
        "getter_signature" => {
            let name = sig.child_by_field_name("name")?;
            named_entry(fn_kind, "get", name, source)
        }
        "setter_signature" => {
            let name = sig.child_by_field_name("name")?;
            named_entry(fn_kind, "set", name, source)
        }
        "operator_signature" => {
            let params = named_children(sig)
                .into_iter()
                .find(|c| c.kind() == "formal_parameter_list");
            let op_start = all_children(sig)
                .into_iter()
                .find(|c| c.kind() == "operator")
                .map_or(sig.start_byte(), |op_kw| op_kw.start_byte());
            let op_end = params.map_or(sig.end_byte(), |p| p.start_byte());
            let label = collapse_whitespace(&source[op_start..op_end.max(op_start)]);
            Some(StructureEntry {
                kind: StructureKind::Method,
                label,
                name: None,
                name_offset: None,
                extent: None,
            })
        }
        "constructor_signature" => constructor_entry_from_sig(sig, "", source),
        "constant_constructor_signature" => constructor_entry_from_sig(sig, "const", source),
        "factory_constructor_signature" | "redirecting_factory_constructor_signature" => {
            let params = named_children(sig)
                .into_iter()
                .find(|c| c.kind() == "formal_parameter_list");
            let before_params_end = params.map_or(sig.end_byte(), |p| p.start_byte());
            let ids: Vec<SyntaxNode<'tree>> = all_children(sig)
                .into_iter()
                .filter(|c| c.kind() == "identifier" && c.end_byte() <= before_params_end)
                .collect();
            let first = *ids.first()?;
            let last = *ids.last()?;
            let joined = if ids.len() >= 2 {
                format!("{}.{}", node_text(first, source), node_text(last, source))
            } else {
                node_text(first, source).to_owned()
            };
            Some(StructureEntry {
                kind: StructureKind::Method,
                label: format!("factory {joined}()"),
                name: Some(node_text(last, source).to_owned()),
                name_offset: Some(last.start_byte()),
                extent: None,
            })
        }
        "method_signature" => named_children(sig)
            .into_iter()
            .find_map(|child| signature_entry(child, true, source)),
        _ => None,
    }
}

fn declaration_member_entry<'tree>(
    node: SyntaxNode<'tree>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    for child in named_children(node) {
        if let Some(entry) = signature_entry(child, true, source) {
            return Some(entry);
        }
    }
    for list_kind in [
        "static_final_declaration_list",
        "initialized_identifier_list",
        "identifier_list",
    ] {
        if let Some(list) = named_children(node).into_iter().find(|c| c.kind() == list_kind) {
            let ids = descendants_of_type(list, &["identifier"], None);
            if let Some(&first) = ids.first() {
                return named_entry(StructureKind::Variable, "", first, source);
            }
        }
    }
    let direct_id = named_children(node)
        .into_iter()
        .rfind(|c| c.kind() == "identifier")?;
    named_entry(StructureKind::Variable, "", direct_id, source)
}

fn type_alias_entry<'tree>(
    node: SyntaxNode<'tree>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let children = all_children(node);
    if let Some(eq_pos) = children.iter().position(|c| c.kind() == "=") {
        let id = children[..eq_pos]
            .iter()
            .copied()
            .find(|c| c.kind() == "type_identifier")?;
        return named_entry(StructureKind::TypeAlias, "typedef", id, source);
    }
    let param_pos = children
        .iter()
        .position(|c| matches!(c.kind(), "type_parameters" | "formal_parameter_list"))?;
    let id = children[..param_pos]
        .iter()
        .copied()
        .rfind(|c| c.kind() == "type_identifier")?;
    named_entry(StructureKind::TypeAlias, "typedef", id, source)
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    match node.kind() {
        "class_definition" => {
            let children = all_children(node);
            let is_interface = children.iter().any(|c| c.kind() == "interface");
            let mut prefix = String::new();
            for c in &children {
                if matches!(c.kind(), "abstract" | "sealed" | "base" | "interface" | "mixin") {
                    prefix.push_str(c.kind());
                    prefix.push(' ');
                }
            }
            prefix.push_str("class");
            let name = node.child_by_field_name("name").or_else(|| {
                named_children(node)
                    .into_iter()
                    .find(|c| c.kind() == "mixin_application_class")
                    .and_then(|m| named_children(m).into_iter().find(|c| c.kind() == "identifier"))
            })?;
            named_entry(
                if is_interface {
                    StructureKind::Interface
                } else {
                    StructureKind::Class
                },
                &prefix,
                name,
                source,
            )
        }
        "mixin_declaration" => {
            let has_base = all_children(node).iter().any(|c| c.kind() == "base");
            let name = named_children(node)
                .into_iter()
                .find(|c| c.kind() == "identifier")?;
            named_entry(
                StructureKind::Interface,
                if has_base { "base mixin" } else { "mixin" },
                name,
                source,
            )
        }
        "enum_declaration" => {
            let name = node.child_by_field_name("name")?;
            named_entry(StructureKind::Class, "enum", name, source)
        }
        "enum_constant" => {
            let name = node.child_by_field_name("name")?;
            named_entry(StructureKind::Variable, "", name, source)
        }
        "extension_declaration" => {
            if let Some(name) = node.child_by_field_name("name") {
                named_entry(StructureKind::Class, "extension", name, source)
            } else {
                let target = node
                    .child_by_field_name("class")
                    .map(|c| collapse_whitespace(node_text(c, source)))
                    .unwrap_or_default();
                let label = if target.is_empty() {
                    "extension".to_owned()
                } else {
                    format!("extension on {target}")
                };
                Some(StructureEntry {
                    kind: StructureKind::Class,
                    label,
                    name: None,
                    name_offset: None,
                    extent: None,
                })
            }
        }
        "extension_type_declaration" => {
            let name = node.child_by_field_name("name")?;
            named_entry(StructureKind::Class, "extension type", name, source)
        }
        "type_alias" => type_alias_entry(node, source),
        "function_declaration" => {
            let sig = node.child_by_field_name("signature")?;
            signature_entry(sig, false, source)
        }
        "function_signature" | "getter_signature" | "setter_signature"
            if node.parent().is_some_and(|p| p.kind() == "program") =>
        {
            signature_entry(node, false, source)
        }
        "method_declaration" => {
            let sig = node.child_by_field_name("signature")?;
            signature_entry(sig, true, source)
        }
        "declaration" => declaration_member_entry(node, source),
        _ => None,
    }
}

pub static DART_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "dart",
    ts_language,
    HIGHLIGHT_QUERY,
    Some(STRUCTURE_PARENTS),
    structure_entry,
    None,
    None,
    None,
    None,
);

static DART_INTERPRETERS: &[InterpreterRule] = &[InterpreterRule(&[WordMatcher::Exact("dart")])];

static DART_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".dart"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &[],
    interpreters: DART_INTERPRETERS,
    signatures: &[],
    shared_extensions: &[],
};

pub struct DartLanguage;

impl Language for DartLanguage {
    fn id(&self) -> &str {
        "dart"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &DART_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(&DART_GRAMMAR, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&DART_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&DART_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn dart_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(DartLanguage)).clone()
}
