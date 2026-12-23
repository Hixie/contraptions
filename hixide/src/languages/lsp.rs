use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;

use serde_json::{Value, json};

use crate::decoder::decode_utf8;
use crate::gitenv::WakePipe;
use crate::languages::{
    DefTarget, DiffOffsetMap, FileLocation, Semantics, SemanticsOptions, lookup_language_for_file,
    probe_is_binary,
};
use crate::lines::{compute_line_starts, line_index_of};
use crate::model::Line;

const MAX_LSP_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

/// Command specification for launching an external LSP server over stdio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspServerCommand {
    pub program: String,
    pub args: Vec<String>,
    pub lsp_language_id: String,
}

impl LspServerCommand {
    pub fn new(
        program: impl Into<String>,
        args: &[&str],
        lsp_language_id: impl Into<String>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            lsp_language_id: lsp_language_id.into(),
        }
    }
}

/// Ordered candidate language servers for a language identifier.
pub fn server_candidates_for_language(
    language_id: &str,
    file_name: Option<&str>,
) -> Vec<LspServerCommand> {
    let lower_ext = file_name
        .and_then(|f| Path::new(f).extension())
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    match language_id {
        "rust" => vec![LspServerCommand::new("rust-analyzer", &[], "rust")],
        "dart" => vec![LspServerCommand::new(
            "dart",
            &["language-server", "--protocol=lsp"],
            "dart",
        )],
        "pascal" => vec![LspServerCommand::new("pasls", &[], "pascal")],
        "c" => vec![LspServerCommand::new("clangd", &["--log=error"], "c")],
        "cpp" | "c++" | "c-family-header" => {
            vec![LspServerCommand::new("clangd", &["--log=error"], "cpp")]
        }
        "cuda" => vec![LspServerCommand::new("clangd", &["--log=error"], "cuda-cpp")],
        "swift" => vec![LspServerCommand::new("sourcekit-lsp", &[], "swift")],
        "go" => vec![LspServerCommand::new("gopls", &[], "go")],
        "python" => vec![
            LspServerCommand::new("pyright-langserver", &["--stdio"], "python"),
            LspServerCommand::new("pylsp", &[], "python"),
        ],
        "kotlin" => vec![LspServerCommand::new("kotlin-language-server", &[], "kotlin")],
        "perl" => vec![LspServerCommand::new("perlnavigator", &["--stdio"], "perl")],
        "typescript" | "ts" | "javascript" | "js" => {
            let lsp_lang = match lower_ext.as_deref() {
                Some("tsx") => "typescriptreact",
                Some("jsx") => "javascriptreact",
                Some("js" | "mjs" | "cjs") => "javascript",
                _ if matches!(language_id, "javascript" | "js") => "javascript",
                _ => "typescript",
            };
            vec![
                LspServerCommand::new("tsgo", &["--lsp", "--stdio"], lsp_lang),
                LspServerCommand::new("typescript-language-server", &["--stdio"], lsp_lang),
            ]
        }
        _ => Vec::new(),
    }
}

/// Resolve `program` against `PATH` (or directly when `program` contains a path separator).
pub fn resolve_executable(program: &str) -> Option<PathBuf> {
    let p = Path::new(program);
    if program.contains(std::path::MAIN_SEPARATOR) || program.contains('/') {
        return is_executable_file(p).then(|| p.to_path_buf());
    }
    let path_os = env::var_os("PATH")?;
    for dir in env::split_paths(&path_os) {
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Pick the first available server command on `PATH` for `language_id`, or `None`.
pub fn available_server_for_language(
    language_id: &str,
    file_name: Option<&str>,
) -> Option<LspServerCommand> {
    for mut candidate in server_candidates_for_language(language_id, file_name) {
        if let Some(resolved) = resolve_executable(&candidate.program) {
            candidate.program = resolved.to_string_lossy().into_owned();
            return Some(candidate);
        }
    }
    None
}

fn default_virtual_filename(language_id: &str) -> &'static str {
    match language_id {
        "rust" => "__hixide_virtual__.rs",
        "dart" => "__hixide_virtual__.dart",
        "pascal" => "__hixide_virtual__.pas",
        "c" => "__hixide_virtual__.c",
        "cpp" | "c++" => "__hixide_virtual__.cpp",
        "c-family-header" => "__hixide_virtual__.h",
        "cuda" => "__hixide_virtual__.cu",
        "swift" => "__hixide_virtual__.swift",
        "go" => "__hixide_virtual__.go",
        "python" => "__hixide_virtual__.py",
        "kotlin" => "__hixide_virtual__.kt",
        "perl" => "__hixide_virtual__.pl",
        "javascript" | "js" => "__hixide_virtual__.jsx",
        _ => "__hixide_virtual__.tsx",
    }
}

const PROJECT_MARKERS: &[&str] = &[
    "Cargo.toml",
    "deno.json",
    "deno.jsonc",
    "tsconfig.json",
    "package.json",
    "compile_commands.json",
    "go.mod",
    "pyproject.toml",
    "pubspec.yaml",
    "cpanfile",
    "Makefile.PL",
    "Build.PL",
    "dist.ini",
];

/// Walk upward from `cwd` to locate the enclosing `.git` root, falling back to the nearest
/// ancestor containing a project marker or `cwd` itself without climbing onto or past
/// `$HOME` or the system temporary directory.
pub fn discover_workspace_root(cwd: &str) -> PathBuf {
    let temp_boundary = env::temp_dir();
    let home_boundary = env::var_os("HOME").map(PathBuf::from);
    discover_workspace_root_with_boundaries(
        Path::new(cwd),
        &temp_boundary,
        home_boundary.as_deref(),
    )
}

pub(crate) fn is_workspace_stop_boundary(
    dir: &Path,
    home_dir: Option<&Path>,
    temp_dir: Option<&Path>,
) -> bool {
    let norm_dir = normalize_lexical(dir);
    let canonical_dir = fs::canonicalize(dir).ok();
    let matches_boundary = |boundary: &Path| -> bool {
        if dir == boundary || norm_dir == normalize_lexical(boundary) {
            return true;
        }
        if canonical_dir.as_deref() == Some(boundary) {
            return true;
        }
        if let Ok(canonical_boundary) = fs::canonicalize(boundary) {
            if dir == canonical_boundary || norm_dir == canonical_boundary {
                return true;
            }
            if canonical_dir.as_deref() == Some(canonical_boundary.as_path()) {
                return true;
            }
        }
        false
    };
    home_dir.is_some_and(matches_boundary) || temp_dir.is_some_and(matches_boundary)
}

fn discover_workspace_root_with_boundaries(
    start: &Path,
    temp_boundary: &Path,
    home_boundary: Option<&Path>,
) -> PathBuf {
    let mut dir = start;
    let mut fallback: Option<PathBuf> = None;
    for _ in 0..64 {
        if is_workspace_stop_boundary(dir, home_boundary, Some(temp_boundary)) {
            break;
        }
        if dir.join(".git").exists() {
            return dir.to_path_buf();
        }
        if fallback.is_none()
            && PROJECT_MARKERS
                .iter()
                .any(|marker| dir.join(marker).exists())
        {
            fallback = Some(dir.to_path_buf());
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        if parent == dir {
            break;
        }
        dir = parent;
    }
    fallback.unwrap_or_else(|| start.to_path_buf())
}

/// Normalize `.` and `..` path components lexically without accessing the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                out.push(comp.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::ParentDir | Component::CurDir) | None => {
                    if !has_root {
                        out.push("..");
                    }
                }
            },
            Component::Normal(seg) => out.push(seg),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Physical containment check: `child` must exist, must not traverse outside `parent`
/// lexically, and its canonical real path must reside inside `parent`'s canonical real path.
pub fn within_workspace(child: &Path, parent: &Path) -> bool {
    let Ok(real_parent) = fs::canonicalize(parent) else {
        return false;
    };
    let norm_child = normalize_lexical(child);
    let norm_parent = normalize_lexical(parent);
    if !norm_child.starts_with(&norm_parent) && !norm_child.starts_with(&real_parent) {
        return false;
    }
    let Ok(real_child) = fs::canonicalize(child) else {
        return false;
    };
    real_child.starts_with(&real_parent)
}

/// UTF-16 LSP position (`line` and `character` are 0-based).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

/// Convert a UTF-8 byte offset in `text` to an LSP UTF-16 `Position`.
pub fn utf8_offset_to_lsp_position(
    text: &str,
    line_starts: &[usize],
    byte_offset: usize,
) -> LspPosition {
    let mut clamped = byte_offset.min(text.len());
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    let line = line_index_of(line_starts, clamped);
    let line_start = line_starts.get(line).copied().unwrap_or(0);
    let utf16_col: usize = text[line_start..clamped]
        .chars()
        .map(char::len_utf16)
        .sum();
    LspPosition {
        line: line as u32,
        character: utf16_col as u32,
    }
}

/// Convert an LSP UTF-16 `Position` to a UTF-8 byte offset in `text`.
pub fn lsp_position_to_utf8_offset(
    text: &str,
    line_starts: &[usize],
    pos: LspPosition,
) -> usize {
    if line_starts.is_empty() {
        return 0;
    }
    let line = (pos.line as usize).min(line_starts.len() - 1);
    let line_start = line_starts[line];
    let raw_end = if line + 1 < line_starts.len() {
        line_starts[line + 1] - 1
    } else {
        text.len()
    };
    let line_slice = text[line_start..raw_end].trim_end_matches('\r');
    let target_utf16 = pos.character as usize;
    let mut utf16_acc = 0usize;
    for (byte_rel, ch) in line_slice.char_indices() {
        if utf16_acc >= target_utf16 {
            return line_start + byte_rel;
        }
        utf16_acc += ch.len_utf16();
    }
    line_start + line_slice.len()
}

/// Encode an absolute filesystem path into a `file://` URI.
pub fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut uri = String::with_capacity(7 + raw.len());
    uri.push_str("file://");
    if !raw.starts_with('/') {
        uri.push('/');
    }
    for &b in raw.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if unreserved {
            uri.push(char::from(b));
        } else {
            uri.push('%');
            uri.push(hex_upper(b >> 4));
            uri.push(hex_upper(b & 0x0f));
        }
    }
    uri
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => char::from(b'0' + nibble),
        _ => char::from(b'A' + (nibble - 10)),
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode a local `file://` URI back into a filesystem `PathBuf`, rejecting non-local authorities
/// and embedded NUL bytes.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let without_query = uri.split(['?', '#']).next().unwrap_or(uri);
    let rest = without_query.strip_prefix("file://")?;
    let path_part = if rest.starts_with('/') {
        rest.to_owned()
    } else if let Some((authority, tail)) = rest.split_once('/') {
        if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
            return None;
        }
        format!("/{tail}")
    } else {
        return None;
    };
    let bytes = path_part.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            decoded.push((hi << 4) | lo);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    if decoded.contains(&0) {
        return None;
    }
    let s = String::from_utf8(decoded).ok()?;
    Some(PathBuf::from(s))
}

/// Extract a concise, single-line type or signature from an LSP `Hover` JSON result.
pub fn clean_hover_result(hover: &Value) -> Option<String> {
    if hover.is_null() {
        return None;
    }
    let contents = hover.get("contents")?;
    let raw = extract_hover_markdown(contents)?;
    clean_markdown_hover_text(&raw)
}

fn extract_hover_markdown(contents: &Value) -> Option<String> {
    match contents {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => {
            if let Some(Value::String(val)) = map.get("value") {
                Some(val.clone())
            } else {
                None
            }
        }
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(s) = extract_hover_markdown(item)
                    && !s.trim().is_empty()
                {
                    parts.push(s);
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

fn clean_markdown_hover_text(markdown: &str) -> Option<String> {
    for line in markdown.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Type:") {
            let ty = rest.trim().trim_matches('`').trim();
            if let Some(clamped) = clamp_useful_type(ty) {
                return Some(clamped);
            }
        }
    }

    let mut fenced_blocks: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut current_block = Vec::new();

    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_fence {
                let joined = current_block.join(" ");
                if !joined.trim().is_empty() {
                    fenced_blocks.push(joined);
                }
                current_block.clear();
                in_fence = false;
            } else {
                in_fence = true;
            }
            continue;
        }
        if in_fence {
            current_block.push(trimmed);
        }
    }
    if in_fence && !current_block.is_empty() {
        fenced_blocks.push(current_block.join(" "));
    }

    if !fenced_blocks.is_empty() {
        let chosen = if fenced_blocks.len() >= 2
            && !fenced_blocks[0].contains(' ')
            && !fenced_blocks[0].contains(':')
            && !fenced_blocks[0].contains('(')
        {
            &fenced_blocks[1]
        } else {
            &fenced_blocks[0]
        };
        return clamp_useful_type(chosen);
    }

    let mut plain_parts = Vec::new();
    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "---" || trimmed == "***" {
            continue;
        }
        let without_heading = trimmed.trim_start_matches('#').trim();
        let unquoted = without_heading.replace('`', "");
        if !unquoted.is_empty() {
            plain_parts.push(unquoted);
        }
    }
    if plain_parts.is_empty() {
        return None;
    }
    clamp_useful_type(&plain_parts[0])
}

fn clamp_useful_type(raw: &str) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() || matches!(trimmed, "any" | "error" | "<unknown>") {
        return None;
    }
    let char_count = trimmed.chars().count();
    if char_count > 72 {
        let prefix: String = trimmed.chars().take(71).collect();
        Some(format!("{prefix}…"))
    } else {
        Some(trimmed.to_owned())
    }
}

/// Extract `(uri, start_position)` targets from an LSP `Location`, `Location[]`, or `LocationLink[]`.
pub fn parse_definition_locations(val: &Value) -> Vec<(String, LspPosition)> {
    let mut out = Vec::new();
    match val {
        Value::Null => {}
        Value::Object(_) => {
            if let Some(item) = parse_single_location(val) {
                out.push(item);
            }
        }
        Value::Array(arr) => {
            for entry in arr {
                if let Some(item) = parse_single_location(entry) {
                    out.push(item);
                }
            }
        }
        _ => {}
    }
    out
}

fn parse_single_location(entry: &Value) -> Option<(String, LspPosition)> {
    if let Some(uri) = entry.get("uri").and_then(Value::as_str) {
        let pos = parse_range_start(entry.get("range")?)?;
        return Some((uri.to_owned(), pos));
    }
    if let Some(target_uri) = entry.get("targetUri").and_then(Value::as_str) {
        let range = entry
            .get("targetSelectionRange")
            .or_else(|| entry.get("targetRange"))?;
        let pos = parse_range_start(range)?;
        return Some((target_uri.to_owned(), pos));
    }
    None
}

fn parse_range_start(range: &Value) -> Option<LspPosition> {
    let start = range.get("start")?;
    let line = start.get("line")?.as_u64()? as u32;
    let character = start.get("character")?.as_u64()? as u32;
    Some(LspPosition { line, character })
}

pub fn line_and_preview(content: &str, byte_offset: usize) -> (usize, usize, String) {
    let mut clamped = byte_offset.min(content.len());
    while clamped > 0 && !content.is_char_boundary(clamped) {
        clamped -= 1;
    }
    let line = content[..clamped].bytes().filter(|&b| b == b'\n').count();
    let start = content[..clamped].rfind('\n').map_or(0, |idx| idx + 1);
    let end = content[clamped..]
        .find('\n')
        .map_or(content.len(), |rel| clamped + rel);
    let col = content[start..clamped].chars().count();
    let trimmed = content[start..end].trim();
    let preview = if trimmed.chars().count() > 72 {
        let head: String = trimmed.chars().take(71).collect();
        format!("{head}…")
    } else {
        trimmed.to_owned()
    };
    (line, col, preview)
}

fn identifier_at(content: &str, byte_offset: usize) -> String {
    if byte_offset >= content.len() || !content.is_char_boundary(byte_offset) {
        return String::new();
    }
    let tail = &content[byte_offset..];
    let ident: String = tail
        .chars()
        .take_while(|&c| c.is_alphanumeric() || c == '_' || c == '$')
        .collect();
    if !ident.is_empty() {
        return ident;
    }
    let line_end = tail.find('\n').unwrap_or(tail.len());
    tail[..line_end]
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_owned()
}

fn write_rpc_message(stdin: &mut ChildStdin, payload: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    write!(stdin, "Content-Length: {}\r\n\r\n", body.len())?;
    stdin.write_all(&body)?;
    stdin.flush()
}

fn read_rpc_message(reader: &mut BufReader<ChildStdout>) -> std::io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();

    loop {
        header_line.clear();
        let n = reader.read_line(&mut header_line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        if let Some((name, val)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("Content-Length")
        {
            content_length = val.trim().parse::<usize>().ok();
        }
    }

    let len = content_length.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "Missing Content-Length")
    })?;
    if len > MAX_LSP_MESSAGE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "LSP Content-Length exceeds 32 MiB limit",
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let parsed: Value = serde_json::from_slice(&buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(parsed))
}

struct PendingReply {
    slot: Arc<Mutex<Option<Option<Value>>>>,
    ready: Arc<AtomicBool>,
    wake: Arc<WakePipe>,
}

impl PendingReply {
    fn deliver(&self, value: Option<Value>) {
        if let Ok(mut guard) = self.slot.lock() {
            *guard = Some(value);
        }
        self.ready.store(true, Ordering::Release);
        self.wake.wake();
    }
}

impl Drop for PendingReply {
    fn drop(&mut self) {
        if !self.ready.load(Ordering::Acquire) {
            if let Ok(mut guard) = self.slot.lock()
                && guard.is_none()
            {
                *guard = Some(None);
            }
            self.ready.store(true, Ordering::Release);
            self.wake.wake();
        }
    }
}

enum WorkerCmd {
    InitCompleted(bool),
    EnsureOpen {
        uri: String,
        language_id: String,
        text: String,
    },
    DidChange {
        uri: String,
        version: i32,
        text: String,
    },
    Request {
        method: &'static str,
        params: Value,
        reply: PendingReply,
    },
    ServerReply {
        id: Value,
        result: Value,
    },
}

type SharedWriteTx = Arc<Mutex<Option<mpsc::Sender<WorkerCmd>>>>;

fn send_shared_cmd(shared_tx: &SharedWriteTx, cmd: WorkerCmd) {
    let guard = shared_tx.lock().unwrap();
    if let Some(ref tx) = *guard {
        let _ = tx.send(cmd);
    }
}

struct WorkerHandle {
    write_tx: SharedWriteTx,
    child_slot: Arc<Mutex<Option<Child>>>,
    writer_join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl WorkerHandle {
    fn send(&self, cmd: WorkerCmd) -> bool {
        let guard = self.write_tx.lock().unwrap();
        guard.as_ref().is_some_and(|tx| tx.send(cmd).is_ok())
    }
}

struct SingleDocState {
    text: String,
    line_starts: Vec<usize>,
    version: i32,
}

enum DocumentBacking {
    Single {
        virtual_path: PathBuf,
        virtual_uri: String,
        state: Mutex<SingleDocState>,
    },
    Diff {
        diff_text: Mutex<Arc<str>>,
        maps: Arc<dyn DiffOffsetMap>,
    },
}

fn lsp_language_id_for_path(path: &Path, default_lang: &str) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("tsx") => "typescriptreact".to_owned(),
        Some("jsx") => "javascriptreact".to_owned(),
        Some("js" | "mjs" | "cjs") => "javascript".to_owned(),
        Some("ts" | "mts" | "cts") => "typescript".to_owned(),
        Some("rs") => "rust".to_owned(),
        Some("dart") => "dart".to_owned(),
        Some("pas" | "pp" | "dpr" | "lpr") => "pascal".to_owned(),
        Some("c") => "c".to_owned(),
        Some("h" | "hpp" | "hh" | "hxx" | "cc" | "cpp" | "cxx") => "cpp".to_owned(),
        Some("cu" | "cuh") => "cuda-cpp".to_owned(),
        Some("swift") => "swift".to_owned(),
        Some("go") => "go".to_owned(),
        Some("py" | "pyi") => "python".to_owned(),
        Some("kt" | "kts") => "kotlin".to_owned(),
        _ => default_lang.to_owned(),
    }
}

/// Universal background LSP JSON-RPC 2.0 semantic client over stdio.
pub struct LspSemantics {
    command: LspServerCommand,
    cwd: PathBuf,
    root: PathBuf,
    backing: DocumentBacking,
    worker: OnceLock<Option<WorkerHandle>>,
    disposed: Arc<AtomicBool>,
    dispose_wake: Option<Arc<WakePipe>>,
}

impl LspSemantics {
    /// Construct an LSP semantic client for a single document buffer with an explicit server command.
    pub fn with_command(
        command: LspServerCommand,
        text: &str,
        options: &SemanticsOptions,
    ) -> Self {
        let cwd = PathBuf::from(&options.cwd);
        let root = discover_workspace_root(&options.cwd);
        let virtual_path = match options.file_name.as_deref() {
            Some(f) if Path::new(f).is_absolute() => PathBuf::from(f),
            Some(f) => cwd.join(f),
            None => cwd.join(default_virtual_filename(&command.lsp_language_id)),
        };
        let virtual_uri = path_to_file_uri(&virtual_path);
        let line_starts = compute_line_starts(text);
        Self {
            command,
            cwd,
            root,
            backing: DocumentBacking::Single {
                virtual_path,
                virtual_uri,
                state: Mutex::new(SingleDocState {
                    text: text.to_owned(),
                    line_starts,
                    version: 1,
                }),
            },
            worker: OnceLock::new(),
            disposed: Arc::new(AtomicBool::new(false)),
            dispose_wake: WakePipe::new().ok().map(Arc::new),
        }
    }

    /// Construct a diff-mode LSP semantic client with an explicit server command.
    pub fn with_diff_command(
        command: LspServerCommand,
        diff_text: impl Into<Arc<str>>,
        maps: Arc<dyn DiffOffsetMap>,
        options: &SemanticsOptions,
    ) -> Option<Self> {
        let root = discover_workspace_root(&options.cwd);
        let has_in_root = maps
            .root_files()
            .iter()
            .any(|p| within_workspace(Path::new(p), &root));
        if !has_in_root {
            return None;
        }
        Some(Self {
            command,
            cwd: PathBuf::from(&options.cwd),
            root,
            backing: DocumentBacking::Diff {
                diff_text: Mutex::new(diff_text.into()),
                maps,
            },
            worker: OnceLock::new(),
            disposed: Arc::new(AtomicBool::new(false)),
            dispose_wake: WakePipe::new().ok().map(Arc::new),
        })
    }

    fn get_or_spawn_worker(&self) -> Option<&WorkerHandle> {
        if self.disposed.load(Ordering::Acquire) {
            return None;
        }
        let worker = self.worker.get_or_init(|| self.spawn_worker()).as_ref();
        if self.disposed.load(Ordering::Acquire) {
            self.shutdown_worker();
            return None;
        }
        worker
    }

    fn spawn_worker(&self) -> Option<WorkerHandle> {
        if self.disposed.load(Ordering::Acquire) {
            return None;
        }
        let resolved_prog = resolve_executable(&self.command.program)?;
        let mut chosen = self.command.clone();
        chosen.program = resolved_prog.to_string_lossy().into_owned();

        let (raw_tx, write_rx) = mpsc::channel::<WorkerCmd>();
        let write_tx: SharedWriteTx = Arc::new(Mutex::new(Some(raw_tx)));
        let reader_write_tx = Arc::clone(&write_tx);
        let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let slot_for_thread = Arc::clone(&child_slot);
        let disposed = Arc::clone(&self.disposed);
        let cwd = self.cwd.clone();
        let root_for_init = fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        let initial_open = match &self.backing {
            DocumentBacking::Single {
                virtual_uri, state, ..
            } => {
                let s = state.lock().unwrap();
                Some((
                    virtual_uri.clone(),
                    chosen.lsp_language_id.clone(),
                    s.version,
                    s.text.clone(),
                ))
            }
            DocumentBacking::Diff { .. } => None,
        };

        let writer_handle = thread::Builder::new()
            .name("hixide-lsp-writer".to_owned())
            .spawn(move || {
                if disposed.load(Ordering::Acquire) {
                    return;
                }
                let spawn_dir = if cwd.is_dir() {
                    cwd.as_path()
                } else {
                    Path::new(".")
                };
                let mut cmd_builder = Command::new(&chosen.program);
                cmd_builder
                    .args(&chosen.args)
                    .current_dir(spawn_dir)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt as _;
                    cmd_builder.process_group(0);
                }

                let mut child = match cmd_builder.spawn() {
                    Ok(c) => c,
                    Err(_) => return,
                };

                let Some(mut stdin) = child.stdin.take() else {
                    terminate_raw_child(&mut child);
                    return;
                };
                let Some(stdout) = child.stdout.take() else {
                    drop(stdin);
                    terminate_raw_child(&mut child);
                    return;
                };

                {
                    let mut guard = slot_for_thread.lock().unwrap();
                    if disposed.load(Ordering::Acquire) {
                        drop(stdin);
                        terminate_raw_child(&mut child);
                        return;
                    }
                    *guard = Some(child);
                }

                let init_id: u64 = 1;
                let mut next_id: u64 = 2;
                let pending: Arc<Mutex<HashMap<u64, PendingReply>>> =
                    Arc::new(Mutex::new(HashMap::new()));
                let pending_for_reader = Arc::clone(&pending);

                let _ = thread::Builder::new()
                    .name("hixide-lsp-reader".to_owned())
                    .spawn(move || {
                        let mut reader = BufReader::new(stdout);
                        while let Ok(Some(msg)) = read_rpc_message(&mut reader) {
                            let has_method = msg.get("method").and_then(Value::as_str);
                            let id_field = msg.get("id");
                            if let (Some(method), Some(req_id)) = (has_method, id_field) {
                                let result = if method == "workspace/configuration" {
                                    let count = msg
                                        .get("params")
                                        .and_then(|p| p.get("items"))
                                        .and_then(Value::as_array)
                                        .map_or(1, Vec::len);
                                    Value::Array(vec![Value::Null; count])
                                } else {
                                    Value::Null
                                };
                                send_shared_cmd(
                                    &reader_write_tx,
                                    WorkerCmd::ServerReply {
                                        id: req_id.clone(),
                                        result,
                                    },
                                );
                                continue;
                            }
                            if has_method.is_none()
                                && let Some(id_num) = id_field.and_then(Value::as_u64)
                            {
                                if id_num == init_id {
                                    let ok = msg.get("error").is_none() && msg.get("result").is_some();
                                    send_shared_cmd(&reader_write_tx, WorkerCmd::InitCompleted(ok));
                                    continue;
                                }
                                let waiter = pending_for_reader.lock().unwrap().remove(&id_num);
                                if let Some(waiter) = waiter {
                                    let res = if msg.get("error").is_some() {
                                        None
                                    } else {
                                        msg.get("result").cloned()
                                    };
                                    waiter.deliver(res);
                                }
                            }
                        }
                        send_shared_cmd(&reader_write_tx, WorkerCmd::InitCompleted(false));
                        pending_for_reader.lock().unwrap().clear();
                    });

                let root_uri = path_to_file_uri(&root_for_init);
                let root_name = root_for_init
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("workspace");

                let init_req = json!({
                    "jsonrpc": "2.0",
                    "id": init_id,
                    "method": "initialize",
                    "params": {
                        "processId": std::process::id(),
                        "rootUri": root_uri,
                        "workspaceFolders": [{
                            "uri": root_uri,
                            "name": root_name,
                        }],
                        "capabilities": {
                            "general": {
                                "positionEncodings": ["utf-16"]
                            },
                            "textDocument": {
                                "hover": {
                                    "contentFormat": ["markdown", "plaintext"]
                                },
                                "definition": {
                                    "linkSupport": true
                                }
                            }
                        }
                    }
                });

                if disposed.load(Ordering::Acquire)
                    || write_rpc_message(&mut stdin, &init_req).is_err()
                {
                    drop(stdin);
                    pending.lock().unwrap().clear();
                    terminate_child(&slot_for_thread);
                    return;
                }

                let mut deferred_cmds: Vec<WorkerCmd> = Vec::new();
                let init_ok = wait_for_init(&write_rx, &disposed, &mut stdin, &mut deferred_cmds);
                if !init_ok || disposed.load(Ordering::Acquire) {
                    drop(stdin);
                    pending.lock().unwrap().clear();
                    terminate_child(&slot_for_thread);
                    return;
                }

                let initialized_notif = json!({
                    "jsonrpc": "2.0",
                    "method": "initialized",
                    "params": {}
                });
                if write_rpc_message(&mut stdin, &initialized_notif).is_err() {
                    drop(stdin);
                    pending.lock().unwrap().clear();
                    terminate_child(&slot_for_thread);
                    return;
                }

                let mut opened_docs: HashMap<String, (i32, String)> = HashMap::new();
                if let Some((uri, lang_id, version, text)) = initial_open {
                    if disposed.load(Ordering::Acquire) {
                        drop(stdin);
                        pending.lock().unwrap().clear();
                        terminate_child(&slot_for_thread);
                        return;
                    }
                    let did_open = json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/didOpen",
                        "params": {
                            "textDocument": {
                                "uri": uri,
                                "languageId": lang_id,
                                "version": version,
                                "text": text,
                            }
                        }
                    });
                    if write_rpc_message(&mut stdin, &did_open).is_err() {
                        drop(stdin);
                        pending.lock().unwrap().clear();
                        terminate_child(&slot_for_thread);
                        return;
                    }
                    opened_docs.insert(uri, (version, text));
                }

                for cmd in deferred_cmds {
                    if disposed.load(Ordering::Acquire)
                        || !handle_worker_cmd(
                            cmd,
                            &mut stdin,
                            &mut next_id,
                            &pending,
                            &mut opened_docs,
                        )
                    {
                        drop(stdin);
                        pending.lock().unwrap().clear();
                        terminate_child(&slot_for_thread);
                        return;
                    }
                }

                while let Ok(cmd) = write_rx.recv() {
                    if disposed.load(Ordering::Acquire)
                        || !handle_worker_cmd(
                            cmd,
                            &mut stdin,
                            &mut next_id,
                            &pending,
                            &mut opened_docs,
                        )
                    {
                        break;
                    }
                }

                drop(stdin);
                pending.lock().unwrap().clear();
                terminate_child(&slot_for_thread);
            })
            .ok()?;

        Some(WorkerHandle {
            write_tx,
            child_slot,
            writer_join: Mutex::new(Some(writer_handle)),
        })
    }

    fn read_workspace_file(&self, path: &Path) -> Option<(String, Vec<usize>)> {
        if within_workspace(path, &self.root) {
            load_utf8_source_file(path)
        } else {
            None
        }
    }

    fn locate_query(&self, offset: usize) -> Option<(String, LspPosition)> {
        match &self.backing {
            DocumentBacking::Single {
                virtual_uri, state, ..
            } => {
                let s = state.lock().unwrap();
                if offset >= s.text.len() {
                    return None;
                }
                let pos = utf8_offset_to_lsp_position(&s.text, &s.line_starts, offset);
                Some((virtual_uri.clone(), pos))
            }
            DocumentBacking::Diff { maps, .. } => {
                let FileLocation {
                    path,
                    offset: file_offset,
                } = maps.to_file(offset)?;
                let file_path = Path::new(&path);
                let (content, starts) = self.read_workspace_file(file_path)?;
                if file_offset >= content.len() {
                    return None;
                }
                let uri = path_to_file_uri(file_path);
                let lang_id = lsp_language_id_for_path(file_path, &self.command.lsp_language_id);
                let pos = utf8_offset_to_lsp_position(&content, &starts, file_offset);
                if let Some(worker) = self.get_or_spawn_worker() {
                    let _ = worker.send(WorkerCmd::EnsureOpen {
                        uri: uri.clone(),
                        language_id: lang_id,
                        text: content,
                    });
                }
                Some((uri, pos))
            }
        }
    }

    fn send_request(&self, method: &'static str, params: Value) -> Option<Value> {
        if self.disposed.load(Ordering::Acquire) || crate::pager::has_pending_termination_signal() {
            return None;
        }
        let worker = self.get_or_spawn_worker()?;
        let wake = Arc::new(WakePipe::new().ok()?);
        let slot: Arc<Mutex<Option<Option<Value>>>> = Arc::new(Mutex::new(None));
        let ready = Arc::new(AtomicBool::new(false));
        let pending_reply = PendingReply {
            slot: Arc::clone(&slot),
            ready: Arc::clone(&ready),
            wake: Arc::clone(&wake),
        };
        if !worker.send(WorkerCmd::Request {
            method,
            params,
            reply: pending_reply,
        }) {
            return None;
        }

        while !ready.load(Ordering::Acquire) {
            if self.disposed.load(Ordering::Acquire)
                || crate::pager::has_pending_termination_signal()
            {
                return None;
            }
            let mut pfds = Vec::with_capacity(3);
            pfds.push(libc::pollfd {
                fd: wake.read_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            if let Some(ref dw) = self.dispose_wake {
                pfds.push(libc::pollfd {
                    fd: dw.read_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            if let Some(sig_fd) = crate::pager::termination_signal_pipe_read_fd() {
                pfds.push(libc::pollfd {
                    fd: sig_fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            if ready.load(Ordering::Acquire) {
                break;
            }
            if self.disposed.load(Ordering::Acquire)
                || crate::pager::has_pending_termination_signal()
            {
                return None;
            }
        }
        slot.lock().unwrap().take().flatten()
    }

    fn matches_single_virtual_path(&self, target_path: &Path) -> bool {
        let DocumentBacking::Single { virtual_path, .. } = &self.backing else {
            return false;
        };
        if target_path == virtual_path {
            return true;
        }
        if normalize_lexical(target_path) == normalize_lexical(virtual_path) {
            return true;
        }
        if let (Ok(a), Ok(b)) = (fs::canonicalize(target_path), fs::canonicalize(virtual_path)) {
            return a == b;
        }
        false
    }

    fn shutdown_worker(&self) {
        let was_disposed = self.disposed.swap(true, Ordering::AcqRel);
        if !was_disposed
            && let Some(ref dw) = self.dispose_wake
        {
            dw.wake();
        }
        if let Some(worker) = self.worker.get_or_init(|| None) {
            let dropped_tx = worker.write_tx.lock().unwrap().take();
            drop(dropped_tx);
            terminate_child(&worker.child_slot);
            let mut join_guard = worker.writer_join.lock().unwrap();
            if let Some(handle) = join_guard.take() {
                let _ = handle.join();
            }
            terminate_child(&worker.child_slot);
        }
    }
}

fn wait_for_init(
    write_rx: &mpsc::Receiver<WorkerCmd>,
    disposed: &AtomicBool,
    stdin: &mut ChildStdin,
    deferred: &mut Vec<WorkerCmd>,
) -> bool {
    while let Ok(cmd) = write_rx.recv() {
        if disposed.load(Ordering::Acquire) {
            return false;
        }
        match cmd {
            WorkerCmd::InitCompleted(ok) => return ok,
            WorkerCmd::ServerReply { id, result } => {
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                });
                if write_rpc_message(stdin, &reply).is_err() {
                    return false;
                }
            }
            other => deferred.push(other),
        }
    }
    false
}

fn handle_worker_cmd(
    cmd: WorkerCmd,
    stdin: &mut ChildStdin,
    next_id: &mut u64,
    pending: &Arc<Mutex<HashMap<u64, PendingReply>>>,
    opened_docs: &mut HashMap<String, (i32, String)>,
) -> bool {
    match cmd {
        WorkerCmd::InitCompleted(_) => true,
        WorkerCmd::ServerReply { id, result } => {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            });
            write_rpc_message(stdin, &reply).is_ok()
        }
        WorkerCmd::EnsureOpen {
            uri,
            language_id,
            text,
        } => {
            if let Some((version, prev_text)) = opened_docs.get_mut(&uri) {
                if *prev_text != text {
                    *version += 1;
                    *prev_text = text.clone();
                    let did_change = json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/didChange",
                        "params": {
                            "textDocument": {
                                "uri": uri,
                                "version": *version,
                            },
                            "contentChanges": [{ "text": text }],
                        }
                    });
                    if write_rpc_message(stdin, &did_change).is_err() {
                        return false;
                    }
                }
            } else {
                let did_open = json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/didOpen",
                    "params": {
                        "textDocument": {
                            "uri": uri,
                            "languageId": language_id,
                            "version": 1,
                            "text": text,
                        }
                    }
                });
                if write_rpc_message(stdin, &did_open).is_err() {
                    return false;
                }
                opened_docs.insert(uri, (1, text));
            }
            true
        }
        WorkerCmd::DidChange { uri, version, text } => {
            if let Some((v, prev)) = opened_docs.get_mut(&uri) {
                *v = version;
                *prev = text.clone();
                let did_change = json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/didChange",
                    "params": {
                        "textDocument": {
                            "uri": uri,
                            "version": version,
                        },
                        "contentChanges": [{ "text": text }],
                    }
                });
                if write_rpc_message(stdin, &did_change).is_err() {
                    return false;
                }
            }
            true
        }
        WorkerCmd::Request {
            method,
            params,
            reply,
        } => {
            let id = *next_id;
            *next_id += 1;
            pending.lock().unwrap().insert(id, reply);
            let req = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            });
            if write_rpc_message(stdin, &req).is_err() {
                pending.lock().unwrap().remove(&id);
                return false;
            }
            true
        }
    }
}

fn terminate_raw_child(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            unsafe {
                let _ = libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn terminate_child(slot: &Arc<Mutex<Option<Child>>>) {
    let child = slot.lock().unwrap().take();
    if let Some(mut c) = child {
        terminate_raw_child(&mut c);
    }
}

fn load_utf8_source_file(path: &Path) -> Option<(String, Vec<usize>)> {
    if !fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let selected = lookup_language_for_file(path.to_str());
    if selected.read_only_reason().is_some() {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if probe_is_binary(&bytes) {
        return None;
    }
    let decoded = decode_utf8(&bytes).ok()?;
    let starts = compute_line_starts(&decoded.text);
    Some((decoded.text, starts))
}

fn map_file_offset_into_diff(
    maps: &dyn DiffOffsetMap,
    target_path: &Path,
    file_offset: usize,
) -> Option<usize> {
    let target_str = target_path.to_string_lossy();
    if let Some(off) = maps.from_file(&target_str, file_offset) {
        return Some(off);
    }
    let real_target = fs::canonicalize(target_path).ok()?;
    for root_file in maps.root_files() {
        if let Ok(real_root) = fs::canonicalize(&root_file)
            && real_root == real_target
            && let Some(off) = maps.from_file(&root_file, file_offset)
        {
            return Some(off);
        }
    }
    None
}

impl Semantics for LspSemantics {
    fn type_at(&self, offset: usize) -> Option<String> {
        let (uri, pos) = self.locate_query(offset)?;
        let result = self.send_request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character },
            }),
        )?;
        clean_hover_result(&result)
    }

    fn definition_of(&self, offset: usize) -> Vec<DefTarget> {
        let Some((uri, pos)) = self.locate_query(offset) else {
            return Vec::new();
        };
        let Some(result) = self.send_request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character },
            }),
        ) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        for (target_uri, target_pos) in parse_definition_locations(&result) {
            let Some(target_path) = file_uri_to_path(&target_uri) else {
                continue;
            };

            if self.matches_single_virtual_path(&target_path)
                && let DocumentBacking::Single { state, .. } = &self.backing
            {
                let s = state.lock().unwrap();
                let blob_offset = lsp_position_to_utf8_offset(&s.text, &s.line_starts, target_pos);
                let name = identifier_at(&s.text, blob_offset);
                let (line, col, preview) = line_and_preview(&s.text, blob_offset);
                out.push(DefTarget {
                    name,
                    blob_offset: Some(blob_offset),
                    file_path: None,
                    file_offset: None,
                    line,
                    col: Some(col),
                    preview,
                });
                continue;
            }

            let Some((content, starts)) = self.read_workspace_file(&target_path) else {
                continue;
            };
            let file_offset = lsp_position_to_utf8_offset(&content, &starts, target_pos);
            let name = identifier_at(&content, file_offset);
            let target_path_str = target_path.to_string_lossy().into_owned();

            if let DocumentBacking::Diff {
                diff_text, maps, ..
            } = &self.backing
                && let Some(blob_offset) =
                    map_file_offset_into_diff(maps.as_ref(), &target_path, file_offset)
            {
                let current_diff = diff_text.lock().unwrap();
                let (line, col, preview) = line_and_preview(&current_diff, blob_offset);
                out.push(DefTarget {
                    name,
                    blob_offset: Some(blob_offset),
                    file_path: None,
                    file_offset: None,
                    line,
                    col: Some(col),
                    preview,
                });
                continue;
            }

            let (line, col, preview) = line_and_preview(&content, file_offset);
            out.push(DefTarget {
                name,
                blob_offset: None,
                file_path: Some(target_path_str),
                file_offset: Some(file_offset),
                line,
                col: Some(col),
                preview,
            });
        }
        out
    }

    fn file_lines(&self, file_path: &str) -> Option<Vec<Line>> {
        let path = Path::new(file_path);
        let (content, _) = self.read_workspace_file(path)?;
        let lang = lookup_language_for_file(Some(file_path));
        Some(lang.parse_document(&content, Some(file_path), false).lines)
    }

    fn prewarm(&self) {
        if self.disposed.load(Ordering::Acquire) {
            return;
        }
        let _ = self.get_or_spawn_worker();
    }

    fn notify_text_changed(&self, new_text: &str) {
        match &self.backing {
            DocumentBacking::Single {
                virtual_uri, state, ..
            } => {
                let version = {
                    let mut s = state.lock().unwrap();
                    if s.text == new_text {
                        return;
                    }
                    s.text = new_text.to_owned();
                    s.line_starts = compute_line_starts(new_text);
                    s.version += 1;
                    s.version
                };
                if let Some(Some(worker)) = self.worker.get() {
                    let _ = worker.send(WorkerCmd::DidChange {
                        uri: virtual_uri.clone(),
                        version,
                        text: new_text.to_owned(),
                    });
                }
            }
            DocumentBacking::Diff { diff_text, .. } => {
                let mut current = diff_text.lock().unwrap();
                if current.as_ref() != new_text {
                    *current = Arc::from(new_text);
                }
            }
        }
    }

    fn is_external_rpc(&self) -> bool {
        true
    }

    fn dispose(&self) {
        self.shutdown_worker();
    }
}

impl Drop for LspSemantics {
    fn drop(&mut self) {
        self.shutdown_worker();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "hixide-lsp-test-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn utf16_utf8_round_trip_across_emoji_and_multibyte_chars() {
        let text = "const prefix = \"😀\";\nconst x = \"café 😀\" + target;\n";
        let starts = compute_line_starts(text);
        let target_offset = text.find("target").unwrap();

        let pos = utf8_offset_to_lsp_position(text, &starts, target_offset);
        assert_eq!(pos.line, 1);
        // Line 1: `const x = "café 😀" + `
        // `const x = "caf` (14) + `é` (1 UTF-16) + ` ` (1) + `😀` (2 UTF-16) + `" + ` (4) = 22
        assert_eq!(pos.character, 22);

        let round_trip = lsp_position_to_utf8_offset(text, &starts, pos);
        assert_eq!(round_trip, target_offset);

        // Positive vs negative: a BMP-only offset on line 0 produces a different line and column.
        let line0_pos = utf8_offset_to_lsp_position(text, &starts, 6);
        assert_eq!(line0_pos, LspPosition { line: 0, character: 6 });
        assert_ne!(line0_pos, pos);
    }

    #[test]
    fn file_uri_round_trips_percent_encoded_paths() {
        let original = Path::new("/tmp/my workspace/sub#dir/file name.ts");
        let uri = path_to_file_uri(original);
        assert!(uri.starts_with("file:///tmp/my%20workspace/"));
        assert!(!uri.contains(' '));
        assert!(!uri.contains('#'));
        let decoded = file_uri_to_path(&uri).unwrap();
        assert_eq!(decoded, original);
        assert_eq!(file_uri_to_path("https://example.com/a.ts"), None);
        assert_eq!(file_uri_to_path("file://remote.host/tmp/a.ts"), None);
        assert_eq!(
            file_uri_to_path("file://localhost/tmp/a.ts?x=1#L2"),
            Some(PathBuf::from("/tmp/a.ts"))
        );
        assert_eq!(file_uri_to_path("file:///tmp/bad%00name.ts"), None);
        assert_eq!(
            normalize_lexical(Path::new("../foo/./bar/..")),
            PathBuf::from("../foo")
        );
        assert_eq!(normalize_lexical(Path::new("..")), PathBuf::from(".."));
        assert_eq!(normalize_lexical(Path::new("")), PathBuf::from("."));
    }

    #[test]
    fn clean_hover_strips_code_fences_and_ignores_useless_types() {
        let fenced = json!({
            "contents": {
                "kind": "markdown",
                "value": "```typescript\nconst count: number\n```\n---\nDocumentation text"
            }
        });
        assert_eq!(
            clean_hover_result(&fenced),
            Some("const count: number".to_owned())
        );

        let clangd_style = json!({
            "contents": {
                "kind": "markdown",
                "value": "### variable `total`\n\n---\nType: `unsigned long`\n\n---\n```c\nunsigned long total\n```"
            }
        });
        assert_eq!(
            clean_hover_result(&clangd_style),
            Some("unsigned long".to_owned())
        );

        let useless = json!({
            "contents": "```ts\nany\n```"
        });
        assert_eq!(clean_hover_result(&useless), None);
        assert_eq!(clean_hover_result(&Value::Null), None);
    }

    #[test]
    fn server_table_maps_supported_languages() {
        assert_eq!(
            server_candidates_for_language("rust", None)[0].program,
            "rust-analyzer"
        );
        assert_eq!(
            server_candidates_for_language("dart", None)[0].args,
            vec!["language-server", "--protocol=lsp"]
        );
        assert_eq!(
            server_candidates_for_language("pascal", None)[0].program,
            "pasls"
        );
        assert_eq!(
            server_candidates_for_language("c", None)[0].program,
            "clangd"
        );
        assert_eq!(
            server_candidates_for_language("cpp", None)[0].program,
            "clangd"
        );
        assert_eq!(
            server_candidates_for_language("cuda", None)[0].program,
            "clangd"
        );
        assert_eq!(
            server_candidates_for_language("swift", None)[0].program,
            "sourcekit-lsp"
        );
        assert_eq!(
            server_candidates_for_language("go", None)[0].program,
            "gopls"
        );
        assert_eq!(
            server_candidates_for_language("python", None)[0].program,
            "pyright-langserver"
        );
        assert_eq!(
            server_candidates_for_language("kotlin", None)[0].program,
            "kotlin-language-server"
        );
        assert_eq!(
            server_candidates_for_language("perl", None)[0].program,
            "perlnavigator"
        );
        let ts_servers = server_candidates_for_language("typescript", Some("app.tsx"));
        assert_eq!(ts_servers[0].program, "tsgo");
        assert_eq!(ts_servers[0].lsp_language_id, "typescriptreact");
        assert_eq!(ts_servers[1].program, "typescript-language-server");
        assert!(server_candidates_for_language("unknown-lang", None).is_empty());
    }

    #[test]
    fn absent_binary_degrades_gracefully_to_none_and_empty() {
        let tmp = TempDir::new();
        let cmd = LspServerCommand::new(
            "/nonexistent/path/to/missing-lsp-binary",
            &["--stdio"],
            "c",
        );
        let sem = LspSemantics::with_command(
            cmd,
            "int x = 1;\n",
            &SemanticsOptions {
                cwd: tmp.path.to_string_lossy().into_owned(),
                file_name: Some("main.c".to_owned()),
            },
        );
        sem.prewarm();
        assert_eq!(sem.type_at(4), None);
        assert!(sem.definition_of(4).is_empty());
        sem.dispose();
    }

    #[test]
    fn mock_stdio_jsonrpc_server_handles_hover_definitions_utf16_and_root_containment() {
        let Some(python) = resolve_executable("python3") else {
            return;
        };
        let workspace = TempDir::new();
        let outside = TempDir::new();
        fs::write(workspace.path.join(".git"), "").unwrap();

        let inside_header = workspace.path.join("helper.c");
        fs::write(&inside_header, "int compute_value(int n) { return n * 2; }\n").unwrap();

        let outside_file = outside.path.join("secret.c");
        fs::write(&outside_file, "int secret_value = 99;\n").unwrap();

        #[cfg(unix)]
        {
            let symlink_escape = workspace.path.join("escaped.c");
            std::os::unix::fs::symlink(&outside_file, &symlink_escape).unwrap();
        }

        let inside_uri = path_to_file_uri(&inside_header);
        let outside_uri = path_to_file_uri(&outside_file);
        let symlink_uri = path_to_file_uri(&workspace.path.join("escaped.c"));

        let mock_script = workspace.path.join("mock_lsp.py");
        fs::write(
            &mock_script,
            format!(
                r#"import json, sys

def read_msg():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode('ascii', 'replace').strip()
        if not s:
            if length is not None:
                break
            continue
        if s.lower().startswith('content-length:'):
            length = int(s.split(':', 1)[1].strip())
    body = sys.stdin.buffer.read(length)
    return json.loads(body.decode('utf-8'))

def send_msg(obj):
    raw = json.dumps(obj).encode('utf-8')
    sys.stdout.buffer.write(f'Content-Length: {{len(raw)}}\r\n\r\n'.encode('ascii') + raw)
    sys.stdout.buffer.flush()

doc_uri = ''
while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get('method')
    if method == 'initialize':
        # Verify server-to-client requests during initialize do not deadlock wait_for_init.
        send_msg({{'jsonrpc': '2.0', 'id': 77, 'method': 'workspace/configuration', 'params': {{'items': [{{}}]}}}})
        cfg_reply = read_msg()
        assert cfg_reply and cfg_reply.get('id') == 77
        send_msg({{'jsonrpc': '2.0', 'id': msg['id'], 'result': {{'capabilities': {{'hoverProvider': True, 'definitionProvider': True}}}}}})
    elif method == 'initialized':
        send_msg({{'jsonrpc': '2.0', 'id': 99, 'method': 'client/registerCapability', 'params': {{}}}})
    elif method == 'textDocument/didOpen':
        doc_uri = msg['params']['textDocument']['uri']
    elif method == 'textDocument/hover':
        pos = msg['params']['position']
        if pos['line'] == 1 and pos['character'] == 13:
            send_msg({{'jsonrpc': '2.0', 'id': msg['id'], 'result': {{'contents': {{'kind': 'markdown', 'value': '```c\nint result\n```'}}}}}})
        else:
            send_msg({{'jsonrpc': '2.0', 'id': msg['id'], 'result': None}})
    elif method == 'textDocument/definition':
        pos = msg['params']['position']
        if pos['line'] == 1 and pos['character'] == 13:
            # In-blob jump back to line 0 `local_fn` (after emoji comment `/* 😀 */ ` = 9 UTF-16 units, `int ` = 4 -> 13)
            send_msg({{'jsonrpc': '2.0', 'id': msg['id'], 'result': {{'uri': doc_uri, 'range': {{'start': {{'line': 0, 'character': 13}}, 'end': {{'line': 0, 'character': 21}}}}}}}})
        elif pos['line'] == 2:
            # External in-workspace jump + out-of-workspace & symlink targets that client must reject
            send_msg({{'jsonrpc': '2.0', 'id': msg['id'], 'result': [
                {{'targetUri': {inside_uri:?}, 'targetRange': {{'start': {{'line': 0, 'character': 0}}, 'end': {{'line': 0, 'character': 20}}}}, 'targetSelectionRange': {{'start': {{'line': 0, 'character': 4}}, 'end': {{'line': 0, 'character': 17}}}}}},
                {{'uri': {outside_uri:?}, 'range': {{'start': {{'line': 0, 'character': 4}}, 'end': {{'line': 0, 'character': 16}}}}}},
                {{'uri': {symlink_uri:?}, 'range': {{'start': {{'line': 0, 'character': 4}}, 'end': {{'line': 0, 'character': 16}}}}}}
            ]}})
        else:
            send_msg({{'jsonrpc': '2.0', 'id': msg['id'], 'result': []}})
"#
            ),
        )
        .unwrap();

        let source = "/* 😀 */ int local_fn(void) { return 7; }\n/* 😀 */ int call_site = local_fn();\nint ext = compute_value(3);\n";
        let cmd = LspServerCommand {
            program: python.to_string_lossy().into_owned(),
            args: vec![mock_script.to_string_lossy().into_owned()],
            lsp_language_id: "c".to_owned(),
        };
        let sem = LspSemantics::with_command(
            cmd,
            source,
            &SemanticsOptions {
                cwd: workspace.path.to_string_lossy().into_owned(),
                file_name: Some("main.c".to_owned()),
            },
        );
        sem.prewarm();

        let call_site_offset = source.find("call_site").unwrap();
        assert_eq!(sem.type_at(call_site_offset), Some("int result".to_owned()));
        assert_eq!(sem.type_at(0), None);

        let local_defs = sem.definition_of(call_site_offset);
        assert_eq!(local_defs.len(), 1);
        assert_eq!(local_defs[0].name, "local_fn");
        assert_eq!(local_defs[0].blob_offset, Some(source.find("local_fn").unwrap()));
        assert_eq!(local_defs[0].file_path, None);

        let ext_offset = source.find("compute_value").unwrap();
        let ext_defs = sem.definition_of(ext_offset);
        assert_eq!(
            ext_defs.len(),
            1,
            "outside and symlink-escaped definitions must be filtered out"
        );
        assert_eq!(ext_defs[0].name, "compute_value");
        assert!(ext_defs[0].file_path.as_deref().unwrap().ends_with("helper.c"));
        assert_eq!(ext_defs[0].file_offset, Some(4));

        assert!(sem.file_lines(inside_header.to_str().unwrap()).is_some());
        assert!(sem.file_lines(outside_file.to_str().unwrap()).is_none());
        #[cfg(unix)]
        assert!(
            sem.file_lines(workspace.path.join("escaped.c").to_str().unwrap())
                .is_none()
        );

        sem.dispose();
        assert_eq!(sem.type_at(call_site_offset), None);
    }

    #[test]
    fn real_clangd_serves_hover_and_goto_definition() {
        let Some(clangd) = resolve_executable("clangd") else {
            return;
        };
        let workspace = TempDir::new();
        fs::write(workspace.path.join(".git"), "").unwrap();

        let source = "int multiply_pair(int lhs, int rhs) {\n    return lhs * rhs;\n}\nint main(void) {\n    int computed = multiply_pair(6, 7);\n    return computed;\n}\n";
        let main_c = workspace.path.join("sample.c");
        fs::write(&main_c, source).unwrap();

        let cmd = LspServerCommand::new(clangd.to_str().unwrap(), &["--log=error"], "c");
        let sem = LspSemantics::with_command(
            cmd,
            source,
            &SemanticsOptions {
                cwd: workspace.path.to_string_lossy().into_owned(),
                file_name: Some(main_c.to_string_lossy().into_owned()),
            },
        );
        sem.prewarm();

        let computed_decl = source.find("computed =").unwrap();
        let hover_ty = sem.type_at(computed_decl);
        assert!(
            hover_ty.as_deref().is_some_and(|t| t.contains("int")),
            "expected clangd hover type to mention int, got {hover_ty:?}"
        );

        let call_offset = source.find("multiply_pair(6").unwrap();
        let defs = sem.definition_of(call_offset);
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].name, "multiply_pair");
        assert_eq!(defs[0].blob_offset, Some(source.find("multiply_pair").unwrap()));
        assert_eq!(defs[0].line, 0);

        sem.dispose();
    }

    #[test]
    fn discover_workspace_root_climbs_to_git_falls_back_to_nearest_marker_and_stops_at_boundaries() {
        let tmp = TempDir::new();

        // Subcrate inside a `.git` repository resolves the enclosing `.git` root.
        let repo = tmp.path.join("repo");
        let subcrate_src = repo.join("crates/foo/src");
        fs::create_dir_all(&subcrate_src).unwrap();
        fs::write(repo.join(".git"), "").unwrap();
        fs::write(repo.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(repo.join("crates/foo/Cargo.toml"), "[package]\nname = \"foo\"\n").unwrap();
        assert_eq!(
            discover_workspace_root(subcrate_src.to_str().unwrap()),
            repo
        );

        // Standalone project without `.git` falls back to the nearest directory containing a project marker.
        let standalone = tmp.path.join("standalone");
        let standalone_src = standalone.join("src/nested");
        fs::create_dir_all(&standalone_src).unwrap();
        fs::write(standalone.join("Cargo.toml"), "[package]\nname = \"solo\"\n").unwrap();
        assert_eq!(
            discover_workspace_root(standalone_src.to_str().unwrap()),
            standalone
        );

        // An unpacked Perl distribution without `.git` resolves the directory holding `Makefile.PL`.
        let distribution = tmp.path.join("Geometry-1.0");
        let distribution_lib = distribution.join("lib/Geometry");
        fs::create_dir_all(&distribution_lib).unwrap();
        fs::write(distribution.join("Makefile.PL"), "use ExtUtils::MakeMaker;\n").unwrap();
        assert_eq!(
            discover_workspace_root(distribution_lib.to_str().unwrap()),
            distribution
        );

        // Markerless directory inside `std::env::temp_dir()` returns `cwd` without climbing past `temp_dir()`.
        let markerless = tmp.path.join("scratch/inner");
        fs::create_dir_all(&markerless).unwrap();
        assert_eq!(
            discover_workspace_root(markerless.to_str().unwrap()),
            markerless
        );

        // Boundary check stops before `.git` situated on or above `temp_boundary` or `home_boundary`,
        // including when `start` is the boundary directory itself or a canonicalized path under it.
        let fake_outer = tmp.path.join("outer_with_git");
        let fake_temp = fake_outer.join("tmp_root");
        let fake_home = fake_outer.join("home_root");
        let inside_temp = fake_temp.join("work/sub");
        let inside_home = fake_home.join("work/sub");
        fs::create_dir_all(&inside_temp).unwrap();
        fs::create_dir_all(&inside_home).unwrap();
        fs::write(fake_outer.join(".git"), "").unwrap();
        fs::write(fake_outer.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(fake_temp.join(".git"), "").unwrap();
        fs::write(fake_temp.join("Cargo.toml"), "[package]\nname = \"tmp\"\n").unwrap();
        fs::write(fake_home.join(".git"), "").unwrap();
        fs::write(fake_home.join("Cargo.toml"), "[package]\nname = \"home\"\n").unwrap();
        assert_eq!(
            discover_workspace_root_with_boundaries(&inside_temp, &fake_temp, Some(&fake_home)),
            inside_temp
        );
        assert_eq!(
            discover_workspace_root_with_boundaries(&inside_home, &fake_temp, Some(&fake_home)),
            inside_home
        );
        assert_eq!(
            discover_workspace_root_with_boundaries(&fake_temp, &fake_temp, Some(&fake_home)),
            fake_temp
        );
        assert_eq!(
            discover_workspace_root_with_boundaries(&fake_home, &fake_temp, Some(&fake_home)),
            fake_home
        );

        let canonical_markerless = fs::canonicalize(&markerless).unwrap();
        assert_eq!(
            discover_workspace_root(canonical_markerless.to_str().unwrap()),
            canonical_markerless
        );
        let canonical_temp_root = fs::canonicalize(env::temp_dir()).unwrap();
        assert!(is_workspace_stop_boundary(
            &canonical_temp_root,
            None,
            Some(env::temp_dir().as_path()),
        ));
        assert!(!is_workspace_stop_boundary(
            &canonical_markerless,
            None,
            Some(env::temp_dir().as_path()),
        ));
    }

    #[cfg(unix)]
    #[test]
    fn dispose_joins_writer_reaps_server_and_does_not_block_on_stdout_grandchild() {
        let Some(python) = resolve_executable("python3") else {
            return;
        };
        let workspace = TempDir::new();
        fs::write(workspace.path.join(".git"), "").unwrap();
        let hold_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let hold_port = hold_listener.local_addr().unwrap().port();
        let pid_file = workspace.path.join("server.pid");
        let script = workspace.path.join("spawn_race_lsp.py");
        fs::write(
            &script,
            format!(
                r#"import json, os, subprocess, sys

with open({pid_path:?}, 'w') as f:
    f.write(str(os.getpid()))
    f.flush()

# Detached grandchild inherits stdout and holds it open until the test closes the socket.
subprocess.Popen(
    [
        sys.executable,
        '-c',
        'import socket; s = socket.create_connection(("127.0.0.1", {hold_port})); s.recv(1)',
    ],
    stdin=subprocess.DEVNULL,
    stdout=sys.stdout,
    stderr=subprocess.DEVNULL,
    start_new_session=True,
)

def read_msg():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode('ascii', 'replace').strip()
        if not s:
            if length is not None:
                break
            continue
        if s.lower().startswith('content-length:'):
            length = int(s.split(':', 1)[1].strip())
    return json.loads(sys.stdin.buffer.read(length).decode('utf-8'))

def send_msg(obj):
    raw = json.dumps(obj).encode('utf-8')
    sys.stdout.buffer.write(f'Content-Length: {{len(raw)}}\r\n\r\n'.encode('ascii') + raw)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get('method')
    if method == 'initialize':
        send_msg({{'jsonrpc': '2.0', 'id': msg['id'], 'result': {{'capabilities': {{'hoverProvider': True}}}}}})
    elif method == 'textDocument/hover':
        send_msg({{'jsonrpc': '2.0', 'id': msg['id'], 'result': {{'contents': '```c\nint live\n```'}}}})
"#,
                pid_path = pid_file.to_string_lossy(),
                hold_port = hold_port,
            ),
        )
        .unwrap();

        let cmd = LspServerCommand {
            program: python.to_string_lossy().into_owned(),
            args: vec![script.to_string_lossy().into_owned()],
            lsp_language_id: "c".to_owned(),
        };
        let sem = Arc::new(LspSemantics::with_command(
            cmd,
            "int live = 1;\n",
            &SemanticsOptions {
                cwd: workspace.path.to_string_lossy().into_owned(),
                file_name: Some("live.c".to_owned()),
            },
        ));
        assert_eq!(sem.type_at(4), Some("int live".to_owned()));
        let (grandchild_conn, _) = hold_listener.accept().unwrap();
        let server_pid: libc::pid_t = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(unsafe { libc::kill(server_pid, 0) }, 0);

        sem.dispose();
        assert_eq!(unsafe { libc::kill(server_pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        drop(grandchild_conn);

        // Concurrent `prewarm()` and `dispose()` synchronized on child startup leaves no running child process.
        let race_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let race_port = race_listener.local_addr().unwrap().port();
        let pid_file_race = workspace.path.join("race.pid");
        let race_script = workspace.path.join("race_only.py");
        fs::write(
            &race_script,
            format!(
                r#"import os, socket, sys
with open({pid_path:?}, 'w') as f:
    f.write(str(os.getpid()))
    f.flush()
sock = socket.create_connection(("127.0.0.1", {race_port}))
sys.stdin.buffer.read()
"#,
                pid_path = pid_file_race.to_string_lossy(),
                race_port = race_port,
            ),
        )
        .unwrap();
        let race_sem = Arc::new(LspSemantics::with_command(
            LspServerCommand {
                program: python.to_string_lossy().into_owned(),
                args: vec![race_script.to_string_lossy().into_owned()],
                lsp_language_id: "c".to_owned(),
            },
            "int r = 0;\n",
            &SemanticsOptions {
                cwd: workspace.path.to_string_lossy().into_owned(),
                file_name: Some("race.c".to_owned()),
            },
        ));
        let prewarm_ref = Arc::clone(&race_sem);
        let t = thread::spawn(move || prewarm_ref.prewarm());
        let (race_conn, _) = race_listener.accept().unwrap();
        let race_pid: libc::pid_t = fs::read_to_string(&pid_file_race)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        race_sem.dispose();
        t.join().unwrap();
        drop(race_conn);
        if let Some(Some(worker)) = race_sem.worker.get() {
            assert!(worker.child_slot.lock().unwrap().is_none());
            assert!(worker.writer_join.lock().unwrap().is_none());
        }
        assert_eq!(unsafe { libc::kill(race_pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}
