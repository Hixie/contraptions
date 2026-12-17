use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    StructureEntry, SyntaxNode, TreeSitterGrammar, all_children, create_highlighter,
    descendants_of_type, highlight_lines, node_text, parse_document,
};
use crate::languages::{
    Highlighter, HunkStructureContext, InterpreterRule, Language, LanguageMetadata, WordMatcher,
};
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r#"
(shebang) @comment
((block_comment) @docComment (#match? @docComment "^/[*][*][^*/]"))
[(line_comment) (block_comment)] @comment

[(string_literal) (multiline_string_literal) (character_literal)] @string
(escape_sequence) @string
(interpolation ["$" "${" "}"] @punctuation)

[(number_literal) (float_literal)] @number

; The grammar reads these literals, statements, and the `::class` reference
; as bare names. A pattern that tests a name's text costs as much as capturing
; every name, so one pattern names them all.
((identifier) @keyword
  (#any-of? @keyword "true" "false" "null" "break" "continue" "class"))
((label) @controlKeyword (#match? @controlKeyword "^(break|continue)@$"))
(label) @propertyName

; Declared names and callees are matched by the token beside them.
((identifier) @functionName . (function_value_parameters))
(
  ["class" "interface" "object" "typealias"]
  .
  (identifier) @interfaceName
)
(annotation (user_type (identifier) @callName))
(constructor_invocation (user_type (identifier) @callName))
(user_type (identifier) @typeName)
([
  (identifier) @callName
  (navigation_expression (identifier) @callName .)
] . [(value_arguments) (annotated_lambda) (type_arguments)])
(qualified_identifier (identifier) @identifier)
(["." "?." "::"] . (identifier) @propertyName)
(value_argument (identifier) @propertyName . "=")
(parameter (identifier) @parameter)
(class_parameter (identifier) @parameter)
(lambda_parameters (variable_declaration (identifier) @parameter))
(catch_block (identifier) @parameter)
(setter (identifier) @parameter)
(variable_declaration (identifier) @binding)
(enum_entry (identifier) @binding)
(type_parameter (identifier) @typeName)
(type_constraint (identifier) @typeName)
"dynamic" @typeKeyword

"@" @operator
(type_parameters ["<" ">"] @punctuation)
(type_arguments ["<" ">"] @punctuation)
[
  "!" "!!" "!=" "!==" "%" "%=" "&&" "*" "*=" "+" "++" "+=" "-" "--" "-=" "->"
  ".." "..<" "/" "/=" "<" "<=" "=" "==" "===" ">" ">=" "?:" "||"
] @operator

[
  "class" "companion" "constructor" "fun" "import" "init" "interface"
  "object" "package" "typealias" "val" "var"
] @storageKeyword
[
  "catch" "do" "else" "finally" "for" "if" "return" "return@" "throw" "try"
  "when" "while"
] @controlKeyword
[
  "as" "as?" "by" "get" "in" "!in" "is" "!is" "set" "super" "super@" "this"
  "this@" "where" (use_site_target) (class_modifier) (member_modifier)
  (visibility_modifier) (function_modifier) (property_modifier)
  (inheritance_modifier) (parameter_modifier) (platform_modifier)
  (variance_modifier) (reification_modifier) (type_modifiers) "file"
] @keyword

["(" ")" "[" "]" "{" "}"] @bracket
["," ":" ";" "." "?." "::" "?"] @punctuation

(identifier) @identifier
"#;

fn ts_language() -> tree_sitter::Language {
    tree_sitter_kotlin_ng::LANGUAGE.into()
}

fn insignificant_line_breaks(text: &str) -> Cow<'_, str> {
    if !text.contains('}') || (!text.contains("catch") && !text.contains("finally")) {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut in_line_comment = false;
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                in_line_comment = false;
                i += 1;
            }
            b'"' if !in_line_comment => {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] != b'"' && bytes[j] != b'\n' {
                    if bytes[j] == b'\\' && j + 1 < bytes.len() && bytes[j + 1] != b'\n' {
                        j += 1 + text[j + 1..].chars().next().map_or(1, char::len_utf8);
                    } else {
                        j += 1;
                    }
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    i = j + 1;
                } else {
                    i = j;
                }
            }
            b'/' if !in_line_comment && i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                in_line_comment = true;
                i += 2;
            }
            b'}' if !in_line_comment => {
                let mut k = i + 1;
                let mut has_crlf = false;
                while k < bytes.len() {
                    let ch = text[k..].chars().next().expect("valid UTF-8");
                    if ch.is_whitespace() {
                        if ch == '\r' || ch == '\n' {
                            has_crlf = true;
                        }
                        k += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                let rest = &bytes[k..];
                let kw_len = if rest.starts_with(b"catch") {
                    Some(5)
                } else if rest.starts_with(b"finally") {
                    Some(7)
                } else {
                    None
                };
                let matched = kw_len.is_some_and(|len| {
                    rest.get(len)
                        .is_none_or(|&b| !(b.is_ascii_alphanumeric() || b == b'_'))
                });
                if matched {
                    if has_crlf {
                        ranges.push((i + 1, k));
                        in_line_comment = false;
                    }
                    i = k;
                } else {
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    if ranges.is_empty() {
        return Cow::Borrowed(text);
    }

    let mut out = bytes.to_vec();
    for (start, end) in ranges {
        for b in &mut out[start..end] {
            if *b == b'\r' || *b == b'\n' {
                *b = b' ';
            }
        }
    }
    Cow::Owned(String::from_utf8(out).expect("replacing CR/LF with space preserves UTF-8"))
}

fn is_type_body(kind: &str) -> bool {
    matches!(kind, "class_body" | "enum_class_body")
}

fn named_entry<'tree>(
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

fn child_of_type<'tree>(node: SyntaxNode<'tree>, types: &[&str]) -> Option<SyntaxNode<'tree>> {
    all_children(node)
        .into_iter()
        .find(|child| types.contains(&child.kind()))
}

fn property_entry<'tree>(
    node: SyntaxNode<'tree>,
    in_type: bool,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let binding = child_of_type(node, &["val", "var"])?;
    let local = node.kind() == "property_declaration"
        && !in_type
        && node.parent().map(|p| p.kind()) != Some("source_file");
    if local {
        return None;
    }
    let declared = child_of_type(
        node,
        &["identifier", "variable_declaration", "multi_variable_declaration"],
    )?;
    let name = descendants_of_type(declared, &["identifier"], None)
        .into_iter()
        .next();
    named_entry(StructureKind::Variable, binding.kind(), name, source)
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    let in_type = node.parent().is_some_and(|p| is_type_body(p.kind()));
    match node.kind() {
        "class_declaration" => {
            let keyword = child_of_type(node, &["class", "interface"])?.kind();
            let mut prefix = String::new();
            if let Some(modifiers) = child_of_type(node, &["modifiers"]) {
                for modifier in all_children(modifiers) {
                    if modifier.kind() == "class_modifier" {
                        prefix.push_str(node_text(modifier, source));
                        prefix.push(' ');
                    }
                }
            }
            prefix.push_str(keyword);
            named_entry(
                if keyword == "interface" {
                    StructureKind::Interface
                } else {
                    StructureKind::Class
                },
                &prefix,
                node.child_by_field_name("name"),
                source,
            )
        }
        "object_declaration" => named_entry(
            StructureKind::Class,
            "object",
            node.child_by_field_name("name"),
            source,
        ),
        "companion_object" => Some(
            named_entry(
                StructureKind::Class,
                "companion object",
                child_of_type(node, &["identifier"]),
                source,
            )
            .unwrap_or_else(|| StructureEntry {
                kind: StructureKind::Class,
                label: "companion object".to_owned(),
                name: None,
                name_offset: None,
                extent: None,
            }),
        ),
        "type_alias" => named_entry(
            StructureKind::TypeAlias,
            "typealias",
            node.child_by_field_name("type"),
            source,
        ),
        "function_declaration" => named_entry(
            if in_type {
                StructureKind::Method
            } else {
                StructureKind::Function
            },
            "fun",
            node.child_by_field_name("name"),
            source,
        ),
        "secondary_constructor" => Some(StructureEntry {
            kind: StructureKind::Method,
            label: "constructor".to_owned(),
            name: None,
            name_offset: None,
            extent: None,
        }),
        "anonymous_initializer" => Some(StructureEntry {
            kind: StructureKind::Method,
            label: "init".to_owned(),
            name: None,
            name_offset: None,
            extent: None,
        }),
        "property_declaration" | "class_parameter" => property_entry(node, in_type, source),
        _ => None,
    }
}

pub static KOTLIN_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "kotlin",
    ts_language,
    HIGHLIGHT_QUERY,
    None,
    structure_entry,
    None,
    Some(insignificant_line_breaks),
    None,
    None,
);

static KOTLIN_INTERPRETERS: &[InterpreterRule] =
    &[InterpreterRule(&[WordMatcher::Exact("kotlin")])];

static KOTLIN_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".kt", ".kts"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["kt"],
    interpreters: KOTLIN_INTERPRETERS,
    signatures: &[],
    shared_extensions: &[],
};

pub struct KotlinLanguage;

impl Language for KotlinLanguage {
    fn id(&self) -> &str {
        "kotlin"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &KOTLIN_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(&KOTLIN_GRAMMAR, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&KOTLIN_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&KOTLIN_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn kotlin_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(KotlinLanguage)).clone()
}
