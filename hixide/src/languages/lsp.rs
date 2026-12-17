use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};

use serde_json::{Value, json};

use crate::decoder::decode_utf8;
use crate::languages::{
    DefTarget, DiffOffsetMap, FileLocation, Semantics, SemanticsOptions, lookup_language_for_file,
    probe_is_binary,
};
use crate::lines::{compute_line_starts, line_index_of};
use crate::model::Line;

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
        "javascript" | "js" => "__hixide_virtual__.jsx",
        _ => "__hixide_virtual__.tsx",
    }
}

const PROJECT_MARKERS: &[&str] = &[
    ".git",
    "Cargo.toml",
    "deno.json",
    "deno.jsonc",
    "tsconfig.json",
    "package.json",
    "compile_commands.json",
    "go.mod",
    "pyproject.toml",
    "pubspec.yaml",
];

/// Walk upward from `cwd` to locate the enclosing workspace root.
pub fn discover_workspace_root(cwd: &str) -> PathBuf {
    let start = Path::new(cwd);
    let mut root = start.to_path_buf();
    let mut dir = start;
    for _ in 0..64 {
        for marker in PROJECT_MARKERS {
            if dir.join(marker).exists() {
                root = dir.to_path_buf();
            }
        }
        if dir.join(".git").exists() {
            break;
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        if parent == dir {
            break;
        }
        dir = parent;
    }
    root
}

/// Normalize `.` and `..` path components lexically without accessing the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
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

/// Decode a `file://` URI back into a filesystem `PathBuf`.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_part = if let Some(after_localhost) = rest.strip_prefix("localhost/") {
        format!("/{after_localhost}")
    } else {
        rest.to_owned()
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
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let parsed: Value = serde_json::from_slice(&buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(parsed))
}

enum WorkerCmd {
    EnsureOpen {
        uri: String,
        language_id: String,
        text: String,
    },
    Request {
        method: &'static str,
        params: Value,
        reply_tx: mpsc::Sender<Option<Value>>,
    },
    ServerReply {
        id: Value,
        result: Value,
    },
    Shutdown,
}

struct WorkerHandle {
    cmd_tx: mpsc::Sender<WorkerCmd>,
    child_slot: Arc<Mutex<Option<Child>>>,
    writer_join: Mutex<Option<JoinHandle<()>>>,
    reader_join: Arc<Mutex<Option<JoinHandle<()>>>>,
}

enum DocumentBacking {
    Single {
        virtual_path: PathBuf,
        virtual_uri: String,
        text: String,
        line_starts: Vec<usize>,
    },
    Diff {
        diff_text: String,
        maps: Arc<dyn DiffOffsetMap>,
    },
}

/// Universal background LSP JSON-RPC 2.0 semantic client over stdio.
pub struct LspSemantics {
    candidates: Vec<LspServerCommand>,
    cwd: PathBuf,
    root: PathBuf,
    backing: DocumentBacking,
    worker: OnceLock<Option<WorkerHandle>>,
    disposed: Arc<AtomicBool>,
    real_files: Mutex<HashMap<PathBuf, Option<(String, Vec<usize>)>>>,
}

impl LspSemantics {
    /// Construct an LSP semantic client for a single document buffer using the
    /// standard language server table for `language_id`.
    pub fn for_language(language_id: &str, text: &str, options: &SemanticsOptions) -> Self {
        let candidates = server_candidates_for_language(language_id, options.file_name.as_deref());
        Self::with_candidates(candidates, language_id, text, options)
    }

    /// Construct an LSP semantic client for a single document buffer with an explicit server command.
    pub fn with_command(
        command: LspServerCommand,
        text: &str,
        options: &SemanticsOptions,
    ) -> Self {
        let lang = command.lsp_language_id.clone();
        Self::with_candidates(vec![command], &lang, text, options)
    }

    /// Construct an LSP semantic client for a diff view using `DiffOffsetMap`.
    pub fn for_diff(
        language_id: &str,
        diff_text: &str,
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
        let candidates = server_candidates_for_language(language_id, options.file_name.as_deref());
        Some(Self::with_diff_candidates(
            candidates, diff_text, maps, options, root,
        ))
    }

    /// Construct a diff-mode LSP semantic client with an explicit server command.
    pub fn with_diff_command(
        command: LspServerCommand,
        diff_text: &str,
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
        Some(Self::with_diff_candidates(
            vec![command],
            diff_text,
            maps,
            options,
            root,
        ))
    }

    fn with_candidates(
        candidates: Vec<LspServerCommand>,
        language_id: &str,
        text: &str,
        options: &SemanticsOptions,
    ) -> Self {
        let cwd = PathBuf::from(&options.cwd);
        let root = discover_workspace_root(&options.cwd);
        let virtual_path = match options.file_name.as_deref() {
            Some(f) if Path::new(f).is_absolute() => PathBuf::from(f),
            Some(f) => cwd.join(f),
            None => cwd.join(default_virtual_filename(language_id)),
        };
        let virtual_uri = path_to_file_uri(&virtual_path);
        let line_starts = compute_line_starts(text);
        Self {
            candidates,
            cwd,
            root,
            backing: DocumentBacking::Single {
                virtual_path,
                virtual_uri,
                text: text.to_owned(),
                line_starts,
            },
            worker: OnceLock::new(),
            disposed: Arc::new(AtomicBool::new(false)),
            real_files: Mutex::new(HashMap::new()),
        }
    }

    fn with_diff_candidates(
        candidates: Vec<LspServerCommand>,
        diff_text: &str,
        maps: Arc<dyn DiffOffsetMap>,
        options: &SemanticsOptions,
        root: PathBuf,
    ) -> Self {
        Self {
            candidates,
            cwd: PathBuf::from(&options.cwd),
            root,
            backing: DocumentBacking::Diff {
                diff_text: diff_text.to_owned(),
                maps,
            },
            worker: OnceLock::new(),
            disposed: Arc::new(AtomicBool::new(false)),
            real_files: Mutex::new(HashMap::new()),
        }
    }

    fn ensure_worker(&self) -> Option<&WorkerHandle> {
        if self.disposed.load(Ordering::Acquire) {
            return None;
        }
        self.worker
            .get_or_init(|| self.spawn_worker())
            .as_ref()
    }

    fn spawn_worker(&self) -> Option<WorkerHandle> {
        if self.disposed.load(Ordering::Acquire) {
            return None;
        }
        let chosen = self.pick_server_command()?;
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
        let worker_cmd_tx = cmd_tx.clone();
        let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let slot_for_thread = Arc::clone(&child_slot);
        let disposed = Arc::clone(&self.disposed);
        let cwd = self.cwd.clone();
        let root_for_init = fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        let initial_open = match &self.backing {
            DocumentBacking::Single {
                virtual_uri, text, ..
            } => Some((
                virtual_uri.clone(),
                chosen.lsp_language_id.clone(),
                text.clone(),
            )),
            DocumentBacking::Diff { .. } => None,
        };

        let reader_join_holder: Arc<Mutex<Option<JoinHandle<()>>>> = Arc::new(Mutex::new(None));
        let reader_holder_for_thread = Arc::clone(&reader_join_holder);

        let writer_join = thread::spawn(move || {
            if disposed.load(Ordering::Acquire) {
                return;
            }
            let spawn_dir = if cwd.is_dir() {
                cwd.as_path()
            } else {
                Path::new(".")
            };
            let mut child = match Command::new(&chosen.program)
                .args(&chosen.args)
                .current_dir(spawn_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(c) => c,
                Err(_) => return,
            };

            let Some(mut stdin) = child.stdin.take() else {
                let _ = child.kill();
                let _ = child.wait();
                return;
            };
            let Some(stdout) = child.stdout.take() else {
                let _ = child.kill();
                let _ = child.wait();
                return;
            };

            {
                let mut guard = slot_for_thread.lock().unwrap();
                if disposed.load(Ordering::Acquire) {
                    drop(stdin);
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                *guard = Some(child);
            }

            let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Option<Value>>>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let pending_for_reader = Arc::clone(&pending);

            let reader_handle = thread::spawn(move || {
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
                        let _ = worker_cmd_tx.send(WorkerCmd::ServerReply {
                            id: req_id.clone(),
                            result,
                        });
                        continue;
                    }
                    if has_method.is_none()
                        && let Some(id_num) = id_field.and_then(Value::as_u64)
                    {
                        let tx = pending_for_reader.lock().unwrap().remove(&id_num);
                        if let Some(tx) = tx {
                            let res = if msg.get("error").is_some() {
                                None
                            } else {
                                msg.get("result").cloned()
                            };
                            let _ = tx.send(res);
                        }
                    }
                }
                pending_for_reader.lock().unwrap().clear();
            });
            *reader_holder_for_thread.lock().unwrap() = Some(reader_handle);

            let root_uri = path_to_file_uri(&root_for_init);
            let root_name = root_for_init
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("workspace");

            let mut next_id: u64 = 1;
            let init_id = next_id;
            next_id += 1;
            let (init_tx, init_rx) = mpsc::channel();
            pending.lock().unwrap().insert(init_id, init_tx);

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

            if write_rpc_message(&mut stdin, &init_req).is_err() {
                pending.lock().unwrap().clear();
                terminate_child(&slot_for_thread);
                return;
            }

            let mut deferred_cmds: Vec<WorkerCmd> = Vec::new();
            let init_ok = wait_for_init(&init_rx, &cmd_rx, &mut stdin, &mut deferred_cmds);

            if !init_ok {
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
                pending.lock().unwrap().clear();
                terminate_child(&slot_for_thread);
                return;
            }

            let mut opened_uris: HashSet<String> = HashSet::new();
            if let Some((uri, lang_id, text)) = initial_open {
                let did_open = json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/didOpen",
                    "params": {
                        "textDocument": {
                            "uri": uri,
                            "languageId": lang_id,
                            "version": 1,
                            "text": text,
                        }
                    }
                });
                if write_rpc_message(&mut stdin, &did_open).is_err() {
                    pending.lock().unwrap().clear();
                    terminate_child(&slot_for_thread);
                    return;
                }
                opened_uris.insert(uri);
            }

            for cmd in deferred_cmds {
                if !handle_worker_cmd(
                    cmd,
                    &mut stdin,
                    &mut next_id,
                    &pending,
                    &mut opened_uris,
                ) {
                    terminate_child(&slot_for_thread);
                    return;
                }
            }

            while let Ok(cmd) = cmd_rx.recv() {
                if !handle_worker_cmd(
                    cmd,
                    &mut stdin,
                    &mut next_id,
                    &pending,
                    &mut opened_uris,
                ) {
                    break;
                }
            }

            drop(stdin);
            pending.lock().unwrap().clear();
            terminate_child(&slot_for_thread);
        });

        Some(WorkerHandle {
            cmd_tx,
            child_slot,
            writer_join: Mutex::new(Some(writer_join)),
            reader_join: reader_join_holder,
        })
    }

    fn pick_server_command(&self) -> Option<LspServerCommand> {
        for mut candidate in self.candidates.clone() {
            if let Some(resolved) = resolve_executable(&candidate.program) {
                candidate.program = resolved.to_string_lossy().into_owned();
                return Some(candidate);
            }
        }
        None
    }

    fn read_workspace_file(&self, path: &Path) -> Option<(String, Vec<usize>)> {
        let mut cache = self.real_files.lock().unwrap();
        if let Some(cached) = cache.get(path) {
            return cached.clone();
        }
        let loaded = if within_workspace(path, &self.root) {
            load_utf8_source_file(path)
        } else {
            None
        };
        cache.insert(path.to_path_buf(), loaded.clone());
        loaded
    }

    fn locate_query(&self, offset: usize) -> Option<(String, LspPosition)> {
        match &self.backing {
            DocumentBacking::Single {
                virtual_uri,
                text,
                line_starts,
                ..
            } => {
                if offset >= text.len() {
                    return None;
                }
                let pos = utf8_offset_to_lsp_position(text, line_starts, offset);
                Some((virtual_uri.clone(), pos))
            }
            DocumentBacking::Diff { maps, .. } => {
                let FileLocation { path, offset: file_offset } = maps.to_file(offset)?;
                let file_path = Path::new(&path);
                let (content, starts) = self.read_workspace_file(file_path)?;
                if file_offset >= content.len() {
                    return None;
                }
                let uri = path_to_file_uri(file_path);
                let lang_id = self
                    .candidates
                    .first()
                    .map_or("plaintext", |c| c.lsp_language_id.as_str())
                    .to_owned();
                if let Some(worker) = self.ensure_worker() {
                    let _ = worker.cmd_tx.send(WorkerCmd::EnsureOpen {
                        uri: uri.clone(),
                        language_id: lang_id,
                        text: content,
                    });
                }
                let pos = utf8_offset_to_lsp_position(
                    &self.read_workspace_file(file_path)?.0,
                    &starts,
                    file_offset,
                );
                Some((uri, pos))
            }
        }
    }

    fn send_request(&self, method: &'static str, params: Value) -> Option<Value> {
        let worker = self.ensure_worker()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        worker
            .cmd_tx
            .send(WorkerCmd::Request {
                method,
                params,
                reply_tx,
            })
            .ok()?;
        reply_rx.recv().ok().flatten()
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
        if self.disposed.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(Some(worker)) = self.worker.get() {
            let _ = worker.cmd_tx.send(WorkerCmd::Shutdown);
            terminate_child(&worker.child_slot);
            if let Some(jh) = worker.writer_join.lock().unwrap().take() {
                let _ = jh.join();
            }
            if let Some(jh) = worker.reader_join.lock().unwrap().take() {
                let _ = jh.join();
            }
        }
    }
}

fn wait_for_init(
    init_rx: &mpsc::Receiver<Option<Value>>,
    cmd_rx: &mpsc::Receiver<WorkerCmd>,
    stdin: &mut ChildStdin,
    deferred: &mut Vec<WorkerCmd>,
) -> bool {
    let ok = matches!(init_rx.recv(), Ok(Some(_)));
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            WorkerCmd::ServerReply { id, result } => {
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                });
                let _ = write_rpc_message(stdin, &reply);
            }
            other => deferred.push(other),
        }
    }
    ok
}

fn handle_worker_cmd(
    cmd: WorkerCmd,
    stdin: &mut ChildStdin,
    next_id: &mut u64,
    pending: &Arc<Mutex<HashMap<u64, mpsc::Sender<Option<Value>>>>>,
    opened_uris: &mut HashSet<String>,
) -> bool {
    match cmd {
        WorkerCmd::Shutdown => false,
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
            if opened_uris.insert(uri.clone()) {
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
            }
            true
        }
        WorkerCmd::Request {
            method,
            params,
            reply_tx,
        } => {
            let id = *next_id;
            *next_id += 1;
            pending.lock().unwrap().insert(id, reply_tx);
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

fn terminate_child(slot: &Arc<Mutex<Option<Child>>>) {
    let child = slot.lock().unwrap().take();
    if let Some(mut c) = child {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn load_utf8_source_file(path: &Path) -> Option<(String, Vec<usize>)> {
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
                && let DocumentBacking::Single {
                    text, line_starts, ..
                } = &self.backing
            {
                let blob_offset = lsp_position_to_utf8_offset(text, line_starts, target_pos);
                let name = identifier_at(text, blob_offset);
                let (line, col, preview) = line_and_preview(text, blob_offset);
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
                && let Some(blob_offset) = maps.from_file(&target_path_str, file_offset)
            {
                let (line, col, preview) = line_and_preview(diff_text, blob_offset);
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
        let _ = self.ensure_worker();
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
}
