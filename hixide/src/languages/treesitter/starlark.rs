use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    StructureEntry, SyntaxNode, TreeSitterGrammar, create_highlighter, highlight_lines,
    named_children, node_text, parse_document,
};
use crate::languages::treesitter::python::{
    all_docstrings, definition_docstrings, python_structure_entry, ts_language,
};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode};

const STARLARK_HIGHLIGHT_QUERY: &str = r#"
((call function: (identifier) @keyword) (#eq? @keyword "load"))

(comment) @comment

((string) @template (#match? @template "^[A-Za-z]*[fFtT][A-Za-z]*[^A-Za-z]"))
(string) @string
(escape_sequence) @string
(interpolation ["{" "}"] @punctuation)

; A string the parser could not find the end of keeps its opening quote.
(ERROR (string_start) @string)

[(integer) (float)] @number
[(true) (false)] @boolean
[(none) (ellipsis)] @keyword

(function_definition name: (identifier) @functionName)
(class_definition name: (identifier) @interfaceName)
(call function: (identifier) @callName)
(call function: (attribute attribute: (identifier) @callName))
(decorator (identifier) @callName)
(decorator (attribute attribute: (identifier) @callName))
(type) @typeName
(type (generic_type (identifier) @typeName))
(attribute attribute: (identifier) @propertyName)
(keyword_argument name: (identifier) @propertyName)
(parameters (identifier) @parameter)
(parameters (list_splat_pattern (identifier) @parameter))
(parameters (dictionary_splat_pattern (identifier) @parameter))
(lambda_parameters (identifier) @parameter)
(default_parameter name: (identifier) @parameter)
(typed_parameter (identifier) @parameter)
(typed_default_parameter name: (identifier) @parameter)

["and" "in" "is" "not" "or" "is not" "not in"] @operator
[
  "-" "-=" "!=" "*" "**" "**=" "*=" "/" "//" "//=" "/=" "&" "&=" "%" "%=" "^"
  "^=" "+" "+=" "->" "<" "<<" "<<=" "<=" "<>" "=" ":=" "==" ">" ">=" ">>" ">>="
  "|" "|=" "~" "@" "@="
] @operator

["class" "def" "del" "global" "lambda" "nonlocal" "type"] @storageKeyword
[
  "break" "case" "continue" "elif" "else" "except" "finally" "for" "if" "match"
  "pass" "raise" "return" "try" "while" "with" "yield"
] @controlKeyword
["as" "assert" "async" "await" "from" "import"] @keyword

["(" ")" "[" "]" "{" "}"] @bracket
["," ":" ";" "."] @punctuation

(identifier) @identifier
"#;

static STRUCTURE_PARENTS: &[&str] = &[
    "module",
    "expression_statement",
    "function_definition",
    "block",
    "if_statement",
    "elif_clause",
    "else_clause",
    "for_statement",
    "ERROR",
];

fn in_function(node: SyntaxNode<'_>) -> bool {
    let mut scope = node.parent();
    while let Some(cur) = scope {
        if cur.kind() == "function_definition" {
            return true;
        }
        scope = cur.parent();
    }
    false
}

fn target_name<'tree>(call: SyntaxNode<'tree>, source: &str) -> Option<SyntaxNode<'tree>> {
    let args = call.child_by_field_name("arguments")?;
    let kw = named_children(args).into_iter().find(|child| {
        child.kind() == "keyword_argument"
            && child
                .child_by_field_name("name")
                .is_some_and(|n| node_text(n, source) == "name")
    })?;
    let value = kw.child_by_field_name("value")?;
    if value.kind() != "string" {
        return None;
    }
    named_children(value)
        .into_iter()
        .find(|child| child.kind() == "string_content")
}

fn starlark_structure_entry<'tree>(
    node: SyntaxNode<'tree>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    if node.kind() == "function_definition" {
        return python_structure_entry(node, source);
    }
    if node.parent().map(|p| p.kind()) != Some("expression_statement") || in_function(node) {
        return None;
    }
    if node.kind() == "assignment" {
        let left = node.child_by_field_name("left")?;
        if left.kind() != "identifier" {
            return None;
        }
        let name = node_text(left, source).to_owned();
        return Some(StructureEntry {
            kind: StructureKind::Variable,
            label: name.clone(),
            name: Some(name),
            name_offset: Some(left.start_byte()),
            extent: None,
        });
    }
    if node.kind() != "call" {
        return None;
    }
    let name = target_name(node, source)?;
    let rule = node.child_by_field_name("function")?;
    let name_str = node_text(name, source);
    let rule_str = node_text(rule, source);
    Some(StructureEntry {
        kind: StructureKind::Object,
        label: format!("{rule_str} {name_str}"),
        name: Some(name_str.to_owned()),
        name_offset: Some(name.start_byte()),
        extent: None,
    })
}

pub static STARLARK_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "starlark",
    ts_language,
    STARLARK_HIGHLIGHT_QUERY,
    Some(STRUCTURE_PARENTS),
    starlark_structure_entry,
    Some(all_docstrings),
    None,
    None,
    None,
);

pub static STARLARK_MID_FILE_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "starlark-fragment",
    ts_language,
    STARLARK_HIGHLIGHT_QUERY,
    Some(STRUCTURE_PARENTS),
    starlark_structure_entry,
    Some(definition_docstrings),
    None,
    None,
    None,
);

static STARLARK_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".bzl", ".bazel", ".star"],
    filenames: &["BUILD", "WORKSPACE", "WORKSPACE.bzlmod"],
    filename_patterns: &[r"^.+\.BUILD$"],
    aliases: &["bazel", "bzl", "star"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

pub struct StarlarkLanguage;

impl Language for StarlarkLanguage {
    fn id(&self) -> &str {
        "starlark"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &STARLARK_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn doc_comments_are_statements(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, mid_file: bool) -> Document {
        let grammar = if mid_file {
            &STARLARK_MID_FILE_GRAMMAR
        } else {
            &STARLARK_GRAMMAR
        };
        parse_document(grammar, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, mid_file: bool) -> Vec<Line> {
        let grammar = if mid_file {
            &STARLARK_MID_FILE_GRAMMAR
        } else {
            &STARLARK_GRAMMAR
        };
        highlight_lines(grammar, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&STARLARK_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn starlark_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| Arc::new(StarlarkLanguage))
        .clone()
}
