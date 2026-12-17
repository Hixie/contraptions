use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    StructureEntry, SyntaxNode, TreeSitterGrammar, create_highlighter, highlight_lines,
    named_children, node_text, parse_document,
};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r#"
(comment) @comment

[(string_lit) (quoted_template) (heredoc_template)] @string

; The code inside a template's interpolations and directives is not part of
; the string around it.
[
  (template_interpolation) (template_if_intro) (template_else_intro)
  (template_if_end) (template_for_start) (template_for_end)
] @plain
[
  (template_interpolation_start) (template_interpolation_end)
  (template_directive_start) (template_directive_end)
] @punctuation
(strip_marker) @operator

(numeric_lit) @number
(legacy_index) @number
(bool_lit) @boolean
(null_lit) @keyword

(config_file (body (block . (identifier) @storageKeyword)))
(block (identifier) @interfaceName)
(block (string_lit (template_literal) @interfaceName))
(attribute (identifier) @propertyName)
(object_elem
  key: (expression (variable_expr (identifier) @propertyName) .))

((variable_expr (identifier) @keyword)
  (#any-of? @keyword
    "count" "data" "each" "local" "module" "path" "self" "terraform" "var"))

; The name a reference reaches a declaration by: `x` in `var.x`, `web` in
; `aws_instance.web`, and `ami` in `data.aws_ami.ami`. The attributes of
; `count`, `each`, `path`, `self`, and `terraform` are fixed, and name no
; declaration.
((_ (variable_expr (identifier) @keyword) . (get_attr (identifier) @propertyName))
  (#any-of? @keyword "count" "each" "path" "self" "terraform"))
((_ (variable_expr (identifier) @keyword) . (get_attr) .
  (get_attr (identifier) @identifier))
  (#eq? @keyword "data"))
(_ (variable_expr) . (get_attr (identifier) @identifier))
(get_attr (identifier) @propertyName)
(function_call (identifier) @callName)
(for_intro (identifier) @parameter)
(template_for_start (identifier) @parameter)

["for" "in" "if" "else" "endif" "endfor"] @controlKeyword

(conditional ["?" ":"] @operator)
(object_elem ":" @operator)
[
  "=" "=>" "!" "-" "+" "*" "/" "%" ">" ">=" "<" "<=" "==" "!=" "&&" "||"
  ".*" "[*]" (ellipsis)
] @operator

["(" ")" "[" "]" "{" "}"] @bracket
["," "." ":"] @punctuation

(variable_expr (identifier) @identifier)
"#;

static STRUCTURE_PARENTS: &[&str] = &["config_file", "body", "block", "ERROR"];

fn ts_language() -> tree_sitter::Language {
    tree_sitter_hcl::LANGUAGE.into()
}

fn label_name(label: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    if label.kind() == "identifier" {
        Some(label)
    } else {
        named_children(label)
            .into_iter()
            .find(|child| child.kind() == "template_literal")
    }
}

fn is_definition(attribute: SyntaxNode<'_>, source: &str) -> bool {
    let Some(body) = attribute.parent() else {
        return false;
    };
    if body.kind() != "body" {
        return false;
    }
    let Some(owner) = body.parent() else {
        return false;
    };
    owner.kind() == "config_file"
        || (owner.kind() == "block"
            && owner
                .named_child(0)
                .is_some_and(|first| node_text(first, source) == "locals"))
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    if node.kind() == "attribute" {
        if !is_definition(node, source) {
            return None;
        }
        let key = node.named_child(0)?;
        let key_str = node_text(key, source).to_owned();
        return Some(StructureEntry {
            kind: StructureKind::Variable,
            label: key_str.clone(),
            name: Some(key_str),
            name_offset: Some(key.start_byte()),
            extent: None,
        });
    }
    if node.kind() != "block" {
        return None;
    }
    let children = named_children(node);
    let block_type = *children.first()?;
    let labels: Vec<SyntaxNode<'tree>> = children[1..]
        .iter()
        .copied()
        .filter(|child| matches!(child.kind(), "string_lit" | "identifier"))
        .collect();
    let mut parts = Vec::with_capacity(1 + labels.len());
    parts.push(node_text(block_type, source));
    for lbl in &labels {
        parts.push(node_text(*lbl, source));
    }
    let label = parts.join(" ");
    let name = labels.last().copied().and_then(label_name);
    Some(match name {
        None => StructureEntry {
            kind: StructureKind::Object,
            label,
            name: None,
            name_offset: None,
            extent: None,
        },
        Some(n) => StructureEntry {
            kind: StructureKind::Object,
            label,
            name: Some(node_text(n, source).to_owned()),
            name_offset: Some(n.start_byte()),
            extent: None,
        },
    })
}

pub static HCL_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "hcl",
    ts_language,
    HIGHLIGHT_QUERY,
    Some(STRUCTURE_PARENTS),
    structure_entry,
    None,
    None,
    None,
    None,
);

static HCL_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".tf", ".tofu", ".tfvars", ".tfbackend", ".hcl"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["opentofu", "tofu", "terraform", "tf"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

pub struct HclLanguage;

impl Language for HclLanguage {
    fn id(&self) -> &str {
        "hcl"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &HCL_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(&HCL_GRAMMAR, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&HCL_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&HCL_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn hcl_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(HclLanguage)).clone()
}
