use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use crate::decoder::{DecodedLanguageSource, DecoderId, Utf8BinaryProbe};
use crate::display::glyph_for;
use crate::languages::classes::RecoloringHighlighter;
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageInputKind, LanguageMetadata,
    RenderInputExtent, RenderLineTopology, decode_with_decoder, lookup_language_by_name,
    lookup_language_for_file, lookup_language_for_source, rendered_lines_for,
};
use crate::model::{
    BlameRequest, BlameTarget, Document, FileBlameRequest, Line, StructureNode, TokenClass,
    ViewMode,
};

pub const BYTES_PER_LINE: usize = 16;
pub const MAX_BINARY_VIEW_BYTES: usize = 256 * 1024;

/// One directory entry surfaced in the interactive file picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
}

/// File opened through `FileGateway`, pairing decoded text with its language-backed operations.
pub struct OpenedFile {
    pub path: String,
    pub label: String,
    pub language: Arc<dyn Language>,
    pub decoded: DecodedLanguageSource,
    pub render_extent: RenderInputExtent,
    pub editable: bool,
    pub reason: Option<&'static str>,
    pub default_view_mode: ViewMode,
    pub render_line_topology: RenderLineTopology,
    pub allows_empty_input: bool,
    pub text: String,
}

impl OpenedFile {
    pub fn parse(&self, text: &str) -> Document {
        self.language.parse_document(text, Some(&self.path), false)
    }

    pub fn has_renderer(&self) -> bool {
        self.language.has_renderer()
    }

    pub fn render(&self, source: &Document) -> Result<Option<Document>, String> {
        let Some(lines) = rendered_lines_for(
            self.language.as_ref(),
            &source.text,
            Some(&self.path),
            Some(self.render_extent),
        )?
        else {
            return Ok(None);
        };
        let mut rendered = source.clone();
        rendered.lines = lines;
        Ok(Some(rendered))
    }

    pub fn highlight(&self, text: &str) -> Vec<Line> {
        self.language.highlight_lines(text, Some(&self.path), false)
    }

    pub fn create_highlighter(&self, text: &str) -> Box<dyn Highlighter> {
        self.language.create_highlighter(text, Some(&self.path))
    }

    pub fn dirty_labels(&self, original: &str, current: &str) -> Vec<String> {
        if original == current {
            Vec::new()
        } else {
            vec![self.label.clone()]
        }
    }

    pub fn blame_targets(&self, text: &str) -> Result<Option<Vec<BlameTarget>>, String> {
        if self.language.input_kind() != LanguageInputKind::Text {
            return Ok(None);
        }
        let encoded = self.decoded.encode(text)?;
        let request = BlameRequest::File(FileBlameRequest {
            cwd: parent_dir(&self.path),
            path: base_name(&self.path),
            rev: None,
            contents: Some(encoded),
            object: None,
        });
        let targets = text
            .split('\n')
            .enumerate()
            .map(|(line, _)| BlameTarget {
                request: request.clone(),
                line,
                text: None,
            })
            .collect();
        Ok(Some(targets))
    }

    pub fn revert(
        &self,
        original: &str,
        current: &str,
        cursor_line: usize,
    ) -> Option<(String, usize)> {
        if original == current {
            return None;
        }
        let max_line = original.split('\n').count().saturating_sub(1);
        Some((original.to_owned(), cursor_line.min(max_line)))
    }

    pub fn save(&self, text: &str) -> Result<String, String> {
        if let Some(reason) = self.reason {
            return Ok(reason.to_owned());
        }
        let bytes = self.decoded.encode(text)?;
        fs::write(&self.path, bytes).map_err(|e| e.to_string())?;
        Ok("Saved 1 file".to_owned())
    }
}

/// Filesystem port consumed by the interactive `C-x C-f` file picker.
pub trait FileGateway: Send + Sync {
    fn cwd(&self) -> String;
    fn list(&self, abs_dir: &str) -> Option<Vec<DirEntry>>;
    fn open(&self, abs_path: &str) -> Option<OpenedFile>;
    fn join(&self, dir: &str, segment: &str) -> String;
    fn parent(&self, path: &str) -> String;
    fn base(&self, path: &str) -> String;
}

/// Synchronous random-access handle for temporary input spooling.
pub trait SyncSpoolHandle: Send {
    fn write_sync(&mut self, bytes: &[u8]) -> Result<usize, String>;
    fn read_sync(&mut self, target: &mut [u8], position: u64) -> Result<Option<usize>, String>;
    fn close(&mut self) -> Result<(), String>;
}

/// Low-level I/O hooks injectable for testing `real_file_gateway_with_io`.
pub trait FileGatewayIo: Send + Sync {
    fn cwd(&self) -> Result<String, String>;
    fn make_temp_file_sync(&self, prefix: &str) -> Result<String, String>;
    fn open_spool_sync(&self, path: &str) -> Result<Box<dyn SyncSpoolHandle>, String>;
    fn remove_sync(&self, path: &str);
}

struct FileSpoolHandle {
    file: Option<fs::File>,
}

impl SyncSpoolHandle for FileSpoolHandle {
    fn write_sync(&mut self, bytes: &[u8]) -> Result<usize, String> {
        let Some(ref mut f) = self.file else {
            return Err("Spool handle already closed.".to_owned());
        };
        f.write(bytes).map_err(|e| e.to_string())
    }

    fn read_sync(&mut self, target: &mut [u8], position: u64) -> Result<Option<usize>, String> {
        let Some(ref f) = self.file else {
            return Err("Spool handle already closed.".to_owned());
        };
        let n = f.read_at(target, position).map_err(|e| e.to_string())?;
        Ok(if n == 0 { None } else { Some(n) })
    }

    fn close(&mut self) -> Result<(), String> {
        self.file = None;
        Ok(())
    }
}

struct DefaultFileGatewayIo;

impl FileGatewayIo for DefaultFileGatewayIo {
    fn cwd(&self) -> Result<String, String> {
        std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())
    }

    fn make_temp_file_sync(&self, prefix: &str) -> Result<String, String> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!("{prefix}{pid}-{seq}.tmp"));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&candidate)
            {
                Ok(_f) => return Ok(candidate.to_string_lossy().into_owned()),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("Unable to allocate temporary spool file.".to_owned())
    }

    fn open_spool_sync(&self, path: &str) -> Result<Box<dyn SyncSpoolHandle>, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| e.to_string())?;
        Ok(Box::new(FileSpoolHandle { file: Some(file) }))
    }

    fn remove_sync(&self, path: &str) {
        let _ = fs::remove_file(path);
    }
}

pub fn default_file_gateway_io() -> Arc<dyn FileGatewayIo> {
    static IO: OnceLock<Arc<dyn FileGatewayIo>> = OnceLock::new();
    IO.get_or_init(|| Arc::new(DefaultFileGatewayIo)).clone()
}

struct RealFileGateway {
    io: Arc<dyn FileGatewayIo>,
}

impl FileGateway for RealFileGateway {
    fn cwd(&self) -> String {
        self.io.cwd().unwrap_or_else(|_| ".".to_owned())
    }

    fn list(&self, abs_dir: &str) -> Option<Vec<DirEntry>> {
        let iter = fs::read_dir(abs_dir).ok()?;
        let mut entries = Vec::new();
        for item in iter {
            let entry = item.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let ft = entry.file_type().ok()?;
            let is_dir = if ft.is_dir() {
                true
            } else if ft.is_symlink() {
                fs::metadata(entry.path()).is_ok_and(|m| m.is_dir())
            } else {
                false
            };
            entries.push(DirEntry { name, is_dir });
        }
        Some(entries)
    }

    fn open(&self, abs_path: &str) -> Option<OpenedFile> {
        open_file_sync(abs_path, self.io.as_ref()).ok()
    }

    fn join(&self, dir: &str, segment: &str) -> String {
        normalize_joined(dir, segment)
    }

    fn parent(&self, path: &str) -> String {
        parent_dir(path)
    }

    fn base(&self, path: &str) -> String {
        base_name(path)
    }
}

/// Real disk-backed `FileGateway` using default OS file operations.
pub fn real_file_gateway() -> Box<dyn FileGateway> {
    real_file_gateway_with_io(default_file_gateway_io())
}

/// Real disk-backed `FileGateway` with custom spool and working-directory I/O hooks.
pub fn real_file_gateway_with_io(io: Arc<dyn FileGatewayIo>) -> Box<dyn FileGateway> {
    Box::new(RealFileGateway { io })
}

struct SpoolGuard<'a> {
    handle: Box<dyn SyncSpoolHandle>,
    path: String,
    io: &'a dyn FileGatewayIo,
}

impl Drop for SpoolGuard<'_> {
    fn drop(&mut self) {
        let _ = self.handle.close();
        self.io.remove_sync(&self.path);
    }
}

fn open_file_sync(path: &str, io: &dyn FileGatewayIo) -> Result<OpenedFile, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| e.to_string())?;
    let stat = file.metadata().map_err(|e| e.to_string())?;
    if !stat.is_file() {
        return Err("hixide: the file picker only opens regular files.".to_owned());
    }

    let filename_language = lookup_language_for_file(Some(path));
    let known_byte_language = if filename_language.input_kind() == LanguageInputKind::Bytes {
        Some(filename_language.clone())
    } else {
        None
    };
    let fallback_byte_lang = byte_fallback_language();
    let preview_byte_limit = match &known_byte_language {
        Some(lang) => lang.preview_byte_limit(),
        None => fallback_byte_lang.preview_byte_limit(),
    };
    let mut probe = if known_byte_language.is_none() {
        Some(Utf8BinaryProbe::new())
    } else {
        None
    };

    let mut prefix = vec![0u8; preview_byte_limit];
    let mut buffer = vec![0u8; 64 * 1024];
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut retained_bytes = 0usize;
    let mut prefix_length = 0usize;
    let mut total_bytes = 0usize;
    let mut remaining: Option<usize> = (stat.len() > 0).then_some(stat.len() as usize);
    let mut selected_byte_language = known_byte_language;
    let mut reached_eof = false;
    let mut spool: Option<SpoolGuard<'_>> = None;

    while remaining.is_none_or(|rem| rem > 0) {
        let max_read = remaining.map_or(buffer.len(), |rem| buffer.len().min(rem));
        let read = match file.read(&mut buffer[..max_read]) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        };
        if read == 0 {
            reached_eof = true;
            break;
        }
        if let Some(ref mut rem) = remaining {
            *rem -= read;
        }
        let bytes = &buffer[..read];
        let prefix_take = bytes.len().min(prefix.len() - prefix_length);
        if prefix_take > 0 {
            prefix[prefix_length..prefix_length + prefix_take]
                .copy_from_slice(&bytes[..prefix_take]);
            prefix_length += prefix_take;
        }
        total_bytes += bytes.len();

        if selected_byte_language.is_none()
            && let Some(ref mut p) = probe
            && p.write(bytes)
        {
            selected_byte_language = Some(fallback_byte_lang.clone());
            chunks.clear();
            retained_bytes = 0;
            spool = None;
        }

        if let Some(ref byte_lang) = selected_byte_language {
            if prefix_length >= byte_lang.preview_byte_limit() {
                break;
            }
        } else if spool.is_none() && retained_bytes + bytes.len() <= preview_byte_limit {
            chunks.push(bytes.to_vec());
            retained_bytes += bytes.len();
        } else {
            if spool.is_none() {
                let spool_path = io.make_temp_file_sync("hixide-input-")?;
                let mut handle = match io.open_spool_sync(&spool_path) {
                    Ok(h) => h,
                    Err(e) => {
                        io.remove_sync(&spool_path);
                        return Err(e);
                    }
                };
                let mut guard = SpoolGuard {
                    handle: {
                        for chunk in &chunks {
                            write_all_sync(handle.as_mut(), chunk)?;
                        }
                        handle
                    },
                    path: spool_path,
                    io,
                };
                chunks.clear();
                retained_bytes = 0;
                write_all_sync(guard.handle.as_mut(), bytes)?;
                spool = Some(guard);
            } else if let Some(ref mut guard) = spool {
                write_all_sync(guard.handle.as_mut(), bytes)?;
            }
        }
    }

    if selected_byte_language.is_none()
        && let Some(ref mut p) = probe
        && p.finish()
    {
        selected_byte_language = Some(fallback_byte_lang.clone());
        chunks.clear();
        spool = None;
    }

    if let Some(byte_lang) = selected_byte_language {
        let shown_length = prefix_length.min(byte_lang.preview_byte_limit());
        let current = file.metadata().map_err(|e| e.to_string())?;
        let reported_bytes = (current.len() > 0).then_some(current.len() as usize);
        let extent = binary_preview_extent(shown_length, total_bytes, reached_eof, reported_bytes);
        let decoded = decode_with_decoder(byte_lang.decoder_id(), &prefix[..shown_length])?;
        return Ok(build_opened_file(path, byte_lang, decoded, extent));
    }

    let bytes = if let Some(ref mut guard) = spool {
        read_all_sync(guard.handle.as_mut(), total_bytes)?
    } else {
        let mut all = Vec::with_capacity(total_bytes);
        for chunk in chunks {
            all.extend_from_slice(&chunk);
        }
        all
    };

    match decode_with_decoder(filename_language.decoder_id(), &bytes) {
        Ok(decoded) => {
            let lang = lookup_language_for_source(Some(path), &decoded.text);
            let extent = RenderInputExtent {
                byte_length: bytes.len(),
                complete: true,
            };
            Ok(build_opened_file(path, lang, decoded, extent))
        }
        Err(_) => {
            let decoded = decode_with_decoder(fallback_byte_lang.decoder_id(), &bytes)?;
            let extent = RenderInputExtent {
                byte_length: bytes.len(),
                complete: true,
            };
            Ok(build_opened_file(path, fallback_byte_lang, decoded, extent))
        }
    }
}

fn build_opened_file(
    path: &str,
    language: Arc<dyn Language>,
    decoded: DecodedLanguageSource,
    render_extent: RenderInputExtent,
) -> OpenedFile {
    let reason = language.read_only_reason();
    let text = decoded.text.clone();
    OpenedFile {
        path: path.to_owned(),
        label: short_name(path),
        editable: reason.is_none(),
        reason,
        default_view_mode: language.default_view_mode(),
        render_line_topology: language.render_line_topology(),
        allows_empty_input: language.allows_empty_input(),
        language,
        decoded,
        render_extent,
        text,
    }
}

fn read_all_sync(handle: &mut dyn SyncSpoolHandle, total_bytes: usize) -> Result<Vec<u8>, String> {
    let mut bytes = vec![0u8; total_bytes];
    let mut offset = 0usize;
    while offset < bytes.len() {
        let read = handle.read_sync(&mut bytes[offset..], offset as u64)?;
        let Some(n) = read.filter(|&n| n > 0) else {
            return Err(
                "hixide: temporary file ended before all input bytes were read.".to_owned(),
            );
        };
        offset += n;
    }
    Ok(bytes)
}

fn write_all_sync(handle: &mut dyn SyncSpoolHandle, bytes: &[u8]) -> Result<(), String> {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let written = handle.write_sync(&bytes[offset..])?;
        if written == 0 {
            return Err("hixide: temporary file accepted no bytes.".to_owned());
        }
        offset += written;
    }
    Ok(())
}

/// Compute `RenderInputExtent` for a bounded binary preview.
pub fn binary_preview_extent(
    shown_byte_length: usize,
    total_bytes_read: usize,
    reached_eof: bool,
    reported_byte_length: Option<usize>,
) -> RenderInputExtent {
    if reached_eof {
        return RenderInputExtent {
            byte_length: total_bytes_read,
            complete: true,
        };
    }
    if let Some(reported) = reported_byte_length
        && reported >= total_bytes_read
    {
        return RenderInputExtent {
            byte_length: reported,
            complete: true,
        };
    }
    RenderInputExtent {
        byte_length: shown_byte_length,
        complete: false,
    }
}

/// Format raw-byte string `raw` into canonical `hexdump -C` display lines.
pub fn render_binary_lines(raw: &str, extent: Option<RenderInputExtent>) -> Vec<Line> {
    let raw_bytes: Vec<u8> = raw.chars().map(|ch| ch as u8).collect();
    let shown_len = raw_bytes.len().min(MAX_BINARY_VIEW_BYTES);
    let shown = &raw_bytes[..shown_len];
    let ext = extent.unwrap_or(RenderInputExtent {
        byte_length: raw_bytes.len(),
        complete: true,
    });
    let byte_length = if ext.complete {
        ext.byte_length.max(raw_bytes.len())
    } else {
        shown.len()
    };

    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset < shown.len() {
        let len = BYTES_PER_LINE.min(shown.len() - offset);
        out.push(dump_byte_line(&shown[offset..offset + len], offset));
        offset += BYTES_PER_LINE;
    }
    if !ext.complete {
        out.push(Line::single_span(
            format!(
                "{:08x}  … preview stopped; total byte count unavailable …",
                shown.len()
            ),
            TokenClass::Plain,
        ));
        return out;
    }
    if byte_length > shown.len() {
        out.push(Line::single_span(
            format!(
                "{:08x}  … {} bytes omitted; use --plain for the complete dump …",
                shown.len(),
                byte_length - shown.len()
            ),
            TokenClass::Plain,
        ));
    }
    out.push(Line::single_span(
        format!("{byte_length:08x}"),
        TokenClass::Number,
    ));
    out
}

fn dump_byte_line(slice: &[u8], offset: usize) -> Line {
    let mut hex = String::with_capacity(49);
    for idx in 0..BYTES_PER_LINE {
        if idx == 8 {
            hex.push(' ');
        }
        if let Some(&b) = slice.get(idx) {
            hex.push_str(&format!("{b:02x}"));
        } else {
            hex.push_str("  ");
        }
        if idx + 1 < BYTES_PER_LINE {
            hex.push(' ');
        }
    }
    let mut characters = String::with_capacity(slice.len() * 3);
    for &b in slice {
        let ch = if (0x20..=0x7e).contains(&b) {
            char::from(b)
        } else if b <= 0x7f {
            glyph_for(char::from(b))
        } else {
            glyph_for('\u{0080}')
        };
        characters.push(ch);
    }
    Line::single_span(
        format!("{offset:08x}  {hex}  |{characters}|"),
        TokenClass::Plain,
    )
}

struct BinaryFallbackLanguage;

static BINARY_META: LanguageMetadata = LanguageMetadata {
    extensions: &[
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".ico", ".bmp", ".pdf", ".zip", ".gz", ".tar",
        ".wasm", ".o", ".a", ".so", ".dylib", ".exe", ".bin",
    ],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["binary"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for BinaryFallbackLanguage {
    fn id(&self) -> &str {
        "binary"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &BINARY_META
    }

    fn input_kind(&self) -> LanguageInputKind {
        LanguageInputKind::Bytes
    }

    fn decoder_id(&self) -> DecoderId {
        DecoderId::RawBytes
    }

    fn read_only_reason(&self) -> Option<&'static str> {
        Some("Binary files are read-only")
    }

    fn preview_byte_limit(&self) -> usize {
        MAX_BINARY_VIEW_BYTES
    }

    fn default_view_mode(&self) -> ViewMode {
        ViewMode::Rendered
    }

    fn render_line_topology(&self) -> RenderLineTopology {
        RenderLineTopology::Independent
    }

    fn allows_empty_input(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        Document::plain(text)
    }

    fn render_lines(
        &self,
        text: &str,
        _file_name: Option<&str>,
        extent: Option<RenderInputExtent>,
    ) -> Option<Vec<Line>> {
        Some(render_binary_lines(text, extent))
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        Box::new(RecoloringHighlighter::new(text, |s| {
            s.split('\n').map(Line::plain).collect()
        }))
    }

    fn hunk_structure(&self, _ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        Vec::new()
    }
}

fn byte_fallback_language() -> Arc<dyn Language> {
    if let Some(registered) = lookup_language_by_name("binary") {
        return registered;
    }
    static FALLBACK: OnceLock<Arc<dyn Language>> = OnceLock::new();
    FALLBACK
        .get_or_init(|| Arc::new(BinaryFallbackLanguage))
        .clone()
}

pub fn short_name(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(path)
        .to_owned()
}

fn normalize_joined(dir: &str, segment: &str) -> String {
    let combined = if dir.is_empty() {
        segment.to_owned()
    } else if segment.is_empty() {
        dir.to_owned()
    } else {
        format!("{dir}/{segment}")
    };
    normalize_posix_path(&combined)
}

fn normalize_posix_path(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let is_abs = path.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if let Some(&last) = stack.last()
                && last != ".."
            {
                stack.pop();
            } else if !is_abs {
                stack.push("..");
            }
        } else {
            stack.push(part);
        }
    }
    if is_abs {
        format!("/{}", stack.join("/"))
    } else if stack.is_empty() {
        ".".to_owned()
    } else {
        stack.join("/")
    }
}

fn parent_dir(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|p| {
            let s = p.to_string_lossy();
            if s.is_empty() { ".".to_owned() } else { s.into_owned() }
        })
        .unwrap_or_else(|| "/".to_owned())
}

fn base_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::fs::symlink;
    use std::sync::Mutex;

    struct TempDir {
        path: String,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "hixide-fg-test-{tag}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&p).expect("create temp dir");
            Self {
                path: p.to_string_lossy().into_owned(),
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn list_symlinks_paths_and_cwd_fallback() {
        let tmp = TempDir::new("list");
        let gw = real_file_gateway();
        fs::create_dir_all(gw.join(&tmp.path, "sub")).unwrap();
        fs::write(gw.join(&tmp.path, "a.ts"), "const a = 1;\n").unwrap();
        symlink(gw.join(&tmp.path, "sub"), gw.join(&tmp.path, "dirlink")).unwrap();
        symlink(gw.join(&tmp.path, "a.ts"), gw.join(&tmp.path, "filelink")).unwrap();
        symlink(gw.join(&tmp.path, "missing"), gw.join(&tmp.path, "broken")).unwrap();

        let entries = gw.list(&tmp.path).expect("list dir");
        let map: std::collections::HashMap<_, _> =
            entries.into_iter().map(|e| (e.name, e.is_dir)).collect();
        assert_eq!(map.get("sub"), Some(&true));
        assert_eq!(map.get("a.ts"), Some(&false));
        assert_eq!(map.get("dirlink"), Some(&true));
        assert_eq!(map.get("filelink"), Some(&false));
        assert_eq!(map.get("broken"), Some(&false));
        assert_eq!(gw.list(&gw.join(&tmp.path, "nonexistent")), None);

        assert_eq!(gw.join("/work/sub", ".."), "/work");
        assert_eq!(gw.parent("/work/sub/a.ts"), "/work/sub");
        assert_eq!(gw.base("/work/sub/a.ts"), "a.ts");

        struct FailCwdIo;
        impl FileGatewayIo for FailCwdIo {
            fn cwd(&self) -> Result<String, String> {
                Err("denied".into())
            }
            fn make_temp_file_sync(&self, p: &str) -> Result<String, String> {
                default_file_gateway_io().make_temp_file_sync(p)
            }
            fn open_spool_sync(&self, p: &str) -> Result<Box<dyn SyncSpoolHandle>, String> {
                default_file_gateway_io().open_spool_sync(p)
            }
            fn remove_sync(&self, p: &str) {
                default_file_gateway_io().remove_sync(p);
            }
        }
        assert_eq!(real_file_gateway_with_io(Arc::new(FailCwdIo)).cwd(), ".");
    }

    #[test]
    fn open_text_empty_binary_bounded_preview_spool_and_fifo() {
        let tmp = TempDir::new("open");
        let gw = real_file_gateway();

        let empty_path = gw.join(&tmp.path, "empty.txt");
        fs::write(&empty_path, b"").unwrap();
        let empty = gw.open(&empty_path).expect("open empty");
        assert_eq!(empty.text, "");
        assert!(empty.editable);

        let bin_path = gw.join(&tmp.path, "payload.data");
        fs::write(&bin_path, [0x41u8, 0x00, 0xff]).unwrap();
        let bin = gw.open(&bin_path).expect("open binary");
        assert!(!bin.editable);
        assert_eq!(bin.default_view_mode, ViewMode::Rendered);
        let rendered = bin.render(&bin.parse(&bin.text)).unwrap().unwrap();
        assert!(rendered.lines[0].text.ends_with("|A␀␦|"));
        assert_eq!(rendered.lines.last().unwrap().text, "00000003");

        let large_bin_path = gw.join(&tmp.path, "asset.bin");
        let mut large_bin = vec![0x41u8; MAX_BINARY_VIEW_BYTES + 16];
        large_bin[0] = 0x00;
        fs::write(&large_bin_path, &large_bin).unwrap();
        let opened_large_bin = gw.open(&large_bin_path).expect("open large bin");
        assert_eq!(opened_large_bin.text.chars().count(), MAX_BINARY_VIEW_BYTES);
        let rendered_large = opened_large_bin
            .render(&opened_large_bin.parse(&opened_large_bin.text))
            .unwrap()
            .unwrap();
        assert!(
            rendered_large.lines[rendered_large.lines.len() - 2]
                .text
                .contains("16 bytes omitted")
        );
        assert_eq!(rendered_large.lines.last().unwrap().text, "00040010");

        let trunc_path = gw.join(&tmp.path, "truncated.data");
        fs::write(&trunc_path, [0x41u8, 0xe2]).unwrap();
        let trunc = gw.open(&trunc_path).expect("open truncated utf8");
        assert!(!trunc.editable);

        let large_text_path = gw.join(&tmp.path, "large.txt");
        let expected_len = MAX_BINARY_VIEW_BYTES + 2 * 64 * 1024;
        fs::write(&large_text_path, vec![b'A'; expected_len]).unwrap();
        let recorded_spool: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        struct TrackingIo {
            spool: Arc<Mutex<Option<String>>>,
        }
        impl FileGatewayIo for TrackingIo {
            fn cwd(&self) -> Result<String, String> {
                default_file_gateway_io().cwd()
            }
            fn make_temp_file_sync(&self, prefix: &str) -> Result<String, String> {
                let p = default_file_gateway_io().make_temp_file_sync(prefix)?;
                *self.spool.lock().unwrap() = Some(p.clone());
                Ok(p)
            }
            fn open_spool_sync(&self, path: &str) -> Result<Box<dyn SyncSpoolHandle>, String> {
                default_file_gateway_io().open_spool_sync(path)
            }
            fn remove_sync(&self, path: &str) {
                default_file_gateway_io().remove_sync(path);
            }
        }
        let tracked_gw = real_file_gateway_with_io(Arc::new(TrackingIo {
            spool: recorded_spool.clone(),
        }));
        let spooled = tracked_gw.open(&large_text_path).expect("open spooled text");
        assert!(spooled.editable);
        assert_eq!(spooled.text.len(), expected_len);
        let spool_path = recorded_spool.lock().unwrap().clone().expect("used spool");
        assert!(!Path::new(&spool_path).exists());

        let fifo_path = gw.join(&tmp.path, "events.fifo");
        let c_fifo = CString::new(fifo_path.as_str()).unwrap();
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0);
        assert!(gw.open(&fifo_path).is_none());
    }
}
