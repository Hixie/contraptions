use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    ShortComments, SourcePoint, SourceRange, StructureEntry, SyntaxNode, TreeSitterGrammar,
    all_children, create_highlighter, descendants_of_type, highlight_lines, node_text,
    parse_document,
};
use crate::languages::{
    Highlighter, HunkStructureContext, InterpreterRule, Language, LanguageMetadata, WordMatcher,
};
use crate::lines::first_index_at_least;
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r###"
(comment) @comment

[
  (string) (raw_string) (ansi_c_string) (translated_string)
  (heredoc_start) (heredoc_body) (heredoc_end)
] @string
(regex) @regex
(extglob_pattern) @regex
[(number) (file_descriptor)] @number

(function_definition name: (word) @functionName)
((command_name) @controlKeyword
  (#any-of? @controlKeyword "break" "continue" "exit" "return"))
(command_name) @callName
[(variable_name) (special_variable_name)] @propertyName

; The delimiters of a substitution or expansion hold a dollar sign, and a case
; pattern's parenthesis need not have a partner, so none of them are brackets
; that nest.
(case_item ["(" ")"] @punctuation)
(command_substitution ["$(" "`" ")"] @punctuation)
(process_substitution ["<(" ">(" ")"] @punctuation)
(arithmetic_expansion ["$((" "$[" "))" "]"] @punctuation)
(expansion ["${" "}"] @punctuation)
"$" @punctuation

["declare" "export" "function" "local" "readonly" "typeset"] @storageKeyword
[
  "case" "do" "done" "elif" "else" "esac" "fi" "for" "if" "in" "select" "then"
  "until" "while"
] @controlKeyword
["unset" "unsetenv"] @keyword

(test_operator) @operator
[
  "!" "!=" "%" "%=" "&&" "&=" "&>" "&>>" "*" "**" "**=" "*=" "+" "++" "+="
  "-" "--" "-=" "/" "/=" "<" "<&" "<&-" "<<" "<<-" "<<<" "<<=" "<=" "=" "=="
  "=~" ">" ">&" ">&-" ">=" ">>" ">>=" ">|" "^" "^=" "|" "|&" "|=" "||" "~"
  "-a" "-o" "?"
] @operator
(expansion [
  "#" "##" "%" "%%" ":" ":+" ":-" ":=" ":?" "/" "//" "/#" "/%" "," ",," "^"
  "^^" "@"
] @operator)

["(" ")" "((" "))" "[" "]" "[[" "]]" "{" "}"] @bracket
[";" ";;" ";&" ";;&" "&" "`"] @punctuation
"###;

fn ts_language() -> tree_sitter::Language {
    tree_sitter_bash::LANGUAGE.into()
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    if node.kind() != "function_definition" {
        return None;
    }
    let name = node.child_by_field_name("name")?;
    let name_str = node_text(name, source);
    let label = if node.child(0).is_some_and(|c| c.kind() == "function") {
        format!("function {name_str}")
    } else {
        format!("{name_str}()")
    };
    Some(StructureEntry {
        kind: StructureKind::Function,
        label,
        name: Some(name_str.to_owned()),
        name_offset: Some(name.start_byte()),
        extent: None,
    })
}

struct Place<'tree> {
    children: Vec<SyntaxNode<'tree>>,
    next: usize,
    previous: Option<SyntaxNode<'tree>>,
    error: Option<SyntaxNode<'tree>>,
    substitution: Option<SyntaxNode<'tree>>,
    nested: bool,
    unpaired: bool,
    in_error: bool,
}

fn enter<'tree>(node: SyntaxNode<'tree>, outer: Option<&Place<'tree>>) -> Place<'tree> {
    let children = all_children(node);
    let error = (node.kind() == "ERROR").then_some(node);
    let opens =
        node.kind() == "command_substitution" && children.first().is_some_and(|c| c.kind() == "`");
    Place {
        children,
        next: 0,
        previous: None,
        error,
        substitution: if opens {
            Some(node)
        } else {
            outer.and_then(|o| o.substitution)
        },
        nested: if opens {
            outer.is_some_and(|o| o.substitution.is_some())
        } else {
            outer.is_some_and(|o| o.nested)
        },
        unpaired: if opens {
            outer.is_some_and(|o| o.in_error)
        } else {
            outer.is_some_and(|o| o.unpaired)
        },
        in_error: error.is_some() || outer.is_some_and(|o| o.in_error),
    }
}

fn unescaped_backticks(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut offsets = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 1;
            if i < bytes.len() {
                i += text[i..].chars().next().map_or(1, char::len_utf8);
            }
        } else {
            if bytes[i] == b'`' {
                offsets.push(i);
            }
            i += 1;
        }
    }
    offsets
}

fn inside_backticks(
    comment: SyntaxNode<'_>,
    place: &Place<'_>,
    previous: Option<SyntaxNode<'_>>,
    source: &str,
    errors: &mut HashMap<usize, Vec<usize>>,
) -> Option<bool> {
    let comment_start = comment.start_byte();
    let last_before = |offset: usize| -> bool {
        offset < comment_start
            && unescaped_backticks(&source[offset + 1..comment_start]).is_empty()
    };
    if let Some(sub) = place.substitution {
        if place.unpaired {
            return Some(false);
        }
        if place.nested {
            return None;
        }
        return if last_before(sub.start_byte()) {
            Some(true)
        } else {
            None
        };
    }
    let error = place
        .error
        .or_else(|| previous.filter(|p| p.kind() == "ERROR"))?;
    let offsets = errors.entry(error.id()).or_insert_with(|| {
        descendants_of_type(error, &["`"], None)
            .into_iter()
            .map(|b| b.start_byte())
            .collect()
    });
    let before = first_index_at_least(offsets, comment_start);
    if before.is_multiple_of(2) {
        return Some(false);
    }
    let last = offsets[before - 1];
    Some(last_before(last) && !source[last..comment_start].contains(['\r', '\n']))
}

struct ShellShortComments;

impl ShortComments for ShellShortComments {
    fn next(
        &self,
        root: SyntaxNode<'_>,
        source: &str,
        from: SourcePoint,
    ) -> Option<SourceRange> {
        let pending: Vec<SourceRange> = descendants_of_type(root, &["comment"], Some(from.point()))
            .into_iter()
            .filter_map(|comment| {
                let first_bt = *unescaped_backticks(node_text(comment, source)).first()?;
                Some(SourceRange {
                    start: comment.start_byte(),
                    end: comment.start_byte() + first_bt,
                })
            })
            .collect();
        if pending.is_empty() {
            return None;
        }

        let mut waiting = 0usize;
        let mut errors: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut stack = vec![enter(root, None)];

        while let Some(top) = stack.last_mut() {
            if top.next >= top.children.len() {
                stack.pop();
                continue;
            }
            let child = top.children[top.next];
            top.next += 1;
            let previous = top.previous;
            top.previous = Some(child);

            if child.end_byte() <= from.index {
                continue;
            }
            while waiting < pending.len() && pending[waiting].start < child.start_byte() {
                waiting += 1;
            }
            let comment = *pending.get(waiting)?;
            if comment.start >= child.end_byte() {
                continue;
            }
            if child.kind() != "comment" {
                if child.child_count() > 0 {
                    let next_place = enter(child, stack.last());
                    stack.push(next_place);
                }
            } else {
                let place_ref = stack.last().expect("non-empty stack");
                match inside_backticks(child, place_ref, previous, source, &mut errors) {
                    Some(false) => {}
                    Some(true) => return Some(comment),
                    None => return None,
                }
            }
        }
        None
    }
}

static SHELL_SHORT_COMMENTS: ShellShortComments = ShellShortComments;

pub static SHELL_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "bash",
    ts_language,
    HIGHLIGHT_QUERY,
    None,
    structure_entry,
    None,
    None,
    Some(&SHELL_SHORT_COMMENTS),
    None,
);

static SHELL_INTERPRETERS: &[InterpreterRule] = &[
    InterpreterRule(&[WordMatcher::Exact("sh")]),
    InterpreterRule(&[WordMatcher::Exact("bash")]),
    InterpreterRule(&[WordMatcher::Exact("dash")]),
    InterpreterRule(&[WordMatcher::Exact("ash")]),
];

static SHELL_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".sh", ".bash", ".command"],
    filenames: &[
        ".bashrc",
        ".bash_profile",
        ".bash_login",
        ".bash_logout",
        ".profile",
    ],
    filename_patterns: &[],
    aliases: &["sh", "bash"],
    interpreters: SHELL_INTERPRETERS,
    signatures: &[],
    shared_extensions: &[],
};

pub struct ShellLanguage;

impl Language for ShellLanguage {
    fn id(&self) -> &str {
        "shell"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &SHELL_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(&SHELL_GRAMMAR, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&SHELL_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&SHELL_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn shell_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| Arc::new(ShellLanguage))
        .clone()
}
