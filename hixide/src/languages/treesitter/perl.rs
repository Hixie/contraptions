use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    EmbeddedColoring, EmbeddedStretch, StructureEntry, SyntaxNode, TreeSitterGrammar,
    create_highlighter, descendants_of_type, highlight_lines, named_children, node_text,
    parse_document_with, token_classes,
};
use crate::languages::structure::StructureSource;
use crate::languages::{
    Highlighter, HunkStructureContext, InterpreterRule, Language, LanguageMetadata, WordMatcher,
};
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r#"
(comment) @comment
(pod) @docComment

[
  (string_literal) (interpolated_string_literal) (quoted_word_list)
  (command_string) (heredoc_token) (command_heredoc_token) (heredoc_content)
  (transliteration_expression) (format_content) (attribute_value)
  (data_section)
] @string
[(match_regexp) (substitution_regexp) (quoted_regexp)] @regex
(substitution_regexp (replacement) @string)
[(number) (version)] @number
(boolean) @boolean
[(yadayada) (eof_marker)] @keyword

(_ name: (package) @interfaceName)
(use_statement module: (package) @typeName)
(require_expression (bareword) @typeName)
(method_call_expression invocant: (bareword) @typeName)
(relational_expression operator: "isa" right: (bareword) @typeName)
(variable_declaration type: (package) @typeName)
(subroutine_declaration_statement name: (bareword) @functionName)
(method_declaration_statement name: (bareword) @functionName)
(function (varname) @callName)
(function) @callName
(method) @callName
(func0op_call_expression
  function: ["__FILE__" "__LINE__" "__PACKAGE__" "__SUB__"] @keyword)
(func0op_call_expression function: ["break" "continue"] @controlKeyword)
(_ function: _ @callName)
["map" "grep" "sort"] @callName
(attribute_name) @callName
(autoquoted_bareword) @propertyName
(variable_declaration (_ (varname) @binding))
(for_statement ["my" "our" "state"] variable: (_ (varname) @binding))
(for_statement variables: (_ (varname) @binding))
(refalias_variable (_ (varname) @binding))
(try_statement catch_expr: (_ (varname) @binding))
(signature (_ (_ (varname) @parameter)))

[
  "my" "our" "local" "state" "dynamically" "field" "sub" "method" "package" "class"
  "role"
] @storageKeyword
(loopex_expression loopex: _ @controlKeyword)
[
  "if" "elsif" "unless" "else" "while" "until" "for" "foreach" "continue" "return"
  "goto" "try" "catch" "finally"
] @controlKeyword
(_ phase: _ @keyword)
[
  "use" "no" "require" "do" "eval" "defer" "async" "await" "undef" "format"
] @keyword

; Inside a quote-like operator, the operator name belongs to the literal.
(match_regexp operator: _ @regex)
(substitution_regexp operator: _ @regex)
(transliteration_expression operator: _ @string)
(_ operator: _ @operator)
(conditional_expression ["?" ":"] @operator)
(optional_parameter ["=" "||=" "//="] @operator)
(format_statement "=" @operator)
"\\" @operator

; Sigils and dereference markers share their characters with operators.
["$" "@" "%" "&" "*" "$#" "$*" "@*"] @punctuation
(prototype) @punctuation
["(" ")" "[" "]" "{" "}"] @bracket
["," ";" ":" "=>" "->"] @punctuation

[(varname) (bareword) (identifier) (label) (filehandle)] @identifier
"#;

fn ts_language() -> tree_sitter::Language {
    ts_parser_perl::LANGUAGE.into()
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    let (kind, keyword) = match node.kind() {
        "package_statement" => (StructureKind::Class, "package"),
        "class_statement" => (StructureKind::Class, "class"),
        "role_statement" => (StructureKind::Interface, "role"),
        "subroutine_declaration_statement" => (StructureKind::Function, "sub"),
        "method_declaration_statement" => (StructureKind::Method, "method"),
        _ => return None,
    };
    let name = node.child_by_field_name("name")?;
    let name_str = node_text(name, source);
    Some(StructureEntry {
        kind,
        label: format!("{keyword} {name_str}"),
        name: Some(name_str.to_owned()),
        name_offset: Some(name.start_byte()),
        extent: None,
    })
}

/// The replacement of an `s///e` substitution is Perl code, colored as Perl.
fn evaluated_replacements(root: SyntaxNode<'_>, source: &str) -> Vec<EmbeddedStretch> {
    descendants_of_type(root, &["substitution_regexp"], None)
        .into_iter()
        .filter(|node| {
            node.child_by_field_name("modifiers")
                .is_some_and(|modifiers| node_text(modifiers, source).contains('e'))
        })
        .filter_map(|node| {
            named_children(node)
                .into_iter()
                .find(|child| child.kind() == "replacement")
        })
        .enumerate()
        .map(|(ordinal, replacement)| {
            let code = node_text(replacement, source).to_owned();
            EmbeddedStretch {
                start: replacement.start_byte(),
                end: replacement.end_byte(),
                key: format!("perl\n{code}"),
                slot: format!("perl\n{ordinal}"),
                color: Box::new(move |_, _| {
                    Some(EmbeddedColoring {
                        classes: token_classes(&PERL_REPLACEMENT_GRAMMAR, &code).into(),
                        updater: None,
                    })
                }),
            }
        })
        .collect()
}

pub static PERL_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "perl",
    ts_language,
    HIGHLIGHT_QUERY,
    None,
    structure_entry,
    None,
    None,
    None,
    Some(evaluated_replacements),
);

/// Perl inside an `s///e` replacement, where a nested `s///e` replacement stays a string.
static PERL_REPLACEMENT_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "perl-replacement",
    ts_language,
    HIGHLIGHT_QUERY,
    None,
    structure_entry,
    None,
    None,
    None,
    None,
);

const PACKAGE_KINDS: &[&str] = &["package_statement", "class_statement", "role_statement"];

/// Whether `node` is a `package NAME;`, `class NAME;`, or `role NAME;` statement,
/// which, unlike the `NAME { ... }` form, holds the code after it.
fn opens_package_scope(node: SyntaxNode<'_>) -> bool {
    PACKAGE_KINDS.contains(&node.kind())
        && named_children(node).iter().all(|child| child.kind() != "block")
}

/// Where the code in the scope of each statement that opens a package scope
/// ends, by the statement's start. The scope ends at the next such statement,
/// the end of the enclosing block, or the `__END__` or `__DATA__` line that
/// ends the code. Comments and POD after the scope's last code belong to what
/// follows.
fn package_scopes(root: SyntaxNode<'_>) -> HashMap<usize, usize> {
    descendants_of_type(root, PACKAGE_KINDS, None)
        .into_iter()
        .filter(|node| opens_package_scope(*node))
        .map(|node| {
            let mut end = node.end_byte();
            let mut next = node.next_sibling();
            while let Some(sibling) = next.filter(|s| {
                !opens_package_scope(*s) && !matches!(s.kind(), "eof_marker" | "}")
            }) {
                if !matches!(sibling.kind(), "comment" | "pod") {
                    end = sibling.end_byte();
                }
                next = sibling.next_sibling();
            }
            (node.start_byte(), end)
        })
        .collect()
}

fn deepen(node: &mut StructureNode) {
    let mut stack = vec![node];
    while let Some(next) = stack.pop() {
        next.depth += 1;
        stack.extend(next.children.iter_mut());
    }
}

/// Extend each package statement's outline entry over its scope, and nest the
/// entries that the scope holds under it.
fn nest_in_packages(
    root: SyntaxNode<'_>,
    structure: &mut Vec<StructureNode>,
    source: &mut StructureSource,
) {
    let scopes = package_scopes(root);
    let mut lists = vec![structure];
    while let Some(list) = lists.pop() {
        let mut out: Vec<StructureNode> = Vec::with_capacity(list.len());
        let mut package: Option<usize> = None;
        for mut node in std::mem::take(list) {
            match package {
                Some(index) if node.start_offset < out[index].end_offset => {
                    deepen(&mut node);
                    out[index].children.push(node);
                }
                _ => {
                    package = scopes.get(&node.start_offset).map(|&end| {
                        source.extend_entry(&mut node, end);
                        out.len()
                    });
                    out.push(node);
                }
            }
        }
        *list = out;
        lists.extend(list.iter_mut().map(|node| &mut node.children));
    }
}

static PERL_INTERPRETERS: &[InterpreterRule] =
    &[InterpreterRule(&[WordMatcher::Pattern(r"^perl(?:\d+(?:\.\d+)*)?$")])];

static PERL_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".pl", ".pm", ".t", ".pod", ".psgi", ".perl", ".plx"],
    filenames: &["cpanfile"],
    filename_patterns: &[],
    aliases: &["pl"],
    interpreters: PERL_INTERPRETERS,
    signatures: &[],
    shared_extensions: &[],
};

pub struct PerlLanguage;

impl Language for PerlLanguage {
    fn id(&self) -> &str {
        "perl"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &PERL_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document_with(&PERL_GRAMMAR, text, nest_in_packages)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&PERL_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&PERL_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn perl_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| Arc::new(PerlLanguage))
        .clone()
}
