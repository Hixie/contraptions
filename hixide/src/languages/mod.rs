pub mod binary;
pub mod classes;
pub mod evidence;
pub mod glob;
pub mod jinja;
pub mod json;
pub mod lsp;
pub mod markdown;
pub mod org;
pub mod plain_text;
pub mod registry;
pub mod scanned;
pub mod structure;
pub mod template;
pub mod terraform_template;
pub mod treesitter;
pub mod typescript;
pub mod yaml;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use regex::Regex;

fn cached_regex(pat: &'static str) -> Option<Regex> {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, Option<Regex>>>> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().expect("regex cache mutex");
    guard
        .entry(pat)
        .or_insert_with(|| Regex::new(pat).ok())
        .clone()
}

use crate::decoder::{
    DecodedLanguageSource, DecoderId, Utf8BinaryProbe, decode_raw_bytes, decode_utf8,
};
use crate::lines::CodePointColumns;
use crate::model::{Definition, Document, Line, StructureNode, ViewMode};

/// Live syntax highlighter used during interactive editing.
pub trait Highlighter: Send {
    fn lines(&self) -> &[Line];
    fn update(&mut self, text: &str) -> &[Line];
}

/// Resolved definition target for jump-to-definition (`t`) and info-card links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefTarget {
    pub name: String,
    pub blob_offset: Option<usize>,
    pub file_path: Option<String>,
    pub file_offset: Option<usize>,
    pub line: usize,
    pub col: Option<usize>,
    pub preview: String,
}

/// Optional semantic service for inferred types (`type_at`) and cross-file definitions.
pub trait Semantics: Send + Sync {
    fn type_at(&self, offset: usize) -> Option<String>;
    fn definition_of(&self, offset: usize) -> Vec<DefTarget>;
    fn file_lines(&self, file_path: &str) -> Option<Vec<Line>>;
    fn prewarm(&self) {}
    fn notify_text_changed(&self, _text: &str) {}
    fn is_external_rpc(&self) -> bool {
        false
    }
    fn dispose(&self) {}
}

#[derive(Debug, Clone)]
pub struct SemanticsOptions {
    pub cwd: String,
    pub file_name: Option<String>,
}

/// Offset maps between diff text and current workspace files for diff-mode semantics.
#[derive(Debug, Clone)]
pub struct FileLocation {
    pub path: String,
    pub offset: usize,
}

pub trait DiffOffsetMap: Send + Sync {
    fn root_files(&self) -> Vec<String>;
    fn to_file(&self, diff_offset: usize) -> Option<FileLocation>;
    #[allow(clippy::wrong_self_convention)]
    fn from_file(&self, file_path: &str, file_offset: usize) -> Option<usize>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderInputExtent {
    pub byte_length: usize,
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderLineTopology {
    Source,
    Independent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanguageInputKind {
    Text,
    Bytes,
}

pub struct HunkStructureContext<'a> {
    pub doc: &'a Document,
    pub line_to_diff: &'a HashMap<usize, usize>,
    pub source_omits_utf8_bom: bool,
    pub source_line_starts: &'a [usize],
    pub hunk_end: usize,
    pub diff_line_starts: &'a [usize],
    pub diff_columns: &'a CodePointColumns,
    pub raw_lines: &'a [&'a str],
    pub definitions: &'a mut HashMap<String, Vec<Definition>>,
}

#[derive(Clone)]
pub enum WordMatcher {
    Exact(&'static str),
    Pattern(&'static str),
}

impl WordMatcher {
    pub fn matches(&self, word: &str) -> bool {
        match self {
            Self::Exact(s) => word == *s,
            Self::Pattern(pat) => cached_regex(pat).is_some_and(|re| re.is_match(word)),
        }
    }
}

#[derive(Clone)]
pub struct InterpreterRule(pub &'static [WordMatcher]);

pub struct SharedExtension {
    pub extension: &'static str,
    pub content: fn(&str) -> bool,
}

#[derive(Default)]
pub struct LanguageMetadata {
    pub extensions: &'static [&'static str],
    pub filenames: &'static [&'static str],
    pub filename_patterns: &'static [&'static str],
    pub aliases: &'static [&'static str],
    pub interpreters: &'static [InterpreterRule],
    pub signatures: &'static [&'static str],
    pub shared_extensions: &'static [SharedExtension],
}


pub trait Language: Send + Sync {
    fn id(&self) -> &str;
    fn metadata(&self) -> &LanguageMetadata;

    fn input_kind(&self) -> LanguageInputKind {
        LanguageInputKind::Text
    }

    fn decoder_id(&self) -> DecoderId {
        match self.input_kind() {
            LanguageInputKind::Text => DecoderId::Utf8,
            LanguageInputKind::Bytes => DecoderId::RawBytes,
        }
    }

    fn read_only_reason(&self) -> Option<&'static str> {
        None
    }

    fn preview_byte_limit(&self) -> usize {
        256 * 1024
    }

    fn comment_lines_are_inert(&self) -> bool {
        false
    }

    fn doc_comments_are_code(&self) -> bool {
        false
    }

    fn doc_comments_are_statements(&self) -> bool {
        false
    }

    fn literal_values(&self) -> bool {
        false
    }

    fn default_view_mode(&self) -> ViewMode {
        ViewMode::Source
    }

    fn render_line_topology(&self) -> RenderLineTopology {
        RenderLineTopology::Source
    }

    fn allows_empty_input(&self) -> bool {
        false
    }

    fn render_needs_complete_file(&self) -> bool {
        false
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        false
    }

    fn parse_document(&self, text: &str, file_name: Option<&str>, mid_file: bool) -> Document;

    fn highlight_lines(&self, text: &str, file_name: Option<&str>, mid_file: bool) -> Vec<Line> {
        self.parse_document(text, file_name, mid_file).lines
    }

    fn render_lines(
        &self,
        _text: &str,
        _file_name: Option<&str>,
        _extent: Option<RenderInputExtent>,
    ) -> Option<Vec<Line>> {
        None
    }

    fn has_renderer(&self) -> bool {
        self.input_kind() == LanguageInputKind::Bytes
    }

    fn highlight_diff_line_edit_locally(&self, _before: &Line, _after: &str) -> Option<Line> {
        None
    }

    fn create_highlighter(&self, text: &str, file_name: Option<&str>) -> Box<dyn Highlighter>;

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode>;

    fn create_semantics(
        &self,
        text: &str,
        options: &SemanticsOptions,
    ) -> Option<Box<dyn Semantics>> {
        let cmd = crate::languages::lsp::available_server_for_language(
            self.id(),
            options.file_name.as_deref(),
        )?;
        Some(Box::new(crate::languages::lsp::LspSemantics::with_command(
            cmd, text, options,
        )))
    }

    fn create_diff_semantics(
        &self,
        diff_text: Arc<str>,
        maps: std::sync::Arc<dyn DiffOffsetMap>,
        options: &SemanticsOptions,
    ) -> Option<Box<dyn Semantics>> {
        let cmd = crate::languages::lsp::available_server_for_language(
            self.id(),
            options.file_name.as_deref(),
        )?;
        crate::languages::lsp::LspSemantics::with_diff_command(cmd, diff_text, maps, options)
            .map(|sem| Box::new(sem) as Box<dyn Semantics>)
    }
}

pub fn basename_of(file_name: &str) -> &str {
    file_name
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(file_name)
}

pub fn metadata_names_filename(meta: &LanguageMetadata, file_name: Option<&str>) -> bool {
    let Some(raw) = file_name else {
        return false;
    };
    let name = basename_of(raw);
    let lower = name.to_ascii_lowercase();
    meta.extensions
        .iter()
        .any(|ext| lower.ends_with(&ext.to_ascii_lowercase()))
        || meta.filenames.contains(&name)
}

pub fn metadata_pattern_matches_filename(meta: &LanguageMetadata, file_name: Option<&str>) -> bool {
    let Some(raw) = file_name else {
        return false;
    };
    let name = basename_of(raw);
    meta.filename_patterns
        .iter()
        .any(|pat| cached_regex(pat).is_some_and(|re| re.is_match(name)))
}

pub fn metadata_matches_shared_extension(
    meta: &LanguageMetadata,
    file_name: Option<&str>,
    text: &str,
) -> bool {
    let Some(raw) = file_name else {
        return false;
    };
    let lower = basename_of(raw).to_ascii_lowercase();
    meta.shared_extensions.iter().any(|shared| {
        lower.ends_with(&shared.extension.to_ascii_lowercase()) && (shared.content)(text)
    })
}

pub fn decode_with_decoder(decoder: DecoderId, bytes: &[u8]) -> Result<DecodedLanguageSource, String> {
    match decoder {
        DecoderId::Utf8 => decode_utf8(bytes),
        DecoderId::RawBytes => Ok(decode_raw_bytes(bytes)),
    }
}

pub fn probe_is_binary(bytes: &[u8]) -> bool {
    let mut probe = Utf8BinaryProbe::new();
    probe.write(bytes) || probe.finish()
}

pub use crate::languages::plain_text::plain_text_language;

pub fn lookup_language_by_name(name: &str) -> Option<Arc<dyn Language>> {
    crate::languages::registry::language_for_name(name)
}

pub fn lookup_language_for_file(file_name: Option<&str>) -> Arc<dyn Language> {
    crate::languages::registry::language_for_file(file_name)
}

pub fn lookup_language_for_source(file_name: Option<&str>, text: &str) -> Arc<dyn Language> {
    crate::languages::registry::language_for_source(file_name, text)
}

pub fn rendered_lines_for(
    language: &dyn Language,
    text: &str,
    file_name: Option<&str>,
    extent: Option<RenderInputExtent>,
) -> Result<Option<Vec<Line>>, String> {
    let Some(lines) = language.render_lines(text, file_name, extent) else {
        return Ok(None);
    };
    if language.render_line_topology() != RenderLineTopology::Independent {
        let source_line_count = text.split('\n').count();
        if lines.len() != source_line_count {
            return Err(format!(
                "{} rendered {} lines for {} source lines",
                language.id(),
                lines.len(),
                source_line_count
            ));
        }
    }
    for (idx, line) in lines.iter().enumerate() {
        if line.text.contains('\n') {
            return Err(format!(
                "{} rendered a line break inside display line {}",
                language.id(),
                idx + 1
            ));
        }
        let joined: String = line.spans.iter().map(|s| s.text.as_str()).collect();
        if joined != line.text {
            return Err(format!(
                "{} rendered spans that do not reconstruct display line {}",
                language.id(),
                idx + 1
            ));
        }
    }
    Ok(Some(lines))
}

pub fn can_render_diff_lines(language: &dyn Language) -> bool {
    language.has_renderer() && language.render_line_topology() != RenderLineTopology::Independent
}
