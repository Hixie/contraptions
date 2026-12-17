use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    SourceRange, StructureEntry, SyntaxNode, TreeSitterGrammar, create_highlighter,
    descendants_of_type, highlight_lines, named_children, node_text, parse_document,
};
use crate::languages::{
    Highlighter, HunkStructureContext, InterpreterRule, Language, LanguageMetadata, WordMatcher,
};
use crate::model::{Document, Line, StructureKind, StructureNode};

pub const PYTHON_HIGHLIGHT_QUERY: &str = r#"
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

pub(crate) fn ts_language() -> tree_sitter::Language {
    tree_sitter_python::LANGUAGE.into()
}

fn code_in(node: SyntaxNode<'_>) -> Vec<SyntaxNode<'_>> {
    named_children(node)
        .into_iter()
        .filter(|child| child.kind() != "comment")
        .collect()
}

fn is_plain_python_string(text: &str) -> bool {
    let bytes = text.as_bytes();
    matches!(bytes.first(), Some(b'"' | b'\''))
        || (bytes.len() >= 2
            && matches!(bytes[0], b'r' | b'R' | b'u' | b'U')
            && matches!(bytes[1], b'"' | b'\''))
}

fn docstring<'tree>(body: SyntaxNode<'tree>, source: &str) -> Option<SyntaxNode<'tree>> {
    let first = *code_in(body).first()?;
    if first.kind() != "expression_statement" || first.child_count() != 1 {
        return None;
    }
    if body.prev_sibling().is_some_and(|prev| prev.kind() == "ERROR") {
        return None;
    }
    let mut cursor = first.walk();
    let mut value = cursor.goto_first_child().then(|| cursor.node());
    while let Some(v) = value {
        if v.kind() != "parenthesized_expression" {
            break;
        }
        value = if cursor.goto_first_child() {
            let mut found = None;
            loop {
                let c = cursor.node();
                if c.is_named() && c.kind() != "comment" {
                    found = Some(c);
                    break;
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
            found
        } else {
            None
        };
    }
    let parts: Vec<Option<SyntaxNode<'tree>>> = match value {
        Some(v) if v.kind() == "concatenated_string" => {
            code_in(v).into_iter().map(Some).collect()
        }
        other => vec![other],
    };
    if !parts.is_empty()
        && parts.iter().all(|part| {
            part.is_some_and(|p| p.kind() == "string" && is_plain_python_string(node_text(p, source)))
        })
    {
        Some(first)
    } else {
        None
    }
}

pub(crate) fn definition_docstrings(root: SyntaxNode<'_>, source: &str) -> Vec<SourceRange> {
    let mut out = Vec::new();
    for def in descendants_of_type(root, &["class_definition", "function_definition"], None) {
        if let Some(body) = def.child_by_field_name("body")
            && let Some(doc) = docstring(body, source)
        {
            out.push(SourceRange {
                start: doc.start_byte(),
                end: doc.end_byte(),
            });
        }
    }
    out
}

pub(crate) fn all_docstrings(root: SyntaxNode<'_>, source: &str) -> Vec<SourceRange> {
    let mut out = Vec::new();
    if let Some(doc) = docstring(root, source) {
        out.push(SourceRange {
            start: doc.start_byte(),
            end: doc.end_byte(),
        });
    }
    out.extend(definition_docstrings(root, source));
    out
}

fn definition_extent(node: SyntaxNode<'_>) -> SyntaxNode<'_> {
    match node.parent() {
        Some(parent) if parent.kind() == "decorated_definition" => parent,
        _ => node,
    }
}

fn declared_in_class(node: SyntaxNode<'_>) -> bool {
    let mut scope = node.parent();
    while let Some(cur) = scope {
        if cur.kind() == "class_definition" {
            return true;
        }
        if cur.kind() == "function_definition" {
            return false;
        }
        scope = cur.parent();
    }
    false
}

pub(crate) fn python_structure_entry<'tree>(
    node: SyntaxNode<'tree>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    if node.kind() != "function_definition" && node.kind() != "class_definition" {
        return None;
    }
    let name = node.child_by_field_name("name")?;
    let name_str = node_text(name, source);
    let asynchronous = node.child(0).is_some_and(|c| c.kind() == "async");
    let keyword = if node.kind() == "class_definition" {
        "class"
    } else if asynchronous {
        "async def"
    } else {
        "def"
    };
    let kind = if node.kind() == "class_definition" {
        StructureKind::Class
    } else if declared_in_class(node) {
        StructureKind::Method
    } else {
        StructureKind::Function
    };
    Some(StructureEntry {
        kind,
        label: format!("{keyword} {name_str}"),
        name: Some(name_str.to_owned()),
        name_offset: Some(name.start_byte()),
        extent: Some(definition_extent(node)),
    })
}

pub static PYTHON_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "python",
    ts_language,
    PYTHON_HIGHLIGHT_QUERY,
    None,
    python_structure_entry,
    Some(all_docstrings),
    None,
    None,
    None,
);

pub static PYTHON_MID_FILE_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "python-fragment",
    ts_language,
    PYTHON_HIGHLIGHT_QUERY,
    None,
    python_structure_entry,
    Some(definition_docstrings),
    None,
    None,
    None,
);

static PYTHON_INTERPRETERS: &[InterpreterRule] = &[
    InterpreterRule(&[WordMatcher::Pattern(r"^python(?:\d+(?:\.\d+)*)?$")]),
    InterpreterRule(&[WordMatcher::Pattern(r"^pypy(?:\d+(?:\.\d+)*)?$")]),
    InterpreterRule(&[WordMatcher::Exact("uv"), WordMatcher::Exact("run")]),
];

static PYTHON_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".py", ".pyi", ".pyw"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["py"],
    interpreters: PYTHON_INTERPRETERS,
    signatures: &[],
    shared_extensions: &[],
};

pub struct PythonLanguage;

impl Language for PythonLanguage {
    fn id(&self) -> &str {
        "python"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &PYTHON_META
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
            &PYTHON_MID_FILE_GRAMMAR
        } else {
            &PYTHON_GRAMMAR
        };
        parse_document(grammar, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, mid_file: bool) -> Vec<Line> {
        let grammar = if mid_file {
            &PYTHON_MID_FILE_GRAMMAR
        } else {
            &PYTHON_GRAMMAR
        };
        highlight_lines(grammar, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&PYTHON_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn python_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| Arc::new(PythonLanguage))
        .clone()
}
