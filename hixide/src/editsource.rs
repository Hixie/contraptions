use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use crate::decoder::{DecoderId, encode_raw_bytes, encode_utf8};
use crate::diff::{DiffHunk, DiffModel};
use crate::diffcounts::DiffCountFileContext;
use crate::languages::{
    Highlighter, Language, LanguageInputKind, RenderInputExtent, RenderLineTopology,
    lookup_language_for_file, rendered_lines_for,
};
use crate::model::{
    BlameRequest, BlameTarget, Document, FileBlameRequest, Line, LineEndingProvenance, ViewMode,
};

/// Scope restored by a revert operation (`Ctrl-R`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RevertScope {
    Chunk,
    File,
    Message,
    All,
}

impl RevertScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chunk => "chunk",
            Self::File => "file",
            Self::Message => "message",
            Self::All => "all",
        }
    }
}

/// Inclusive 1-based range of workspace file lines revealed by context expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevealedRange {
    pub from: usize,
    pub to: usize,
}

/// Outcome of revealing surrounding file context around a diff hunk (`Ctrl-L`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandResult {
    pub text: String,
    pub baseline: String,
    pub cursor_line: usize,
    pub inserted_at: usize,
    pub inserted: usize,
    pub inserted_line_endings: Vec<Option<LineEndingProvenance>>,
    pub up: bool,
    pub removed_at: Option<usize>,
    pub revealed: RevealedRange,
}

/// Remaining context lines available above and below a diff hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HunkRoom {
    pub up: usize,
    pub down: usize,
    pub at_file_top: bool,
    pub at_file_bottom: bool,
}

/// Options controlling whether saving a commit-backed diff amends `HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SaveOptions {
    pub amend_commit: Option<bool>,
}

/// Result of reverting part or all of an edited buffer back to its baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevertResult {
    pub text: String,
    pub cursor_line: usize,
    pub line_endings: Option<Vec<Option<LineEndingProvenance>>>,
}

/// Commit hash and subject line of a pending `HEAD` amend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAmend {
    pub sha: String,
    pub subject: String,
}

/// Region classification of a diff buffer row under [`EditPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditRegionKind {
    Hunk,
    Removed,
    Message,
}

/// Parsed diff model and hunk enclosing a body row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHunk {
    pub model: DiffModel,
    pub hunk: DiffHunk,
}

/// Row-level editing constraints for a diff or commit-message buffer.
pub trait EditPolicy: Send + Sync {
    fn edit_start(&self, lines: &[String], row: usize) -> Option<usize>;

    fn not_editable_message(&self, _lines: &[String], _row: usize) -> Option<String> {
        None
    }

    fn region_kind(&self, lines: &[String], row: usize) -> Option<EditRegionKind>;

    fn hunk_at(&self, _lines: &[String], _row: usize) -> Option<ParsedHunk> {
        None
    }

    fn has_utf8_bom(&self, _lines: &[String], _row: usize) -> Option<bool> {
        None
    }

    fn insert_prefix(&self) -> &str;

    fn message_indent(&self) -> &str;
}

/// Persistence, re-parsing, live highlighting, context expansion, and blame contract
/// backing a pager view.
pub trait EditableSource: Send + Sync {
    fn label(&self) -> Option<&str>;

    fn is_diff(&self) -> bool {
        false
    }

    fn diff_count_contexts(&self, _text: &str) -> Option<Vec<DiffCountFileContext>> {
        None
    }

    fn declared_tests(&self, _paths: &[String]) -> Option<HashMap<String, bool>> {
        None
    }

    fn editable(&self) -> bool;

    fn reason(&self) -> Option<&str> {
        None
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

    fn has_renderer(&self) -> bool {
        false
    }

    fn parse(
        &self,
        text: &str,
        line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> Document;

    fn render(&self, _source: &Document) -> Result<Option<Document>, String> {
        Ok(None)
    }

    fn highlight(&self, _text: &str) -> Option<Vec<Line>> {
        None
    }

    fn create_highlighter(
        &self,
        _text: &str,
        _seed_lines: Option<&[Line]>,
        _line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> Option<Box<dyn Highlighter>> {
        None
    }

    fn line_ending_provenance(&self, _text: &str) -> Option<Vec<Option<LineEndingProvenance>>> {
        None
    }

    fn save(
        &self,
        text: &str,
        line_endings: &[Option<LineEndingProvenance>],
        baseline: Option<&str>,
        options: Option<SaveOptions>,
    ) -> Result<String, String>;

    fn baseline_after_save(
        &self,
        _baseline: &str,
        current: &str,
        _options: Option<SaveOptions>,
    ) -> String {
        current.to_owned()
    }

    fn dirty_labels(&self, original: &str, current: &str) -> Option<Vec<String>> {
        let _ = (original, current);
        None
    }

    fn revert(
        &self,
        _original: &str,
        _current: &str,
        _cursor_line: usize,
        _scope: RevertScope,
        _line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> Option<RevertResult> {
        None
    }

    fn expand_context(
        &self,
        _current: &str,
        _baseline: &str,
        _cursor_line: usize,
        _up: Option<bool>,
    ) -> Option<ExpandResult> {
        None
    }

    fn expand_room(&self, _current: &str) -> Option<HashMap<usize, HunkRoom>> {
        None
    }

    fn policy(&self) -> Option<&dyn EditPolicy> {
        None
    }

    fn logical_end(&self, _lines: &[String], _row: usize) -> Option<usize> {
        None
    }

    fn pending_amend(&self, _baseline: &str, _current: &str) -> Option<PendingAmend> {
        None
    }

    fn path(&self) -> Option<&str> {
        None
    }

    fn blame_targets(&self, _text: &str, _baseline: &str) -> Option<Vec<Option<BlameTarget>>> {
        None
    }
}

/// Optional byte encoder and preview extent for [`file_source`].
#[derive(Clone, Default)]
pub struct FileSourceOptions {
    pub encode: Option<Arc<dyn Fn(&str) -> Result<Vec<u8>, String> + Send + Sync>>,
    pub render_extent: Option<RenderInputExtent>,
}

fn default_encoder_for(
    language: &dyn Language,
) -> Arc<dyn Fn(&str) -> Result<Vec<u8>, String> + Send + Sync> {
    let decoder = language.decoder_id();
    Arc::new(move |text: &str| match decoder {
        DecoderId::Utf8 => Ok(encode_utf8(text)),
        DecoderId::RawBytes => encode_raw_bytes(text),
    })
}

fn render_with_language(
    language: &dyn Language,
    source: &Document,
    file_name: Option<&str>,
    extent: Option<RenderInputExtent>,
) -> Result<Option<Document>, String> {
    if language.input_kind() != LanguageInputKind::Bytes && !language.has_renderer() {
        return Ok(None);
    }
    let Some(lines) = rendered_lines_for(language, &source.text, file_name, extent)? else {
        return Ok(None);
    };
    let mut out = source.clone();
    out.lines = lines;
    Ok(Some(out))
}

struct FileSource {
    path: String,
    label: String,
    language: Arc<dyn Language>,
    read_only_reason: Option<String>,
    encode: Arc<dyn Fn(&str) -> Result<Vec<u8>, String> + Send + Sync>,
    render_extent: Option<RenderInputExtent>,
}

impl EditableSource for FileSource {
    fn label(&self) -> Option<&str> {
        Some(&self.label)
    }

    fn editable(&self) -> bool {
        self.read_only_reason.is_none()
    }

    fn reason(&self) -> Option<&str> {
        self.read_only_reason.as_deref()
    }

    fn default_view_mode(&self) -> ViewMode {
        self.language.default_view_mode()
    }

    fn render_line_topology(&self) -> RenderLineTopology {
        self.language.render_line_topology()
    }

    fn allows_empty_input(&self) -> bool {
        self.language.allows_empty_input()
    }

    fn has_renderer(&self) -> bool {
        self.language.input_kind() == LanguageInputKind::Bytes || self.language.has_renderer()
    }

    fn parse(
        &self,
        text: &str,
        _line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> Document {
        self.language.parse_document(text, Some(&self.path), false)
    }

    fn render(&self, source: &Document) -> Result<Option<Document>, String> {
        render_with_language(
            self.language.as_ref(),
            source,
            Some(&self.path),
            self.render_extent,
        )
    }

    fn highlight(&self, text: &str) -> Option<Vec<Line>> {
        Some(self.language.highlight_lines(text, Some(&self.path), false))
    }

    fn create_highlighter(
        &self,
        text: &str,
        _seed_lines: Option<&[Line]>,
        _line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> Option<Box<dyn Highlighter>> {
        Some(self.language.create_highlighter(text, Some(&self.path)))
    }

    fn save(
        &self,
        text: &str,
        _line_endings: &[Option<LineEndingProvenance>],
        _baseline: Option<&str>,
        _options: Option<SaveOptions>,
    ) -> Result<String, String> {
        if let Some(ref reason) = self.read_only_reason {
            return Ok(reason.clone());
        }
        let bytes = (self.encode)(text)?;
        fs::write(&self.path, bytes).map_err(|e| e.to_string())?;
        Ok("Saved 1 file".to_owned())
    }

    fn dirty_labels(&self, original: &str, current: &str) -> Option<Vec<String>> {
        if original == current {
            Some(Vec::new())
        } else {
            Some(vec![self.label.clone()])
        }
    }

    fn revert(
        &self,
        original: &str,
        current: &str,
        cursor_line: usize,
        _scope: RevertScope,
        _line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> Option<RevertResult> {
        if original == current {
            return None;
        }
        let max_line = original.split('\n').count().saturating_sub(1);
        Some(RevertResult {
            text: original.to_owned(),
            cursor_line: cursor_line.min(max_line),
            line_endings: None,
        })
    }

    fn path(&self) -> Option<&str> {
        Some(&self.path)
    }

    fn blame_targets(&self, text: &str, _baseline: &str) -> Option<Vec<Option<BlameTarget>>> {
        if self.language.input_kind() != LanguageInputKind::Text {
            return None;
        }
        let encoded = (self.encode)(text).ok()?;
        let p = Path::new(&self.path);
        let cwd = p
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map_or_else(|| ".".to_owned(), |d| d.to_string_lossy().into_owned());
        let file_name = p
            .file_name()
            .map_or_else(|| self.path.clone(), |n| n.to_string_lossy().into_owned());
        let request = BlameRequest::File(FileBlameRequest {
            cwd,
            path: file_name,
            rev: None,
            contents: Some(encoded),
            object: None,
        });
        let line_count = text.split('\n').count();
        Some(
            (0..line_count)
                .map(|line| {
                    Some(BlameTarget {
                        request: request.clone(),
                        line,
                        text: None,
                    })
                })
                .collect(),
        )
    }
}

/// Build an [`EditableSource`] backed by a single on-disk file.
pub fn file_source(
    path: impl Into<String>,
    language: Option<Arc<dyn Language>>,
    options: FileSourceOptions,
) -> Box<dyn EditableSource> {
    let path = path.into();
    let language = language.unwrap_or_else(|| lookup_language_for_file(Some(&path)));
    let read_only_reason = language.read_only_reason().map(str::to_owned);
    let encode = options
        .encode
        .unwrap_or_else(|| default_encoder_for(language.as_ref()));
    let label = short_name(&path).to_owned();
    Box::new(FileSource {
        path,
        label,
        language,
        read_only_reason,
        encode,
        render_extent: options.render_extent,
    })
}

struct ReadOnlySource {
    reason: String,
    language: Arc<dyn Language>,
    file_name: Option<String>,
    render_extent: Option<RenderInputExtent>,
}

impl EditableSource for ReadOnlySource {
    fn label(&self) -> Option<&str> {
        None
    }

    fn editable(&self) -> bool {
        false
    }

    fn reason(&self) -> Option<&str> {
        Some(&self.reason)
    }

    fn default_view_mode(&self) -> ViewMode {
        self.language.default_view_mode()
    }

    fn render_line_topology(&self) -> RenderLineTopology {
        self.language.render_line_topology()
    }

    fn allows_empty_input(&self) -> bool {
        self.language.allows_empty_input()
    }

    fn has_renderer(&self) -> bool {
        self.language.input_kind() == LanguageInputKind::Bytes || self.language.has_renderer()
    }

    fn parse(
        &self,
        text: &str,
        _line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> Document {
        self.language
            .parse_document(text, self.file_name.as_deref(), false)
    }

    fn render(&self, source: &Document) -> Result<Option<Document>, String> {
        render_with_language(
            self.language.as_ref(),
            source,
            self.file_name.as_deref(),
            self.render_extent,
        )
    }

    fn save(
        &self,
        _text: &str,
        _line_endings: &[Option<LineEndingProvenance>],
        _baseline: Option<&str>,
        _options: Option<SaveOptions>,
    ) -> Result<String, String> {
        Ok(self.reason.clone())
    }
}

/// Build a read-only [`EditableSource`] for pipes or unbacked views.
pub fn readonly_source(
    reason: impl Into<String>,
    language: Option<Arc<dyn Language>>,
    file_name: Option<String>,
    render_extent: Option<RenderInputExtent>,
) -> Box<dyn EditableSource> {
    let language = language.unwrap_or_else(|| lookup_language_for_file(file_name.as_deref()));
    Box::new(ReadOnlySource {
        reason: reason.into(),
        language,
        file_name,
        render_extent,
    })
}

/// Extract the final filename component of `path` across `/` and `\` separators.
pub fn short_name(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
}
