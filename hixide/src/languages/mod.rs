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
use std::path::Path;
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
use crate::diffremap::remap_structure;
use crate::languages::classes::RecoloringHighlighter;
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

pub struct LanguageMetadata {
    pub extensions: &'static [&'static str],
    pub filenames: &'static [&'static str],
    pub filename_patterns: &'static [&'static str],
    pub aliases: &'static [&'static str],
    pub interpreters: &'static [InterpreterRule],
    pub signatures: &'static [&'static str],
    pub shared_extensions: &'static [SharedExtension],
}

impl Default for LanguageMetadata {
    fn default() -> Self {
        Self {
            extensions: &[],
            filenames: &[],
            filename_patterns: &[],
            aliases: &[],
            interpreters: &[],
            signatures: &[],
            shared_extensions: &[],
        }
    }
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
        diff_text: &str,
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
    Path::new(file_name)
        .file_name()
        .and_then(|s| s.to_str())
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

/// Extract command words from a `#!...` shebang line, stripping `/usr/bin/env` and flags.
pub fn shebang_words(text: &str) -> Option<Vec<String>> {
    let first_line = text.split('\n').next()?.trim_end_matches('\r');
    let rest = first_line.strip_prefix("#!")?.trim();
    if rest.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.is_empty() {
        return None;
    }
    let first_base = basename_of(parts[0]);
    if first_base == "env" {
        parts.remove(0);
        while let Some(&p) = parts.first() {
            if p == "-S" || p == "--split-string" {
                parts.remove(0);
            } else if p.starts_with('-') || p.contains('=') {
                parts.remove(0);
            } else {
                break;
            }
        }
    }
    let exec = basename_of(*parts.first()?);
    let mut out = vec![exec.to_owned()];
    for &arg in &parts[1..] {
        if !arg.starts_with('-') {
            out.push(arg.to_owned());
        }
    }
    Some(out)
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

pub struct PlainTextFallback;

static PLAIN_META: LanguageMetadata = LanguageMetadata {
    extensions: &[
        ".txt", ".text", ".log", ".err", ".out", ".pid", ".lock", ".sha256", ".sha512", ".md5",
        ".pub", ".pem", ".crt", ".cer", ".csr", ".asc", ".patch",
    ],
    filenames: &[
        "LICENSE",
        "LICENCE",
        "COPYING",
        "NOTICE",
        "AUTHORS",
        "PATENTS",
        "VERSION",
        ".bazelversion",
        ".nvmrc",
        ".node-version",
        ".python-version",
        ".ruby-version",
        ".rust-toolchain",
        "CODEOWNERS",
    ],
    filename_patterns: &[],
    aliases: &["text", "plain", "none"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for PlainTextFallback {
    fn id(&self) -> &str {
        "plain-text"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &PLAIN_META
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        Document::plain(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        text.split('\n').map(Line::plain).collect()
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, |s| {
            s.split('\n').map(Line::plain).collect()
        }))
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub static PLAIN_TEXT_FALLBACK: PlainTextFallback = PlainTextFallback;

pub fn plain_text_language() -> Arc<dyn Language> {
    static ARC: OnceLock<Arc<dyn Language>> = OnceLock::new();
    ARC.get_or_init(|| Arc::new(PlainTextFallback)).clone()
}

pub trait LanguageResolver: Send + Sync {
    fn for_name(&self, name: &str) -> Option<Arc<dyn Language>>;
    fn for_file(&self, file_name: Option<&str>) -> Arc<dyn Language>;
    fn for_source(&self, file_name: Option<&str>, text: &str) -> Arc<dyn Language>;
}

static RESOLVER: OnceLock<Box<dyn LanguageResolver>> = OnceLock::new();

pub fn set_language_resolver(resolver: Box<dyn LanguageResolver>) {
    let _ = RESOLVER.set(resolver);
}

pub fn lookup_language_by_name(name: &str) -> Option<Arc<dyn Language>> {
    if let Some(r) = RESOLVER.get() {
        return r.for_name(name);
    }
    crate::languages::registry::language_for_name(name)
}

pub fn lookup_language_for_file(file_name: Option<&str>) -> Arc<dyn Language> {
    if let Some(r) = RESOLVER.get() {
        return r.for_file(file_name);
    }
    crate::languages::registry::language_for_file(file_name)
}

pub fn lookup_language_for_source(file_name: Option<&str>, text: &str) -> Arc<dyn Language> {
    if let Some(r) = RESOLVER.get() {
        return r.for_source(file_name, text);
    }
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
