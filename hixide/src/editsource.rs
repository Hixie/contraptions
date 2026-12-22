use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::decoder::{DecoderId, encode_raw_bytes, encode_utf8};
use crate::diff::{DiffHunk, DiffModel};
use crate::diffcounts::DiffCountFileContext;
use crate::languages::{
    Highlighter, Language, LanguageInputKind, RenderInputExtent, RenderLineTopology, basename_of,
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

    fn edit_start_at_revision(
        &self,
        lines: &[String],
        row: usize,
        _revision: Option<u64>,
    ) -> Option<usize> {
        self.edit_start(lines, row)
    }

    fn not_editable_message(&self, _lines: &[String], _row: usize) -> Option<String> {
        None
    }

    fn not_editable_message_at_revision(
        &self,
        lines: &[String],
        row: usize,
        _revision: Option<u64>,
    ) -> Option<String> {
        self.not_editable_message(lines, row)
    }

    fn region_kind(&self, lines: &[String], row: usize) -> Option<EditRegionKind>;

    fn region_kind_at_revision(
        &self,
        lines: &[String],
        row: usize,
        _revision: Option<u64>,
    ) -> Option<EditRegionKind> {
        self.region_kind(lines, row)
    }

    fn hunk_at(&self, _lines: &[String], _row: usize) -> Option<ParsedHunk> {
        None
    }

    fn has_utf8_bom(&self, _lines: &[String], _row: usize) -> Option<bool> {
        None
    }

    fn has_utf8_bom_at_revision(
        &self,
        lines: &[String],
        row: usize,
        _revision: Option<u64>,
    ) -> Option<bool> {
        self.has_utf8_bom(lines, row)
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

    fn supports_expand(&self) -> bool {
        false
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

    fn expand_room_at(&self, _current: &str, _hunk_header_line: usize) -> Option<HunkRoom> {
        None
    }

    fn diff_model(&self, _text: &str) -> Option<Arc<DiffModel>> {
        None
    }

    fn policy(&self) -> Option<&dyn EditPolicy> {
        None
    }

    fn logical_end(&self, _lines: &[String], _row: usize) -> Option<usize> {
        None
    }

    fn logical_end_at_revision(
        &self,
        lines: &[String],
        row: usize,
        _revision: Option<u64>,
    ) -> Option<usize> {
        self.logical_end(lines, row)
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

    fn blame_targets_for_lines(
        &self,
        text: &str,
        baseline: &str,
        doc_lines: &[usize],
    ) -> Vec<Option<BlameTarget>> {
        if doc_lines.is_empty() {
            return Vec::new();
        }
        let Some(all) = self.blame_targets(text, baseline) else {
            return vec![None; doc_lines.len()];
        };
        doc_lines
            .iter()
            .map(|&line| all.get(line).cloned().flatten())
            .collect()
    }
}

/// Encodes edited UTF-8 document text into on-disk file bytes.
pub type FileEncoder = Arc<dyn Fn(&str) -> Result<Vec<u8>, String> + Send + Sync>;

/// Optional byte encoder and preview extent for [`file_source`].
#[derive(Clone, Default)]
pub struct FileSourceOptions {
    pub encode: Option<FileEncoder>,
    pub render_extent: Option<RenderInputExtent>,
}

fn default_encoder_for(language: &dyn Language) -> FileEncoder {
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
    encode: FileEncoder,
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
        atomic_write_regular_file(Path::new(&self.path), &bytes)?;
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

    fn blame_targets(&self, text: &str, baseline: &str) -> Option<Vec<Option<BlameTarget>>> {
        if self.language.input_kind() != LanguageInputKind::Text {
            return None;
        }
        let line_count = text.as_bytes().iter().filter(|&&b| b == b'\n').count() + 1;
        let doc_lines: Vec<usize> = (0..line_count).collect();
        let targets = self.blame_targets_for_lines(text, baseline, &doc_lines);
        targets.first().and_then(Option::as_ref)?;
        Some(targets)
    }

    fn blame_targets_for_lines(
        &self,
        text: &str,
        _baseline: &str,
        doc_lines: &[usize],
    ) -> Vec<Option<BlameTarget>> {
        if doc_lines.is_empty() {
            return Vec::new();
        }
        if self.language.input_kind() != LanguageInputKind::Text {
            return vec![None; doc_lines.len()];
        }
        let line_count = text.as_bytes().iter().filter(|&&b| b == b'\n').count() + 1;
        if doc_lines.iter().all(|&line| line >= line_count) {
            return vec![None; doc_lines.len()];
        }
        let Ok(encoded) = (self.encode)(text) else {
            return vec![None; doc_lines.len()];
        };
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
        doc_lines
            .iter()
            .map(|&line| {
                (line < line_count).then(|| BlameTarget {
                    request: request.clone(),
                    line,
                    text: None,
                })
            })
            .collect()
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

pub(crate) fn atomic_write_regular_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if path
        .components()
        .any(|c| matches!(c, Component::Normal(s) if s == ".git"))
    {
        return Err(format!(
            "Refusing to overwrite Git internal path: {}",
            path.display()
        ));
    }
    let existing_perms = match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Refusing to write through symbolic link: {}",
                    path.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "Refusing to overwrite non-regular file: {}",
                    path.display()
                ));
            }
            Some(meta.permissions())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string()),
    };

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");

    static SEQ: AtomicU64 = AtomicU64::new(1);
    let pid = std::process::id();
    let mut temp_path = None;
    let mut temp_file = None;
    for _ in 0..64 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".hixide-save-{base_name}-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&candidate)
        {
            Ok(f) => {
                temp_path = Some(candidate);
                temp_file = Some(f);
                break;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    let (Some(tmp), Some(mut file)) = (temp_path, temp_file) else {
        return Err("Unable to allocate temporary file for atomic save.".to_owned());
    };

    let write_res = (|| -> Result<(), String> {
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.flush().map_err(|e| e.to_string())?;
        drop(file);
        if let Some(perms) = existing_perms {
            fs::set_permissions(&tmp, perms).map_err(|e| e.to_string())?;
        }
        fs::rename(&tmp, path).map_err(|e| e.to_string())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

/// Extract the final filename component of `path` across `/` and `\` separators.
pub fn short_name(path: &str) -> &str {
    basename_of(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::decode_utf8;
    use crate::keys::Key;
    use crate::session::{Session, SessionOptions};
    use std::os::unix::fs::symlink;

    #[test]
    fn file_source_saves_atomically_preserves_crlf_and_rejects_symlinks_and_git_paths() {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hixide-editsrc-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join(".git")).unwrap();
        let target = dir.join("win.txt");
        fs::write(&target, b"\xef\xbb\xbfold\r\n").unwrap();

        let decoded = decode_utf8(&fs::read(&target).unwrap()).unwrap();
        assert_eq!(decoded.text, "old\r\n");
        assert!(decoded.has_utf8_bom);
        let initial_text = decoded.text.clone();
        let src = file_source(
            target.to_string_lossy().into_owned(),
            None,
            FileSourceOptions {
                encode: Some(Arc::new(move |t| decoded.encode(t))),
                render_extent: None,
            },
        );
        assert_eq!(
            src.save("first\r\nsecond\r\n", &[], None, None).unwrap(),
            "Saved 1 file"
        );
        assert_eq!(fs::read(&target).unwrap(), b"\xef\xbb\xbffirst\r\nsecond\r\n");

        // Saving through Session preserves carriage-return line breaks across Enter and multi-line paste.
        let doc = src.parse(&initial_text, None);
        let mut sess = Session::new(
            doc,
            SessionOptions::default(),
            80,
            24,
            None,
            Some(src),
            None,
        );
        sess.handle_key(&Key::typed("e"), None);
        sess.handle_key(&Key::named("end"), None);
        sess.handle_key(
            &Key {
                name: "paste".to_owned(),
                text: Some(" one\ntwo".to_owned()),
                ..Key::default()
            },
            None,
        );
        sess.handle_key(&Key::named("enter"), None);
        sess.handle_key(&Key::typed("3"), None);
        sess.handle_key(&Key::named("f3"), None);
        assert_eq!(
            fs::read(&target).unwrap(),
            b"\xef\xbb\xbfold one\r\ntwo\r\n3\r\n"
        );

        let lf_target = dir.join("unix.txt");
        fs::write(&lf_target, b"old\n").unwrap();
        let lf_src = file_source(
            lf_target.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        assert_eq!(
            lf_src.save("first\nsecond\n", &[], None, None).unwrap(),
            "Saved 1 file"
        );
        assert_eq!(fs::read(&lf_target).unwrap(), b"first\nsecond\n");

        let link = dir.join("alias.txt");
        symlink(&target, &link).unwrap();
        let link_src = file_source(
            link.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        assert!(link_src.save("hijack\n", &[], None, None).is_err());

        let git_file = dir.join(".git").join("config");
        fs::write(&git_file, b"[core]\n").unwrap();
        let git_src = file_source(
            git_file.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        assert!(git_src.save("bad\n", &[], None, None).is_err());

        // Line-subset blame target resolution matches in-bounds rows and rejects out-of-bounds or binary sources.
        let all_targets = lf_src.blame_targets("first\nsecond", "first\nsecond").unwrap();
        assert_eq!(all_targets.len(), 2);
        assert!(!lf_src.supports_expand());
        assert_eq!(lf_src.expand_room_at("first\nsecond", 0), None);
        assert_eq!(lf_src.diff_model("first\nsecond"), None);

        let bin_src = file_source(
            dir.join("blob.bin").to_string_lossy().into_owned(),
            Some(crate::languages::binary::binary_language()),
            FileSourceOptions::default(),
        );
        assert_eq!(bin_src.blame_targets("abc", "abc"), None);

        let ro_src = readonly_source("pipe", None, None, None);
        assert!(!ro_src.supports_expand());
        assert_eq!(ro_src.diff_model("first\nsecond"), None);
        assert_eq!(ro_src.blame_targets("first\nsecond", "first\nsecond"), None);
        assert_eq!(lf_src.line_ending_provenance("first\nsecond"), None);
        assert_eq!(ro_src.line_ending_provenance("first\nsecond"), None);
        assert_eq!(
            lf_src.blame_targets_for_lines("first\nsecond", "first\nsecond", &[]),
            Vec::new()
        );
        assert_eq!(
            lf_src.blame_targets_for_lines("first\nsecond", "first\nsecond", &[1, 0, 2]),
            vec![all_targets[1].clone(), all_targets[0].clone(), None]
        );
        assert_eq!(
            lf_src.blame_targets_for_lines("first\nsecond", "first\nsecond", &[5, 9]),
            vec![None, None]
        );
        assert_eq!(
            bin_src.blame_targets_for_lines("abc", "abc", &[0, 1]),
            vec![None, None]
        );
        assert_eq!(
            ro_src.blame_targets_for_lines("first\nsecond", "first\nsecond", &[0]),
            vec![None]
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
