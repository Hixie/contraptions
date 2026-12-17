use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    StructureEntry, SyntaxNode, TreeSitterGrammar, create_highlighter, highlight_lines, node_text,
    parse_document,
};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r#"
(comment) @comment

(string) @string
(escape_sequence) @string
[(integer) (float)] @number
(boolean) @boolean
[
  (offset_date_time) (local_date_time) (local_date) (local_time)
] @number

(table [(bare_key) (quoted_key) (dotted_key)] @interfaceName)
(table_array_element [(bare_key) (quoted_key) (dotted_key)] @interfaceName)
(pair [(bare_key) (quoted_key) (dotted_key)] @propertyName)

"=" @operator
["[" "]" "[[" "]]" "{" "}"] @bracket
["," "."] @punctuation
"#;

fn ts_language() -> tree_sitter::Language {
    tree_sitter_toml_ng::LANGUAGE.into()
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    let is_table = matches!(node.kind(), "table" | "table_array_element");
    if !is_table
        && (node.kind() != "pair"
            || node.parent().is_some_and(|p| p.kind() == "inline_table"))
    {
        return None;
    }
    let key = node.named_child(0)?;
    let name = node_text(key, source).to_owned();
    let label = if node.kind() == "table_array_element" {
        format!("[[{name}]]")
    } else if is_table {
        format!("[{name}]")
    } else {
        name.clone()
    };
    Some(StructureEntry {
        kind: if is_table {
            StructureKind::Object
        } else {
            StructureKind::Variable
        },
        label,
        name: Some(name),
        name_offset: Some(key.start_byte()),
        extent: None,
    })
}

pub static TOML_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "toml",
    ts_language,
    HIGHLIGHT_QUERY,
    None,
    structure_entry,
    None,
    None,
    None,
    None,
);

static TOML_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".toml"],
    filenames: &["Cargo.lock"],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

pub struct TomlLanguage;

impl Language for TomlLanguage {
    fn id(&self) -> &str {
        "toml"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &TOML_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn literal_values(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(&TOML_GRAMMAR, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&TOML_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&TOML_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn toml_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(TomlLanguage)).clone()
}
