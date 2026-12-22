pub mod parse;
pub mod semantics;

use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::typescript::parse::{
    highlight_document, highlight_line_edit_locally, parse_document,
};
use crate::languages::typescript::semantics::{create_diff_semantics, create_semantics};
use crate::languages::{
    DiffOffsetMap, Highlighter, HunkStructureContext, InterpreterRule, Language, LanguageMetadata,
    Semantics, SemanticsOptions, WordMatcher,
};
use crate::model::{Document, Line, StructureNode};

static TS_INTERPRETERS: &[InterpreterRule] = &[
    InterpreterRule(&[WordMatcher::Exact("deno")]),
    InterpreterRule(&[WordMatcher::Exact("node")]),
    InterpreterRule(&[WordMatcher::Exact("nodejs")]),
    InterpreterRule(&[WordMatcher::Exact("bun")]),
];

static TS_META: LanguageMetadata = LanguageMetadata {
    extensions: &[
        ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs",
    ],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["ts", "javascript", "js"],
    interpreters: TS_INTERPRETERS,
    signatures: &[],
    shared_extensions: &[],
};

struct TypeScriptHighlighter {
    file_name: Option<String>,
    text: String,
    lines: Vec<Line>,
}

impl Highlighter for TypeScriptHighlighter {
    fn lines(&self) -> &[Line] {
        &self.lines
    }

    fn update(&mut self, next: &str) -> &[Line] {
        if next == self.text {
            return &self.lines;
        }
        let next_lines: Vec<&str> = next.split('\n').collect();
        if next_lines.len() == self.lines.len() {
            let mut changed_idx = None;
            let mut single_line_edit = true;
            for (idx, (old_line, &new_str)) in self.lines.iter().zip(next_lines.iter()).enumerate()
            {
                if old_line.text != new_str {
                    if changed_idx.is_some() {
                        single_line_edit = false;
                        break;
                    }
                    changed_idx = Some(idx);
                }
            }
            if single_line_edit
                && let Some(idx) = changed_idx
                && let Some(updated_line) =
                    highlight_line_edit_locally(&self.lines[idx], next_lines[idx])
            {
                self.lines[idx] = updated_line;
                self.text.clear();
                self.text.push_str(next);
                return &self.lines;
            }
        }
        self.lines = highlight_document(next, self.file_name.as_deref());
        self.text.clear();
        self.text.push_str(next);
        &self.lines
    }
}

pub struct TypeScriptLanguage;

impl Language for TypeScriptLanguage {
    fn id(&self) -> &str {
        "typescript"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &TS_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(text, file_name)
    }

    fn highlight_lines(&self, text: &str, file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_document(text, file_name)
    }

    fn highlight_diff_line_edit_locally(&self, before: &Line, after: &str) -> Option<Line> {
        highlight_line_edit_locally(before, after)
    }

    fn create_highlighter(&self, text: &str, file_name: Option<&str>) -> Box<dyn Highlighter> {
        let lines = highlight_document(text, file_name);
        Box::new(TypeScriptHighlighter {
            file_name: file_name.map(ToOwned::to_owned),
            text: text.to_owned(),
            lines,
        })
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }

    fn create_semantics(
        &self,
        text: &str,
        options: &SemanticsOptions,
    ) -> Option<Box<dyn Semantics>> {
        create_semantics(text, options)
    }

    fn create_diff_semantics(
        &self,
        diff_text: Arc<str>,
        maps: Arc<dyn DiffOffsetMap>,
        options: &SemanticsOptions,
    ) -> Option<Box<dyn Semantics>> {
        create_diff_semantics(diff_text, maps, options)
    }
}

pub fn type_script_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| Arc::new(TypeScriptLanguage))
        .clone()
}
