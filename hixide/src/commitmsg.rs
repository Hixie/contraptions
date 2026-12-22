use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use ring::digest::{Context as DigestContext, SHA1_FOR_LEGACY_USE_ONLY};
use ring::rand::{SecureRandom, SystemRandom};

use crate::decoder::DecodedLanguageSource;
use crate::diff::DiffModel;
use crate::gitenv::clear_local_git_env;
use crate::languages::{
    LanguageInputKind, decode_with_decoder, lookup_language_for_file, probe_is_binary,
};
use crate::lines::slice_line;

/// Four-space indent Git places before every commit-message line in `git show` and `git log`.
pub const MESSAGE_INDENT: &str = "    ";

/// Strip a trailing carriage return left by CRLF line transport.
pub fn without_transport_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn object_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{4,64}$").expect("object id regex"))
}

fn commit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^commit ([0-9a-f]{4,64})\b(?: [0-9a-f]{4,64})*(?: \(from ([0-9a-f]{4,64})\))?",
        )
        .expect("commit header regex")
    })
}

fn oneline_commit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^([0-9a-f]{4,64})(?: [0-9a-f]{4,64})*(?: \(from ([0-9a-f]{4,64})\))?\s+\S",
        )
        .expect("oneline commit regex")
    })
}

fn oneline_subject_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{4,64}\s+(\S.*)$").expect("oneline subject regex"))
}

fn email_commit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^From ([0-9a-f]{4,64}) Mon Sep 17 00:00:00 2001$")
            .expect("email commit regex")
    })
}

fn email_from_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^From: .+<[^<>]*>$").expect("email From regex"))
}

fn email_patch_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\[[^\]]*\]\s*").expect("patch prefix regex"))
}

fn email_commit_at<S: AsRef<str>>(lines: &[S], index: usize) -> Option<String> {
    let first = without_transport_cr(lines.get(index)?.as_ref());
    let caps = email_commit_re().captures(first)?;
    let mut has_from = false;
    let mut has_date = false;
    let mut has_subject = false;
    for next in &lines[index + 1..] {
        let line = without_transport_cr(next.as_ref());
        if line.is_empty() {
            break;
        }
        if email_from_re().is_match(line) {
            has_from = true;
        }
        if line.starts_with("Date: ") && line.len() > 6 {
            has_date = true;
        }
        if line.starts_with("Subject: ") && line.len() > 9 {
            has_subject = true;
        }
    }
    if has_from && has_date && has_subject {
        Some(caps[1].to_owned())
    } else {
        None
    }
}

/// Indented commit-message block in `git show` or `git log -p` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitMessage {
    pub sha: String,
    pub start: usize,
    pub end: usize,
}

/// Commit header line in standard, compact one-line, or `git format-patch` email format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitHeader {
    pub sha: String,
    pub line: usize,
    pub parent: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeaderFormat {
    Standard,
    Compact,
    Email,
}

/// Locate commit headers independently of whether they carry an indented message body.
pub fn find_commit_headers<S: AsRef<str>>(lines: &[S]) -> Vec<CommitHeader> {
    let mut headers = Vec::new();
    let mut saw_content = false;
    let mut saw_email_patch = false;
    let mut format: Option<HeaderFormat> = None;

    for (index, raw_line) in lines.iter().enumerate() {
        let text = without_transport_cr(raw_line.as_ref());
        let matched: Option<(String, Option<String>)> = match format {
            Some(HeaderFormat::Standard) => commit_re()
                .captures(text)
                .map(|c| (c[1].to_owned(), c.get(2).map(|m| m.as_str().to_owned()))),
            Some(HeaderFormat::Compact) => oneline_commit_re()
                .captures(text)
                .map(|c| (c[1].to_owned(), c.get(2).map(|m| m.as_str().to_owned()))),
            Some(HeaderFormat::Email) => {
                if saw_email_patch {
                    email_commit_at(lines, index).map(|sha| (sha, None))
                } else {
                    None
                }
            }
            None if !saw_content => {
                if let Some(c) = commit_re().captures(text) {
                    format = Some(HeaderFormat::Standard);
                    Some((c[1].to_owned(), c.get(2).map(|m| m.as_str().to_owned())))
                } else if let Some(sha) = email_commit_at(lines, index) {
                    format = Some(HeaderFormat::Email);
                    Some((sha, None))
                } else if let Some(c) = oneline_commit_re().captures(text) {
                    format = Some(HeaderFormat::Compact);
                    Some((c[1].to_owned(), c.get(2).map(|m| m.as_str().to_owned())))
                } else {
                    None
                }
            }
            None => None,
        };

        if let Some((sha, parent)) = matched {
            headers.push(CommitHeader {
                sha,
                line: index,
                parent,
            });
            saw_content = true;
            saw_email_patch = false;
            continue;
        }
        if format == Some(HeaderFormat::Email) && text.starts_with("diff --git ") {
            saw_email_patch = true;
        }
        if !text.trim().is_empty() {
            saw_content = true;
        }
    }
    headers
}

/// Locate all syntactically valid email commit envelopes when the input is email-formatted.
pub fn find_commit_header_candidates<S: AsRef<str>>(lines: &[S]) -> Vec<CommitHeader> {
    let headers = find_commit_headers(lines);
    let Some(first) = headers.first() else {
        return Vec::new();
    };
    let first_text = lines
        .get(first.line)
        .map_or("", |s| without_transport_cr(s.as_ref()));
    if !email_commit_re().is_match(first_text) {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for index in 0..lines.len() {
        if let Some(sha) = email_commit_at(lines, index) {
            candidates.push(CommitHeader {
                sha,
                line: index,
                parent: None,
            });
        }
    }
    candidates
}

/// Locate each commit's four-space-indented message block.
pub fn find_commit_messages<S: AsRef<str>>(lines: &[S]) -> Vec<CommitMessage> {
    let mut out = Vec::new();
    for (i, raw_line) in lines.iter().enumerate() {
        let Some(caps) = commit_re().captures(without_transport_cr(raw_line.as_ref())) else {
            continue;
        };
        let mut j = i + 1;
        while j < lines.len() {
            let line = without_transport_cr(lines[j].as_ref());
            if line.is_empty() || line.starts_with(MESSAGE_INDENT) {
                break;
            }
            j += 1;
        }
        if j < lines.len() && without_transport_cr(lines[j].as_ref()).is_empty() {
            j += 1;
        }
        let start = j;
        while j < lines.len() && without_transport_cr(lines[j].as_ref()).starts_with(MESSAGE_INDENT)
        {
            j += 1;
        }
        if j > start {
            out.push(CommitMessage {
                sha: caps[1].to_owned(),
                start,
                end: j - 1,
            });
        }
    }
    out
}

/// Find the commit-message block containing `row`.
pub fn message_at(messages: &[CommitMessage], row: usize) -> Option<&CommitMessage> {
    messages.iter().find(|m| row >= m.start && row <= m.end)
}

/// Extract a commit-message block's unindented text joined with `\n`.
pub fn extract_message<S: AsRef<str>>(lines: &[S], msg: &CommitMessage) -> String {
    let mut body = Vec::with_capacity(msg.end.saturating_sub(msg.start) + 1);
    for i in msg.start..=msg.end {
        let line = lines
            .get(i)
            .map_or("", |s| without_transport_cr(s.as_ref()));
        let stripped = line
            .strip_prefix(MESSAGE_INDENT)
            .unwrap_or_else(|| line.trim_start());
        body.push(stripped);
    }
    body.join("\n")
}

fn inline_subject<S: AsRef<str>>(lines: &[S], header: &CommitHeader) -> String {
    let line = lines
        .get(header.line)
        .map_or("", |s| without_transport_cr(s.as_ref()));
    if let Some(caps) = oneline_subject_re().captures(line) {
        return caps[1].to_owned();
    }
    if !email_commit_re().is_match(line) {
        return String::new();
    }
    let mut subject: Option<String> = None;
    for item in &lines[header.line + 1..] {
        let h = without_transport_cr(item.as_ref());
        if h.is_empty() {
            break;
        }
        if let Some(ref mut subj) = subject {
            if h.chars().next().is_some_and(char::is_whitespace) {
                subj.push(' ');
                subj.push_str(h.trim());
            } else {
                break;
            }
        } else if let Some(rest) = h.strip_prefix("Subject:") {
            subject = Some(rest.trim_start().to_owned());
        }
    }
    match subject {
        None => String::new(),
        Some(s) => email_patch_prefix_re().replace(&s, "").trim().to_owned(),
    }
}

/// Map each commit hash found in `lines` to its subject line across standard, compact,
/// and `git format-patch` email commit headers.
pub fn commit_subjects<S: AsRef<str>>(lines: &[S]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for m in find_commit_messages(lines) {
        let first = lines
            .get(m.start)
            .map_or("", |s| without_transport_cr(s.as_ref()))
            .trim();
        if !first.is_empty() && !out.contains_key(&m.sha) {
            out.insert(m.sha, first.to_owned());
        }
    }
    for header in find_commit_headers(lines) {
        if out.contains_key(&header.sha) {
            continue;
        }
        let subject = inline_subject(lines, &header);
        if !subject.is_empty() {
            out.insert(header.sha, subject);
        }
    }
    out
}

fn collect_non_hunk_lines<'a>(
    text: &'a str,
    line_starts: Option<&[usize]>,
    model: &DiffModel,
) -> (Vec<&'a str>, Vec<usize>) {
    let mut hunks = model
        .files
        .iter()
        .flat_map(|f| f.hunks.iter())
        .filter(|h| h.header_line < h.end_line);
    let mut gap_lines = Vec::new();
    let mut gap_indices = Vec::new();

    if let Some(starts) = line_starts {
        let total = starts.len();
        let mut next_line = 0usize;
        for hunk in hunks {
            let skip_start = (hunk.header_line + 1).min(total);
            for idx in next_line..skip_start {
                gap_lines.push(slice_line(text, starts, idx).unwrap_or(""));
                gap_indices.push(idx);
            }
            next_line = next_line.max(hunk.end_line.saturating_add(1)).min(total);
        }
        for idx in next_line..total {
            gap_lines.push(slice_line(text, starts, idx).unwrap_or(""));
            gap_indices.push(idx);
        }
    } else {
        let mut current_hunk = hunks.next();
        for (idx, line) in text.split('\n').enumerate() {
            while let Some(h) = current_hunk
                && idx > h.end_line
            {
                current_hunk = hunks.next();
            }
            if let Some(h) = current_hunk
                && idx > h.header_line
            {
                continue;
            }
            gap_lines.push(line);
            gap_indices.push(idx);
        }
    }
    (gap_lines, gap_indices)
}

/// Locate commit headers in `text`, skipping verified diff hunk bodies from `model`.
pub fn find_commit_headers_for_diff(
    text: &str,
    line_starts: Option<&[usize]>,
    model: &DiffModel,
) -> Vec<CommitHeader> {
    let (gap_lines, gap_indices) = collect_non_hunk_lines(text, line_starts, model);
    let mut headers = find_commit_headers(&gap_lines);
    for h in &mut headers {
        h.line = gap_indices[h.line];
    }
    headers
}

/// Map each commit hash in `text` to its subject line, skipping verified diff hunk bodies.
pub fn commit_subjects_for_diff(
    text: &str,
    line_starts: Option<&[usize]>,
    model: &DiffModel,
) -> HashMap<String, String> {
    let (gap_lines, _) = collect_non_hunk_lines(text, line_starts, model);
    commit_subjects(&gap_lines)
}

/// Locate indented commit-message blocks in `text`, skipping verified diff hunk bodies.
pub fn find_commit_messages_for_diff(
    text: &str,
    line_starts: Option<&[usize]>,
    model: &DiffModel,
) -> Vec<CommitMessage> {
    let (gap_lines, gap_indices) = collect_non_hunk_lines(text, line_starts, model);
    let mut messages = find_commit_messages(&gap_lines);
    for m in &mut messages {
        m.start = gap_indices[m.start];
        m.end = gap_indices[m.end];
    }
    messages
}

/// Locate syntactically valid email commit envelopes in `text`, skipping verified diff hunk bodies.
pub fn find_commit_header_candidates_for_diff(
    text: &str,
    line_starts: Option<&[usize]>,
    model: &DiffModel,
) -> Vec<CommitHeader> {
    let (gap_lines, gap_indices) = collect_non_hunk_lines(text, line_starts, model);
    let mut candidates = find_commit_header_candidates(&gap_lines);
    for c in &mut candidates {
        c.line = gap_indices[c.line];
    }
    candidates
}

/// Whether `sha` and `head` agree over a common prefix of at least 4 hex characters.
pub fn same_commit(sha: &str, head: &str) -> bool {
    let n = sha.len().min(head.len());
    n >= 4 && sha.as_bytes()[..n] == head.as_bytes()[..n]
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Compute Git's SHA-1 blob object name (`blob <len>\0<bytes>`) using `ring`.
pub fn git_blob_sha1(bytes: &[u8]) -> String {
    let header = format!("blob {}\0", bytes.len());
    let mut ctx = DigestContext::new(&SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(header.as_bytes());
    ctx.update(bytes);
    hex_encode(ctx.finish().as_ref())
}

/// Outcome of a successful `HEAD` commit amend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmendResult {
    pub status: String,
    pub head: String,
}

/// Git operations required by the diff and commit-message editor.
pub trait GitRunner: Send + Sync {
    fn head_sha(&self) -> Option<String>;

    fn head_ref(&self) -> Option<String> {
        None
    }

    fn supports_resolve_commit(&self) -> bool {
        false
    }

    fn resolve_commit(&self, _sha: &str) -> Option<String> {
        None
    }

    fn repo_root(&self) -> Option<String> {
        None
    }

    fn supports_commit_matches_diff(&self) -> bool {
        false
    }

    fn commit_matches_diff(
        &self,
        _commit: &str,
        _old_path: Option<&str>,
        _new_path: Option<&str>,
        _old_object: &str,
        _new_object: &str,
    ) -> bool {
        false
    }

    fn file_at_commit(&self, commit: &str, path: &str) -> Result<Option<String>, String>;

    fn apply_file_changes(
        &self,
        committed: &str,
        before: &str,
        after: &str,
        path: &str,
    ) -> Result<String, String>;

    fn amend_commit(
        &self,
        message: Option<&str>,
        files: &HashMap<String, String>,
        expected_head: &str,
        expected_ref: Option<&str>,
        expected_workspace: Option<&HashMap<String, Vec<u8>>>,
    ) -> Result<AmendResult, String>;
}

/// Filesystem operations used by [`real_git_with_fs`] when releasing locks and removing
/// temporary paths, injectable so tests can simulate cleanup or lock-release failures.
pub trait GitFileSystem: Send + Sync {
    fn remove(&self, path: &Path, recursive: bool) -> Result<(), String>;
    fn rename(&self, old_path: &Path, new_path: &Path) -> Result<(), String>;
}

pub struct DefaultGitFileSystem;

impl GitFileSystem for DefaultGitFileSystem {
    fn remove(&self, path: &Path, recursive: bool) -> Result<(), String> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() && recursive => {
                fs::remove_dir_all(path).map_err(|e| e.to_string())
            }
            Ok(meta) if meta.is_dir() => fs::remove_dir(path).map_err(|e| e.to_string()),
            Ok(_) => fs::remove_file(path).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn rename(&self, old_path: &Path, new_path: &Path) -> Result<(), String> {
        fs::rename(old_path, new_path).map_err(|e| e.to_string())
    }
}

fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        static FALLBACK: AtomicU64 = AtomicU64::new(1);
        let a = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let b = FALLBACK.fetch_add(1, Ordering::Relaxed) ^ (u64::from(std::process::id()) << 32);
        bytes[..8].copy_from_slice(&a.to_le_bytes());
        bytes[8..].copy_from_slice(&b.to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

fn make_temp_dir(prefix: &str) -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    for _ in 0..64 {
        let candidate = base.join(format!("{prefix}{}", random_uuid()));
        match DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("Could not create a unique temporary directory.".to_owned())
}

fn make_temp_file(dir: &Path, prefix: &str) -> Result<PathBuf, String> {
    for _ in 0..64 {
        let candidate = dir.join(format!("{prefix}{}", random_uuid()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("Could not create a unique temporary file.".to_owned())
}

pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut rooted = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                out.push(comp.as_os_str());
                rooted = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn lexical_relative_within(base: &Path, target: &Path) -> Option<String> {
    let norm_base = lexical_normalize(base);
    let norm_target = lexical_normalize(target);
    let rel = norm_target.strip_prefix(&norm_base).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ObjectEntry {
    mode: String,
    object: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IndexEntry {
    mode: String,
    object: String,
    assume_unchanged: bool,
    skip_worktree: bool,
}

struct CmdResult {
    code: i32,
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

struct RealGit {
    cwd: PathBuf,
    fs: Arc<dyn GitFileSystem>,
}

impl RealGit {
    fn run_raw(
        &self,
        args: &[&str],
        extra_env: Option<&[(&str, &str)]>,
        command_cwd: &Path,
    ) -> Result<CmdResult, String> {
        let mut cmd = Command::new("git");
        clear_local_git_env(&mut cmd);
        cmd.args(args)
            .current_dir(command_cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(vars) = extra_env {
            for &(k, v) in vars {
                cmd.env(k, v);
            }
        }
        let output = cmd.output().map_err(|e| e.to_string())?;
        Ok(CmdResult {
            code: output.status.code().unwrap_or(1),
            success: output.status.success(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    fn run_bytes(
        &self,
        args: &[&str],
        extra_env: Option<&[(&str, &str)]>,
        command_cwd: &Path,
    ) -> Result<Vec<u8>, String> {
        let r = self.run_raw(args, extra_env, command_cwd)?;
        if !r.success {
            let err = String::from_utf8_lossy(&r.stderr).trim().to_owned();
            if err.is_empty() {
                return Err(format!("git {} failed", args.first().copied().unwrap_or("command")));
            }
            return Err(err);
        }
        Ok(r.stdout)
    }

    fn run_text(
        &self,
        args: &[&str],
        extra_env: Option<&[(&str, &str)]>,
        command_cwd: &Path,
    ) -> Result<String, String> {
        let bytes = self.run_bytes(args, extra_env, command_cwd)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn get_repo_root(&self) -> Result<PathBuf, String> {
        let raw = self.run_text(&["rev-parse", "--show-toplevel"], None, &self.cwd)?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("git repository root is unavailable".to_owned());
        }
        let root_path = PathBuf::from(trimmed);
        Ok(fs::canonicalize(&root_path).unwrap_or(root_path))
    }

    fn repo_path(&self, path: &str) -> Result<String, String> {
        let p = Path::new(path);
        if !p.is_absolute() {
            return Err(format!("git amend path is not absolute: {path}"));
        }
        // Reject explicit `..` components in the lexical path so a path like `/repo/../alias/f`
        // that traverses above the repository root cannot masquerade as inside it.
        let root = self.get_repo_root()?;
        let mut lexical_root: Option<PathBuf> = None;
        let mut ancestor_opt = p.parent().map(Path::to_path_buf);
        while let Some(ancestor) = ancestor_opt {
            if !ancestor
                .components()
                .any(|c| matches!(c, Component::ParentDir))
                && let Ok(canon) = fs::canonicalize(&ancestor)
                && canon == root
            {
                lexical_root = Some(ancestor.clone());
            }
            match ancestor.parent() {
                Some(parent) if parent != ancestor => ancestor_opt = Some(parent.to_path_buf()),
                _ => break,
            }
        }
        let Some(lex_root) = lexical_root else {
            return Err(format!("git amend path is outside the repository: {path}"));
        };
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!("git amend path is outside the repository: {path}"));
        }
        let Some(rel) = lexical_relative_within(&lex_root, p) else {
            return Err(format!("git amend path is outside the repository: {path}"));
        };
        let canonical_path = match fs::canonicalize(p) {
            Ok(c) => c,
            Err(_) => {
                if fs::symlink_metadata(p).is_ok() {
                    return Err(format!("git amend path is outside the repository: {path}"));
                }
                let parent = p
                    .parent()
                    .ok_or_else(|| format!("git amend path is outside the repository: {path}"))?;
                let file_name = p
                    .file_name()
                    .ok_or_else(|| format!("git amend path is outside the repository: {path}"))?;
                let canon_parent = fs::canonicalize(parent)
                    .map_err(|_| format!("git amend path is outside the repository: {path}"))?;
                canon_parent.join(file_name)
            }
        };
        if lexical_relative_within(&root, &canonical_path).is_none() {
            return Err(format!("git amend path is outside the repository: {path}"));
        }
        Ok(rel)
    }

    fn index_entry(
        &self,
        path: &str,
        extra_env: Option<&[(&str, &str)]>,
    ) -> Result<Option<IndexEntry>, String> {
        let root = self.get_repo_root()?;
        let raw = self.run_text(
            &["--literal-pathspecs", "ls-files", "--stage", "-z", "--", path],
            extra_env,
            &root,
        )?;
        let entries: Vec<&str> = raw.split('\0').filter(|e| !e.is_empty()).collect();
        if entries.is_empty() {
            return Ok(None);
        }
        if entries.len() != 1 {
            return Err(format!("git index has unmerged entries for {path}"));
        }
        static STAGE_RE: OnceLock<Regex> = OnceLock::new();
        let stage_re = STAGE_RE
            .get_or_init(|| Regex::new(r"^([0-7]{6}) ([0-9a-f]+) ([0-3])\t").expect("stage re"));
        let Some(caps) = stage_re.captures(entries[0]) else {
            return Err(format!("git index has an unmerged entry for {path}"));
        };
        if &caps[3] != "0" {
            return Err(format!("git index has an unmerged entry for {path}"));
        }
        let verbose_raw = self.run_text(
            &["--literal-pathspecs", "ls-files", "-v", "-z", "--", path],
            extra_env,
            &root,
        )?;
        let status_raw = self.run_text(
            &["--literal-pathspecs", "ls-files", "-t", "-z", "--", path],
            extra_env,
            &root,
        )?;
        let verbose_tag = verbose_raw.chars().next();
        let status_tag = status_raw.chars().next();
        let assume_unchanged =
            verbose_tag.is_some_and(|ch| ch.to_uppercase().next() != Some(ch));
        let skip_worktree = status_tag == Some('S');
        Ok(Some(IndexEntry {
            mode: caps[1].to_owned(),
            object: caps[2].to_owned(),
            assume_unchanged,
            skip_worktree,
        }))
    }

    fn tree_entry(&self, commit: &str, path: &str) -> Result<Option<ObjectEntry>, String> {
        let root = self.get_repo_root()?;
        let raw = self.run_text(
            &["--literal-pathspecs", "ls-tree", "-z", commit, "--", path],
            None,
            &root,
        )?;
        let entries: Vec<&str> = raw.split('\0').filter(|e| !e.is_empty()).collect();
        if entries.is_empty() {
            return Ok(None);
        }
        if entries.len() != 1 {
            return Err(format!("git tree has more than one entry for {path}"));
        }
        static TREE_RE: OnceLock<Regex> = OnceLock::new();
        let tree_re = TREE_RE.get_or_init(|| {
            Regex::new(r"^([0-7]{6}) (?:blob|commit) ([0-9a-f]+)\t").expect("tree re")
        });
        let Some(caps) = tree_re.captures(entries[0]) else {
            return Err(format!("git tree entry is invalid for {path}"));
        };
        Ok(Some(ObjectEntry {
            mode: caps[1].to_owned(),
            object: caps[2].to_owned(),
        }))
    }

    fn read_filtered_blob(
        &self,
        object: &str,
        path: &str,
    ) -> Result<DecodedLanguageSource, String> {
        let root = self.get_repo_root()?;
        let path_arg = format!("--path={path}");
        let bytes = self.run_bytes(
            &["cat-file", "--filters", &path_arg, object],
            None,
            &root,
        )?;
        let by_file = lookup_language_for_file(Some(path));
        if let Some(reason) = by_file.read_only_reason() {
            return Err(reason.to_owned());
        }
        if by_file.input_kind() == LanguageInputKind::Bytes || probe_is_binary(&bytes) {
            return Err("Binary files are read-only.".to_owned());
        }
        decode_with_decoder(by_file.decoder_id(), &bytes)
    }

    fn set_index_entry(
        &self,
        path: &str,
        entry: Option<&IndexEntry>,
        extra_env: Option<&[(&str, &str)]>,
    ) -> Result<(), String> {
        let root = self.get_repo_root()?;
        let Some(entry) = entry else {
            self.run_text(
                &[
                    "--literal-pathspecs",
                    "update-index",
                    "--force-remove",
                    "--",
                    path,
                ],
                extra_env,
                &root,
            )?;
            return Ok(());
        };
        self.run_text(
            &[
                "--literal-pathspecs",
                "update-index",
                "--no-assume-unchanged",
                "--no-skip-worktree",
                "--",
                path,
            ],
            extra_env,
            &root,
        )?;
        let cacheinfo = format!("{},{},{}", entry.mode, entry.object, path);
        self.run_text(
            &["update-index", "--add", "--cacheinfo", &cacheinfo],
            extra_env,
            &root,
        )?;
        let mut flags = Vec::new();
        if entry.assume_unchanged {
            flags.push("--assume-unchanged");
        }
        if entry.skip_worktree {
            flags.push("--skip-worktree");
        }
        if !flags.is_empty() {
            let mut args = vec!["--literal-pathspecs", "update-index"];
            args.extend(flags);
            args.push("--");
            args.push(path);
            self.run_text(&args, extra_env, &root)?;
        }
        Ok(())
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

#[derive(Clone, Debug)]
struct TextChange {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    old_lines: Vec<String>,
    new_lines: Vec<String>,
}

#[derive(Clone, Debug)]
struct CommitLineage {
    author: String,
    encoding: String,
    parents: Vec<String>,
}

fn parse_commit_lineage(raw: &str) -> CommitLineage {
    let header = match raw.find("\n\n") {
        Some(sep) => &raw[..sep],
        None => raw,
    };
    let mut author = String::new();
    let mut encoding = "UTF-8".to_owned();
    let mut parents = Vec::new();
    for line in header.split('\n') {
        if author.is_empty() && line.starts_with("author ") {
            author = line.to_owned();
        } else if let Some(enc) = line.strip_prefix("encoding ") {
            encoding = enc.to_owned();
        } else if line.starts_with("parent ") {
            parents.push(line.to_owned());
        }
    }
    CommitLineage {
        author,
        encoding,
        parents,
    }
}

fn commit_message_bytes(raw: &[u8]) -> &[u8] {
    for i in 0..raw.len().saturating_sub(1) {
        if raw[i] == b'\n' && raw[i + 1] == b'\n' {
            return &raw[i + 2..];
        }
    }
    &[]
}

#[derive(Clone, Debug)]
struct ReflogTransition {
    ref_name: String,
    old: String,
    object: String,
    marked: bool,
    sequence: usize,
}

fn marker_tip(ref_transitions: &[ReflogTransition], anchor: &ReflogTransition) -> String {
    let mut tip = anchor.object.clone();
    let Some(start) = ref_transitions
        .iter()
        .position(|e| e.sequence == anchor.sequence)
    else {
        return tip;
    };
    for next in &ref_transitions[start + 1..] {
        if !next.marked {
            break;
        }
        let both_zeros = next.old == next.object
            && !next.object.is_empty()
            && next.object.bytes().all(|b| b == b'0');
        if next.old != tip && !both_zeros {
            break;
        }
        tip = next.object.clone();
    }
    tip
}

impl GitRunner for RealGit {
    fn head_sha(&self) -> Option<String> {
        let out = self.run_text(&["rev-parse", "HEAD"], None, &self.cwd).ok()?;
        let trimmed = out.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    fn head_ref(&self) -> Option<String> {
        let out = self
            .run_text(&["rev-parse", "--symbolic-full-name", "HEAD"], None, &self.cwd)
            .ok()?;
        let trimmed = out.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    fn supports_resolve_commit(&self) -> bool {
        true
    }

    fn resolve_commit(&self, sha: &str) -> Option<String> {
        if !object_id_re().is_match(sha) {
            return None;
        }
        let spec = format!("{sha}^{{commit}}");
        let out = self
            .run_text(&["rev-parse", "--verify", &spec], None, &self.cwd)
            .ok()?;
        let trimmed = out.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    fn repo_root(&self) -> Option<String> {
        self.get_repo_root()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn supports_commit_matches_diff(&self) -> bool {
        true
    }

    fn commit_matches_diff(
        &self,
        commit: &str,
        old_path: Option<&str>,
        new_path: Option<&str>,
        old_object: &str,
        new_object: &str,
    ) -> bool {
        if !object_id_re().is_match(old_object) || !object_id_re().is_match(new_object) {
            return false;
        }
        let spec = format!("{commit}^{{commit}}");
        let Ok(resolved_raw) = self.run_text(&["rev-parse", "--verify", &spec], None, &self.cwd)
        else {
            return false;
        };
        let resolved = resolved_raw.trim();
        let Ok(rev_list) = self.run_text(
            &["rev-list", "--parents", "-n", "1", resolved],
            None,
            &self.cwd,
        ) else {
            return false;
        };
        let parent = rev_list.trim().split(' ').nth(1);
        let old_entry = match (parent, old_path) {
            (Some(p), Some(op)) => match self.tree_entry(p, op) {
                Ok(e) => e,
                Err(_) => return false,
            },
            _ => None,
        };
        let new_entry = match new_path {
            Some(np) => match self.tree_entry(resolved, np) {
                Ok(e) => e,
                Err(_) => return false,
            },
            None => None,
        };
        let matches_obj = |printed: &str, entry: Option<&ObjectEntry>| -> bool {
            if !printed.is_empty() && printed.bytes().all(|b| b == b'0') {
                entry.is_none()
            } else {
                entry.is_some_and(|e| same_commit(printed, &e.object))
            }
        };
        matches_obj(old_object, old_entry.as_ref()) && matches_obj(new_object, new_entry.as_ref())
    }

    fn file_at_commit(&self, commit: &str, path: &str) -> Result<Option<String>, String> {
        let rel = self.repo_path(path)?;
        let Some(entry) = self.tree_entry(commit, &rel)? else {
            return Ok(None);
        };
        let blob = self.read_filtered_blob(&entry.object, &rel)?;
        Ok(Some(blob.text))
    }

    fn apply_file_changes(
        &self,
        committed: &str,
        before: &str,
        after: &str,
        path: &str,
    ) -> Result<String, String> {
        if before == after {
            return Ok(committed.to_owned());
        }
        if committed == before {
            return Ok(after.to_owned());
        }
        let root = self.get_repo_root()?;
        let temp_dir = make_temp_dir("hixide-merge-")?;
        let committed_path = temp_dir.join("committed");
        let before_path = temp_dir.join("before");
        let after_path = temp_dir.join("after");

        let outcome = (|| -> Result<String, String> {
            fs::write(&committed_path, committed.as_bytes()).map_err(|e| e.to_string())?;
            fs::write(&before_path, before.as_bytes()).map_err(|e| e.to_string())?;
            fs::write(&after_path, after.as_bytes()).map_err(|e| e.to_string())?;

            let committed_s = committed_path.to_string_lossy();
            let before_s = before_path.to_string_lossy();
            let after_s = after_path.to_string_lossy();

            let result = self.run_raw(
                &[
                    "merge-file",
                    "-p",
                    "-L",
                    "committed version",
                    "-L",
                    "pager baseline",
                    "-L",
                    "pager version",
                    &committed_s,
                    &before_s,
                    &after_s,
                ],
                None,
                &root,
            )?;

            if result.code > 0 && result.code < 128 {
                let changes_between = |from: &str, to: &str| -> Result<Vec<TextChange>, String> {
                    let diff = self.run_raw(
                        &[
                            "diff",
                            "--no-index",
                            "--text",
                            "--no-color",
                            "--no-ext-diff",
                            "--no-textconv",
                            "--unified=0",
                            "--",
                            from,
                            to,
                        ],
                        None,
                        &root,
                    )?;
                    if diff.code == 0 {
                        return Ok(Vec::new());
                    }
                    if diff.code != 1 {
                        let err = String::from_utf8_lossy(&diff.stderr).trim().to_owned();
                        return Err(if err.is_empty() {
                            format!("Could not compare pager edits for {path}")
                        } else {
                            err
                        });
                    }
                    static HDR_RE: OnceLock<Regex> = OnceLock::new();
                    let hdr_re = HDR_RE.get_or_init(|| {
                        Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
                            .expect("u0 hunk re")
                    });
                    let stdout = String::from_utf8_lossy(&diff.stdout);
                    let mut changes: Vec<TextChange> = Vec::new();
                    for line in stdout.split('\n') {
                        if let Some(caps) = hdr_re.captures(line) {
                            let old_1: usize = caps[1].parse().unwrap_or(0);
                            let old_count: usize = caps
                                .get(2)
                                .map_or(1, |m| m.as_str().parse().unwrap_or(1));
                            let new_1: usize = caps[3].parse().unwrap_or(0);
                            let new_count: usize = caps
                                .get(4)
                                .map_or(1, |m| m.as_str().parse().unwrap_or(1));
                            changes.push(TextChange {
                                old_start: if old_count == 0 {
                                    old_1
                                } else {
                                    old_1.saturating_sub(1)
                                },
                                old_count,
                                new_start: if new_count == 0 {
                                    new_1
                                } else {
                                    new_1.saturating_sub(1)
                                },
                                new_count,
                                old_lines: Vec::new(),
                                new_lines: Vec::new(),
                            });
                            continue;
                        }
                        if let Some(cur) = changes.last_mut() {
                            if let Some(rest) = line.strip_prefix('-') {
                                cur.old_lines.push(rest.to_owned());
                            } else if let Some(rest) = line.strip_prefix('+') {
                                cur.new_lines.push(rest.to_owned());
                            }
                        }
                    }
                    if changes.iter().any(|c| {
                        c.old_lines.len() != c.old_count || c.new_lines.len() != c.new_count
                    }) {
                        return Err(format!("Could not parse pager edits for {path}"));
                    }
                    Ok(changes)
                };

                let workspace_changes = changes_between(&committed_s, &before_s)?;
                let pager_changes = changes_between(&before_s, &after_s)?;

                let conflicts = |pager: &TextChange, workspace: &TextChange| -> bool {
                    let pager_end = pager.old_start + pager.old_count;
                    let workspace_end = workspace.new_start + workspace.new_count;
                    if pager.old_count == 0 {
                        if workspace.old_count > 0
                            && workspace.new_count == 0
                            && pager.old_start == workspace.new_start
                        {
                            return true;
                        }
                        return workspace.new_count > 0
                            && pager.old_start > workspace.new_start
                            && pager.old_start < workspace_end;
                    }
                    if workspace.new_count == 0 {
                        return workspace.new_start > pager.old_start
                            && workspace.new_start < pager_end;
                    }
                    pager.old_start < workspace_end && workspace.new_start < pager_end
                };

                let map_boundary = |position: usize, is_start: bool| -> usize {
                    let mut delta: isize = 0;
                    for change in &workspace_changes {
                        let new_end = change.new_start + change.new_count;
                        let old_end = change.old_start + change.old_count;
                        if position < change.new_start {
                            return (position as isize - delta).max(0) as usize;
                        }
                        if position == change.new_start {
                            return if change.new_count == 0 && is_start {
                                old_end
                            } else {
                                change.old_start
                            };
                        }
                        if position == new_end {
                            return old_end;
                        }
                        delta += change.new_count as isize - change.old_count as isize;
                    }
                    (position as isize - delta).max(0) as usize
                };

                struct MappedChange {
                    change: TextChange,
                    original_index: usize,
                    mapped_start: usize,
                    mapped_end: usize,
                }

                let mut mapped = Vec::with_capacity(pager_changes.len());
                for (original_index, change) in pager_changes.into_iter().enumerate() {
                    if workspace_changes.iter().any(|w| conflicts(&change, w)) {
                        return Err(format!(
                            "Pager edits overlap workspace changes in {path}; no commit was amended."
                        ));
                    }
                    let mapped_start = map_boundary(change.old_start, true);
                    let mapped_end = map_boundary(change.old_start + change.old_count, false);
                    mapped.push(MappedChange {
                        change,
                        original_index,
                        mapped_start,
                        mapped_end,
                    });
                }

                let mut lines: Vec<String> = if committed.is_empty() {
                    Vec::new()
                } else {
                    let body = committed.strip_suffix('\n').unwrap_or(committed);
                    if body.is_empty() {
                        vec![String::new()]
                    } else {
                        body.split('\n').map(str::to_owned).collect()
                    }
                };

                mapped.sort_by(|a, b| {
                    b.mapped_start
                        .cmp(&a.mapped_start)
                        .then_with(|| b.original_index.cmp(&a.original_index))
                });

                for item in mapped {
                    if item.mapped_end > lines.len()
                        || lines[item.mapped_start..item.mapped_end] != item.change.old_lines[..]
                    {
                        return Err(format!(
                            "Pager edits overlap committed changes in {path}; no commit was amended."
                        ));
                    }
                    lines.splice(item.mapped_start..item.mapped_end, item.change.new_lines);
                }

                let final_newline = if before.ends_with('\n') == after.ends_with('\n') {
                    committed.ends_with('\n')
                } else {
                    after.ends_with('\n')
                };
                let mut merged = lines.join("\n");
                if final_newline {
                    merged.push('\n');
                }
                return Ok(merged);
            }

            if !result.success {
                let err = String::from_utf8_lossy(&result.stderr).trim().to_owned();
                return Err(if err.is_empty() {
                    format!("Could not apply pager edits to {path}")
                } else {
                    err
                });
            }
            Ok(String::from_utf8_lossy(&result.stdout).into_owned())
        })();

        let _ = self.fs.remove(&temp_dir, true);
        outcome
    }

    fn amend_commit(
        &self,
        message: Option<&str>,
        files: &HashMap<String, String>,
        expected_head: &str,
        expected_ref: Option<&str>,
        expected_workspace: Option<&HashMap<String, Vec<u8>>>,
    ) -> Result<AmendResult, String> {
        let root = self.get_repo_root()?;
        let reference_storage = self
            .run_text(&["config", "--get", "extensions.refStorage"], None, &root)
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "files".to_owned());
        if reference_storage != "files" && reference_storage != "reftable" {
            return Err(format!(
                "Git reference storage '{reference_storage}' cannot be amended safely; no commit was amended."
            ));
        }
        let file_backed_refs = reference_storage == "files";
        let old_head = self
            .run_text(&["rev-parse", "HEAD"], None, &root)?
            .trim()
            .to_owned();
        if !same_commit(expected_head, &old_head) {
            return Err("HEAD moved before the amend began; no commit was amended.".to_owned());
        }
        let target_ref = self
            .run_text(&["rev-parse", "--symbolic-full-name", "HEAD"], None, &root)?
            .trim()
            .to_owned();
        if let Some(exp_ref) = expected_ref
            && target_ref != exp_ref
        {
            return Err("HEAD now names a different branch; no commit was amended.".to_owned());
        }

        let temp_dir = make_temp_dir("hixide-amend-")?;
        let temp_index = temp_dir.join("index");
        let temp_index_str = temp_index.to_string_lossy().into_owned();
        let reference_journal = temp_dir.join("reference-transactions");
        let reference_journal_str = reference_journal.to_string_lossy().into_owned();
        let hook_proxy_marker = random_uuid();

        let install_hook_proxy = || -> Result<PathBuf, String> {
            let configured_hooks_path = self
                .run_text(
                    &["config", "--null", "--path", "--get", "core.hooksPath"],
                    None,
                    &root,
                )
                .ok()
                .map(|v| v.strip_suffix('\0').unwrap_or(&v).to_owned());
            let hooks_path: Option<PathBuf> = match configured_hooks_path.as_deref() {
                None => {
                    let p = self
                        .run_text(
                            &["rev-parse", "--path-format=absolute", "--git-path", "hooks"],
                            None,
                            &root,
                        )?
                        .trim()
                        .to_owned();
                    Some(PathBuf::from(p))
                }
                Some("") => None,
                Some(configured) => {
                    let cp = Path::new(configured);
                    Some(if cp.is_absolute() {
                        cp.to_path_buf()
                    } else {
                        root.join(cp)
                    })
                }
            };

            let proxy_start = format!("'hixide.hookProxyStart'='{hook_proxy_marker}'");
            let proxy_end = format!("'hixide.hookProxyEnd'='{hook_proxy_marker}'");
            let strip_proxy_config = format!(
                "hixide_proxy_start={}\nhixide_proxy_end={}\ncase \"${{GIT_CONFIG_PARAMETERS-}}\" in\n  *\"$hixide_proxy_start\"*\"$hixide_proxy_end\"*) ;;\n  *) exit 1 ;;\nesac\nhixide_config_prefix=${{GIT_CONFIG_PARAMETERS%%\"$hixide_proxy_start\"*}}\nhixide_config_after_start=${{GIT_CONFIG_PARAMETERS#*\"$hixide_proxy_start\"}}\nhixide_config_suffix=${{hixide_config_after_start#*\"$hixide_proxy_end\"}}\nGIT_CONFIG_PARAMETERS=$hixide_config_prefix$hixide_config_suffix\nexport GIT_CONFIG_PARAMETERS\n",
                shell_quote(&proxy_start),
                shell_quote(&proxy_end),
            );
            let source_git_dir = self
                .run_text(
                    &["rev-parse", "--path-format=absolute", "--absolute-git-dir"],
                    None,
                    &root,
                )?
                .trim_end_matches(['\r', '\n'])
                .to_owned();

            let foreign_hook_route = |name: &str| -> String {
                format!(
                    "current_git_dir=$(git rev-parse --path-format=absolute --absolute-git-dir 2>/dev/null) || exit 1\nif test \"$current_git_dir\" != {}; then\n  {}\n  hooks_path=$(git config --path --get core.hooksPath)\n  config_status=$?\n  if test \"$config_status\" -eq 1; then\n    hooks_path=$(git rev-parse --path-format=absolute --git-path hooks) || exit 1\n  elif test \"$config_status\" -ne 0; then\n    exit \"$config_status\"\n  elif test -z \"$hooks_path\"; then\n    exit 0\n  fi\n  case \"$hooks_path\" in\n    /*|[A-Za-z]:/*) ;;\n    *)\n      hook_root=$(git rev-parse --show-toplevel 2>/dev/null) ||\n        hook_root=$(git rev-parse --absolute-git-dir) || exit 1\n      hooks_path=\"$hook_root/$hooks_path\"\n      ;;\n  esac\n  foreign_hook=\"$hooks_path/{name}\"\n  if test -x \"$foreign_hook\"; then\n    exec \"$foreign_hook\" \"$@\"\n  fi\n  exit 0\nfi\n",
                    shell_quote(&source_git_dir),
                    strip_proxy_config,
                )
            };

            let hook_names = [
                "applypatch-msg",
                "pre-applypatch",
                "post-applypatch",
                "pre-commit",
                "pre-merge-commit",
                "prepare-commit-msg",
                "commit-msg",
                "post-commit",
                "pre-rebase",
                "post-checkout",
                "post-merge",
                "pre-push",
                "pre-receive",
                "update",
                "proc-receive",
                "post-receive",
                "post-update",
                "push-to-checkout",
                "pre-auto-gc",
                "post-rewrite",
                "sendemail-validate",
                "fsmonitor-watchman",
                "p4-changelist",
                "p4-prepare-changelist",
                "p4-post-changelist",
                "p4-pre-submit",
                "post-index-change",
            ];
            let missing_ref_object = "0".repeat(old_head.len());
            let capture_target = |variable: &str| -> String {
                format!(
                    "{variable}=$(git rev-parse --verify {} 2>/dev/null) || {variable}={missing_ref_object}\n",
                    shell_quote(&target_ref),
                )
            };
            let record_target_transition = format!(
                "if test \"$hixide_target_before\" != \"$hixide_target_after\"; then\n  printf '%s %s %s\\n' \"$hixide_target_before\" \"$hixide_target_after\" {} >> {} || exit 1\nfi\n",
                shell_quote(&target_ref),
                shell_quote(&reference_journal_str),
            );

            let proxy_path = temp_dir.join("hooks");
            fs::create_dir(&proxy_path).map_err(|e| e.to_string())?;
            for name in hook_names {
                let run_original = match hooks_path.as_ref() {
                    None => String::new(),
                    Some(hp) => {
                        let orig = shell_quote(&hp.join(name).to_string_lossy());
                        format!("if test -x {orig}; then\n  {orig} \"$@\"\n  status=$?\nfi\n")
                    }
                };
                let wrapper = proxy_path.join(name);
                let script = format!(
                    "#!/bin/sh\n{}{}{}status=0\n{}{}{}exit \"$status\"\n",
                    foreign_hook_route(name),
                    capture_target("hixide_target_before"),
                    strip_proxy_config,
                    run_original,
                    capture_target("hixide_target_after"),
                    record_target_transition,
                );
                fs::write(&wrapper, script.as_bytes()).map_err(|e| e.to_string())?;
                fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))
                    .map_err(|e| e.to_string())?;
            }

            let run_original_rt = match hooks_path.as_ref() {
                None => String::new(),
                Some(hp) => {
                    let orig = shell_quote(&hp.join("reference-transaction").to_string_lossy());
                    format!(
                        "if test -x {orig}; then\n  {orig} \"$@\" < \"$payload\"\nstatus=$?\nfi\n"
                    )
                }
            };
            let payload_prefix = format!("{reference_journal_str}.payload");
            let wrapper_rt = proxy_path.join("reference-transaction");
            let script_rt = format!(
                "#!/bin/sh\n{}payload={}.$$\ncat > \"$payload\" || exit 1\nstatus=0\nif test \"${{1-}}\" = committed; then\n  cat \"$payload\" >> {} || exit 1\nfi\n{}{}{}{}{}rm -f \"$payload\"\nexit \"$status\"\n",
                foreign_hook_route("reference-transaction"),
                shell_quote(&payload_prefix),
                shell_quote(&reference_journal_str),
                capture_target("hixide_target_before"),
                strip_proxy_config,
                run_original_rt,
                capture_target("hixide_target_after"),
                record_target_transition,
            );
            fs::write(&wrapper_rt, script_rt.as_bytes()).map_err(|e| e.to_string())?;
            fs::set_permissions(&wrapper_rt, fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
            Ok(proxy_path)
        };

        let hook_proxy = match install_hook_proxy() {
            Ok(p) => p,
            Err(detail) => {
                let _ = self.fs.remove(&temp_dir, true);
                return Err(format!(
                    "Could not prepare Git hooks for the amend; no commit was amended: {detail}"
                ));
            }
        };

        struct PreparedFile {
            path: String,
            commit: ObjectEntry,
            before: Option<IndexEntry>,
            after: Option<IndexEntry>,
        }

        let mut content_number = 0usize;
        let mut write_temp_content = |contents: &[u8]| -> Result<PathBuf, String> {
            let p = temp_dir.join(format!("content-{content_number}"));
            content_number += 1;
            fs::write(&p, contents).map_err(|e| e.to_string())?;
            Ok(p)
        };

        let mut committed_head: Option<String> = None;
        let mut published_ref: Option<String> = None;
        let mut rollback_head: Option<String> = None;
        let mut ref_updated = false;
        let mut index_lock: Option<PathBuf> = None;
        let mut owns_index_lock = false;
        let mut prepared_index: Option<PathBuf> = None;
        let mut reference_locks: Vec<PathBuf> = Vec::new();

        let release_reference_locks = |locks: &mut Vec<PathBuf>, fs_ops: &dyn GitFileSystem| -> Vec<String> {
            let mut errors = Vec::new();
            while let Some(lock) = locks.pop() {
                if let Err(err) = fs_ops.remove(&lock, false) {
                    let parent = lock.parent().unwrap_or_else(|| Path::new("."));
                    let quarantine = parent.join(format!(".hixide-lock-{}", random_uuid()));
                    match fs_ops.rename(&lock, &quarantine) {
                        Ok(()) => errors.push(format!(
                            "{err}; moved the lock to {}",
                            quarantine.to_string_lossy()
                        )),
                        Err(rename_err) => errors.push(format!(
                            "{err}; could not move the lock: {rename_err}"
                        )),
                    }
                }
            }
            errors
        };

        let mut sorted_files: Vec<(&String, &String)> = files.iter().collect();
        sorted_files.sort_by_key(|(a, _)| *a);

        let attempt = (|| -> Result<AmendResult, String> {
            let mut prepared = Vec::with_capacity(sorted_files.len());
            for (absolute, contents) in sorted_files {
                let path = self.repo_path(absolute)?;
                let Some(head_entry) = self.tree_entry(&old_head, &path)? else {
                    return Err(format!("git commit does not contain {path}"));
                };
                let before = self.index_entry(&path, None)?;
                if let Some(ref b) = before {
                    let b_mode = u32::from_str_radix(&b.mode, 8).unwrap_or(0);
                    let h_mode = u32::from_str_radix(&head_entry.mode, 8).unwrap_or(0);
                    if (b_mode & 0o170000) != (h_mode & 0o170000) {
                        return Err(format!(
                            "Pager edits conflict with a staged file type change in {path}; no commit was amended."
                        ));
                    }
                }
                let head_blob = self.read_filtered_blob(&head_entry.object, &path)?;
                let indexed_blob = match before.as_ref() {
                    Some(b) => Some(self.read_filtered_blob(&b.object, &path)?),
                    None => None,
                };

                let merge_index = |indexed: &str,
                                   original: &str,
                                   amended: &str,
                                   write_fn: &mut dyn FnMut(&[u8]) -> Result<PathBuf, String>|
                 -> Result<String, String> {
                    if indexed == original {
                        return Ok(amended.to_owned());
                    }
                    if indexed == amended || amended == original {
                        return Ok(indexed.to_owned());
                    }
                    let f_idx = write_fn(indexed.as_bytes())?;
                    let f_orig = write_fn(original.as_bytes())?;
                    let f_amend = write_fn(amended.as_bytes())?;
                    let res = self.run_raw(
                        &[
                            "merge-file",
                            "-p",
                            "-L",
                            "staged version",
                            "-L",
                            "current HEAD",
                            "-L",
                            "pager version",
                            &f_idx.to_string_lossy(),
                            &f_orig.to_string_lossy(),
                            &f_amend.to_string_lossy(),
                        ],
                        None,
                        &root,
                    )?;
                    if res.code > 0 && res.code < 128 {
                        return Err(format!(
                            "Pager edits conflict with staged changes in {path}; no commit was amended."
                        ));
                    }
                    if !res.success {
                        let err = String::from_utf8_lossy(&res.stderr).trim().to_owned();
                        return Err(if err.is_empty() {
                            format!("Could not merge staged changes in {path}")
                        } else {
                            err
                        });
                    }
                    Ok(String::from_utf8_lossy(&res.stdout).into_owned())
                };

                let hash_blob = |text: &str,
                                 source: &DecodedLanguageSource,
                                 write_fn: &mut dyn FnMut(&[u8]) -> Result<PathBuf, String>|
                 -> Result<String, String> {
                    let encoded = source.encode(text)?;
                    let content_path = write_fn(&encoded)?;
                    let path_flag = format!("--path={path}");
                    Ok(self
                        .run_text(
                            &[
                                "hash-object",
                                "-w",
                                &path_flag,
                                &content_path.to_string_lossy(),
                            ],
                            None,
                            &root,
                        )?
                        .trim()
                        .to_owned())
                };

                let after = match (before.as_ref(), indexed_blob.as_ref()) {
                    (Some(b), Some(idx_blob)) => {
                        let merged = merge_index(
                            &idx_blob.text,
                            &head_blob.text,
                            contents,
                            &mut write_temp_content,
                        )?;
                        let obj = hash_blob(&merged, idx_blob, &mut write_temp_content)?;
                        Some(IndexEntry {
                            mode: b.mode.clone(),
                            object: obj,
                            assume_unchanged: b.assume_unchanged,
                            skip_worktree: b.skip_worktree,
                        })
                    }
                    _ => None,
                };

                let commit_obj = hash_blob(contents, &head_blob, &mut write_temp_content)?;
                prepared.push(PreparedFile {
                    path,
                    commit: ObjectEntry {
                        mode: head_entry.mode,
                        object: commit_obj,
                    },
                    before,
                    after,
                });
            }

            let temp_env = [("GIT_INDEX_FILE", temp_index_str.as_str())];
            self.run_text(&["read-tree", &old_head], Some(&temp_env), &root)?;
            for file in &prepared {
                let cacheinfo = format!(
                    "{},{},{}",
                    file.commit.mode, file.commit.object, file.path
                );
                self.run_text(
                    &["update-index", "--add", "--cacheinfo", &cacheinfo],
                    Some(&temp_env),
                    &root,
                )?;
            }
            let expected_tree = self
                .run_text(&["write-tree"], Some(&temp_env), &root)?
                .trim()
                .to_owned();

            let old_commit_bytes = self.run_bytes(&["cat-file", "commit", &old_head], None, &root)?;
            let old_commit_str = String::from_utf8_lossy(&old_commit_bytes);
            let old_lineage = parse_commit_lineage(&old_commit_str);
            let old_message = commit_message_bytes(&old_commit_bytes).to_vec();

            let has_original_lineage = |object: &str| -> bool {
                let Ok(raw) = self.run_text(&["cat-file", "commit", object], None, &root) else {
                    return false;
                };
                let lineage = parse_commit_lineage(&raw);
                lineage.author == old_lineage.author && lineage.parents == old_lineage.parents
            };

            let replacement_message: Option<String> = message.map(|m| {
                if m.is_empty() || m.ends_with('\n') {
                    m.to_owned()
                } else {
                    format!("{m}\n")
                }
            });
            let expected_message: Vec<u8> = match replacement_message.as_ref() {
                None => old_message,
                Some(m) => m.as_bytes().to_vec(),
            };
            let commit_encoding = if replacement_message.is_none() {
                old_lineage.encoding.as_str()
            } else {
                "UTF-8"
            };
            let message_file = write_temp_content(&expected_message)?;
            let reflog_action = format!("hixide-amend-{}", random_uuid());

            let cfg_abbrev = format!("core.abbrev={}", old_head.len());
            let cfg_encoding = format!("i18n.commitEncoding={commit_encoding}");
            let cfg_start = format!("hixide.hookProxyStart={hook_proxy_marker}");
            let cfg_hooks = format!("core.hooksPath={}", hook_proxy.to_string_lossy());
            let cfg_end = format!("hixide.hookProxyEnd={hook_proxy_marker}");
            let msg_file_str = message_file.to_string_lossy().into_owned();

            let commit_env = [
                ("GIT_INDEX_FILE", temp_index_str.as_str()),
                ("GIT_REFLOG_ACTION", reflog_action.as_str()),
            ];
            let commit_output = self.run_text(
                &[
                    "-c",
                    "core.logAllRefUpdates=always",
                    "-c",
                    &cfg_abbrev,
                    "-c",
                    "color.ui=false",
                    "-c",
                    "color.status=false",
                    "-c",
                    &cfg_encoding,
                    "-c",
                    &cfg_start,
                    "-c",
                    &cfg_hooks,
                    "-c",
                    &cfg_end,
                    "commit",
                    "--amend",
                    "--no-quiet",
                    "--allow-empty",
                    "--allow-empty-message",
                    "--cleanup=verbatim",
                    "-F",
                    &msg_file_str,
                ],
                Some(&commit_env),
                &root,
            )?;

            let mut marked_refs: BTreeSet<String> = BTreeSet::new();
            let reflog_prefix = format!("{reflog_action}:");
            if let Ok(all_reflogs) = self.run_text(
                &["reflog", "show", "--all", "--format=%H%x00%gD%x00%gs"],
                None,
                &root,
            ) {
                for line in all_reflogs.split('\n') {
                    let mut parts = line.split('\0');
                    let _ = parts.next();
                    let selector = parts.next().unwrap_or("");
                    let subject = parts.next().unwrap_or("");
                    if let Some(suffix) = selector.rfind("@{")
                        && suffix > 0
                        && subject.starts_with(&reflog_prefix)
                    {
                        marked_refs.insert(selector[..suffix].to_owned());
                    }
                }
            }
            marked_refs.insert(target_ref.clone());
            marked_refs.insert("HEAD".to_owned());

            let read_file_reflog_transitions = |ref_name: &str| -> Vec<ReflogTransition> {
                let git_log_arg = format!("logs/{ref_name}");
                let Ok(log_path_raw) = self.run_text(
                    &[
                        "rev-parse",
                        "--path-format=absolute",
                        "--git-path",
                        &git_log_arg,
                    ],
                    None,
                    &root,
                ) else {
                    return Vec::new();
                };
                let Ok(raw_bytes) = fs::read(log_path_raw.trim()) else {
                    return Vec::new();
                };
                let content = String::from_utf8_lossy(&raw_bytes);
                let mut out = Vec::new();
                for (sequence, line) in content.split('\n').enumerate() {
                    let Some((meta, msg)) = line.split_once('\t') else {
                        continue;
                    };
                    let mut words = meta.split_whitespace();
                    let (Some(old), Some(object)) = (words.next(), words.next()) else {
                        continue;
                    };
                    out.push(ReflogTransition {
                        ref_name: ref_name.to_owned(),
                        old: old.to_owned(),
                        object: object.to_owned(),
                        marked: msg.starts_with(&reflog_prefix),
                        sequence,
                    });
                }
                out
            };

            let read_public_reflog_transitions = |ref_name: &str| -> Vec<ReflogTransition> {
                let Ok(raw) = self.run_text(
                    &["reflog", "show", ref_name, "--format=%H%x00%gD%x00%gs"],
                    None,
                    &root,
                ) else {
                    return Vec::new();
                };
                struct PublicEntry {
                    object: String,
                    subject: String,
                    ordinal: usize,
                }
                let mut newest_first = Vec::new();
                for line in raw.split('\n') {
                    let mut parts = line.split('\0');
                    let object = parts.next().unwrap_or("");
                    let selector = parts.next().unwrap_or("");
                    let subject = parts.next().unwrap_or("");
                    if object.is_empty() {
                        continue;
                    }
                    if let Some(suffix) = selector.rfind("@{")
                        && suffix > 0
                        && selector.ends_with('}')
                        && let Ok(ordinal) = selector[suffix + 2..selector.len() - 1].parse::<usize>()
                    {
                        newest_first.push(PublicEntry {
                            object: object.to_owned(),
                            subject: subject.to_owned(),
                            ordinal,
                        });
                    }
                }
                newest_first.sort_by_key(|e| e.ordinal);
                let total = newest_first.len();
                let mut out: Vec<ReflogTransition> = newest_first
                    .iter()
                    .enumerate()
                    .map(|(idx, entry)| ReflogTransition {
                        ref_name: ref_name.to_owned(),
                        old: newest_first
                            .get(idx + 1)
                            .map_or_else(|| old_head.clone(), |e| e.object.clone()),
                        object: entry.object.clone(),
                        marked: entry.subject.starts_with(&reflog_prefix),
                        sequence: total - idx - 1,
                    })
                    .collect();
                out.reverse();
                out
            };

            let read_reflog_transitions = |ref_name: &str| -> Vec<ReflogTransition> {
                if file_backed_refs {
                    read_file_reflog_transitions(ref_name)
                } else {
                    read_public_reflog_transitions(ref_name)
                }
            };

            let transaction_transitions: Vec<ReflogTransition> =
                match fs::read(&reference_journal) {
                    Ok(raw_bytes) => String::from_utf8_lossy(&raw_bytes)
                        .split('\n')
                        .enumerate()
                        .filter_map(|(sequence, line)| {
                            let (old, rest) = line.split_once(' ')?;
                            let (object, r) = rest.split_once(' ')?;
                            if old.is_empty() || object.is_empty() || r.is_empty() {
                                None
                            } else {
                                Some(ReflogTransition {
                                    ref_name: r.to_owned(),
                                    old: old.to_owned(),
                                    object: object.to_owned(),
                                    marked: true,
                                    sequence,
                                })
                            }
                        })
                        .collect(),
                    Err(_) => Vec::new(),
                };

            let transitions: Vec<ReflogTransition> = if !transaction_transitions.is_empty() {
                transaction_transitions
            } else {
                marked_refs
                    .iter()
                    .flat_map(|r| read_reflog_transitions(r))
                    .collect()
            };

            let missing_object = "0".repeat(old_head.len());
            let ref_object = |r: &str| -> String {
                self.run_text(&["rev-parse", r], None, &root)
                    .map(|s| s.trim().to_owned())
                    .unwrap_or_else(|_| missing_object.clone())
            };
            let symbolic_head = || -> Option<String> {
                self.run_text(&["rev-parse", "--symbolic-full-name", "HEAD"], None, &root)
                    .ok()
                    .map(|s| s.trim().to_owned())
            };

            let current_ref = symbolic_head();
            let current_head = ref_object("HEAD");
            let anchored: Vec<&ReflogTransition> = transitions
                .iter()
                .filter(|e| e.marked && e.old == old_head && has_original_lineage(&e.object))
                .collect();
            let target_entries: Vec<&ReflogTransition> = anchored
                .iter()
                .copied()
                .filter(|e| e.ref_name == target_ref)
                .collect();
            let named_entries: Vec<&ReflogTransition> = anchored
                .iter()
                .copied()
                .filter(|e| e.ref_name != "HEAD")
                .collect();
            let candidates: Vec<&ReflogTransition> = if !target_entries.is_empty() {
                target_entries
            } else if !named_entries.is_empty() {
                named_entries
            } else {
                anchored
                    .into_iter()
                    .filter(|e| {
                        e.ref_name == "HEAD"
                            && (current_ref.as_deref() == Some("HEAD")
                                || (current_ref.as_deref() == Some(target_ref.as_str())
                                    && e.object == old_head))
                    })
                    .collect()
            };

            let mut seen_keys = HashSet::new();
            let mut unique_candidates: Vec<&ReflogTransition> = Vec::new();
            for entry in candidates {
                let key = format!("{}\0{}\0{}", entry.ref_name, entry.object, entry.sequence);
                if seen_keys.insert(key) {
                    unique_candidates.push(entry);
                }
            }

            let published = if unique_candidates.len() == 1 {
                Some(unique_candidates[0])
            } else {
                None
            };
            let mut published_log_ref = published.map(|p| p.ref_name.clone());
            published_ref = published.map(|p| {
                if p.ref_name == "HEAD" && current_ref.as_deref() != Some("HEAD") {
                    target_ref.clone()
                } else {
                    p.ref_name.clone()
                }
            });
            committed_head = published.map(|p| p.object.clone());
            if let Some(pub_entry) = published {
                let ref_transitions: Vec<ReflogTransition> = transitions
                    .iter()
                    .filter(|e| Some(&e.ref_name) == published_log_ref.as_ref())
                    .cloned()
                    .collect();
                rollback_head = Some(marker_tip(&ref_transitions, pub_entry));
            }

            if published.is_none() && unique_candidates.is_empty() {
                let resolved_target = ref_object(&target_ref);
                let target_head = if resolved_target == missing_object {
                    None
                } else {
                    Some(resolved_target)
                };
                static SUMMARY_RE: OnceLock<Regex> = OnceLock::new();
                let summary_re = SUMMARY_RE.get_or_init(|| {
                    Regex::new(r" ([0-9a-f]{40}|[0-9a-f]{64})\]").expect("summary re")
                });
                let summary_objects: HashSet<&str> = summary_re
                    .captures_iter(&commit_output)
                    .filter_map(|c| c.get(1).map(|m| m.as_str()))
                    .collect();
                if let Some(th) = target_head
                    && summary_objects.contains(th.as_str())
                    && has_original_lineage(&th)
                    && (target_ref != "HEAD" || current_ref.as_deref() == Some("HEAD"))
                {
                    published_log_ref = Some(target_ref.clone());
                    published_ref = Some(target_ref.clone());
                    committed_head = Some(th.clone());
                    rollback_head = Some(th);
                }
            }

            let (Some(comm_head), Some(pub_ref)) =
                (committed_head.clone(), published_ref.clone())
            else {
                return Err(if unique_candidates.len() > 1 {
                    "Git published more than one possible amended commit.".to_owned()
                } else {
                    "Git did not publish the amended commit.".to_owned()
                });
            };
            ref_updated = true;

            let lock_paths: BTreeSet<PathBuf> = if file_backed_refs {
                let p1 = self
                    .run_text(
                        &["rev-parse", "--path-format=absolute", "--git-path", &pub_ref],
                        None,
                        &root,
                    )?
                    .trim()
                    .to_owned();
                let p2 = self
                    .run_text(
                        &["rev-parse", "--path-format=absolute", "--git-path", "HEAD"],
                        None,
                        &root,
                    )?
                    .trim()
                    .to_owned();
                [
                    PathBuf::from(format!("{p1}.lock")),
                    PathBuf::from(format!("{p2}.lock")),
                ]
                .into_iter()
                .collect()
            } else {
                let common = self
                    .run_text(
                        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                        None,
                        &root,
                    )?
                    .trim()
                    .to_owned();
                let git_dir = self
                    .run_text(&["rev-parse", "--absolute-git-dir"], None, &root)?
                    .trim()
                    .to_owned();
                [
                    PathBuf::from(common)
                        .join("reftable")
                        .join("tables.list.lock"),
                    PathBuf::from(git_dir)
                        .join("reftable")
                        .join("tables.list.lock"),
                ]
                .into_iter()
                .collect()
            };

            for lock in lock_paths {
                if let Some(parent) = lock.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&lock)
                    .is_err()
                {
                    return Err(
                        "The checked-out Git reference is locked; no commit was amended."
                            .to_owned(),
                    );
                }
                reference_locks.push(lock);
            }

            let locked_ref = symbolic_head();
            let locked_head = ref_object("HEAD");
            let locked_published = ref_object(&pub_ref);
            if Some(locked_published.as_str()) != rollback_head.as_deref() {
                let log_ref = published_log_ref.as_deref().unwrap_or(&pub_ref);
                let locked_transitions = read_reflog_transitions(log_ref);
                if let Some(anchor) = locked_transitions
                    .iter()
                    .find(|e| e.marked && e.old == old_head && e.object == comm_head)
                {
                    let locked_tip = marker_tip(&locked_transitions, anchor);
                    if locked_tip == locked_published {
                        rollback_head = Some(locked_tip);
                    }
                }
                if locked_published == comm_head {
                    rollback_head = Some(comm_head.clone());
                }
            }

            if current_ref.as_deref() != Some(target_ref.as_str())
                || current_head != comm_head
                || locked_ref.as_deref() != Some(target_ref.as_str())
                || locked_head != comm_head
                || locked_published != comm_head
            {
                return Err("HEAD changed during the amend; no commit was amended.".to_owned());
            }

            let tree_spec = format!("{comm_head}^{{tree}}");
            let committed_tree = self
                .run_text(&["rev-parse", &tree_spec], None, &root)?
                .trim()
                .to_owned();
            if committed_tree != expected_tree {
                return Err(
                    "A commit hook changed the amended tree; no commit was amended.".to_owned(),
                );
            }

            let raw_commit = self.run_bytes(&["cat-file", "commit", &comm_head], None, &root)?;
            let committed_message = commit_message_bytes(&raw_commit);
            if committed_message != expected_message.as_slice() {
                return Err(
                    "A commit hook changed the amended message; no commit was amended.".to_owned(),
                );
            }

            let final_ref = self
                .run_text(&["rev-parse", "--symbolic-full-name", "HEAD"], None, &root)?
                .trim()
                .to_owned();
            let final_head = self
                .run_text(&["rev-parse", "HEAD"], None, &root)?
                .trim()
                .to_owned();
            if final_ref != target_ref || final_head != comm_head {
                return Err(
                    "HEAD changed before the amend completed; no commit was amended.".to_owned(),
                );
            }

            if let Some(exp_ws) = expected_workspace {
                let mut ws_entries: Vec<(&String, &Vec<u8>)> = exp_ws.iter().collect();
                ws_entries.sort_by_key(|(a, _)| *a);
                for (ws_path, expected_bytes) in ws_entries {
                    let raw = fs::read(ws_path).map_err(|_| {
                        format!(
                            "{ws_path} could not be read after commit hooks ran; no commit was amended."
                        )
                    })?;
                    if &raw != expected_bytes {
                        return Err(format!(
                            "{ws_path} changed while commit hooks ran; no commit was amended."
                        ));
                    }
                }
            }

            if !prepared.is_empty() {
                let real_index_str = self
                    .run_text(
                        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
                        None,
                        &root,
                    )?
                    .trim()
                    .to_owned();
                let real_index = PathBuf::from(&real_index_str);
                let lock_path = PathBuf::from(format!("{real_index_str}.lock"));
                if OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o666)
                    .open(&lock_path)
                    .is_err()
                {
                    return Err("The Git index is locked; no commit was amended.".to_owned());
                }
                index_lock = Some(lock_path.clone());
                owns_index_lock = true;

                let index_parent = real_index.parent().unwrap_or(&root);
                let prep_idx = make_temp_file(index_parent, "hixide-index-")?;
                prepared_index = Some(prep_idx.clone());
                if real_index.exists() {
                    fs::copy(&real_index, &prep_idx).map_err(|e| e.to_string())?;
                } else {
                    let _ = fs::remove_file(&prep_idx);
                }
                let prep_idx_str = prep_idx.to_string_lossy().into_owned();
                let real_index_env = [("GIT_INDEX_FILE", prep_idx_str.as_str())];
                for file in &prepared {
                    let current_entry = self.index_entry(&file.path, Some(&real_index_env))?;
                    if current_entry != file.before {
                        return Err(format!(
                            "The Git index changed for {} during the amend; no staged changes were overwritten.",
                            file.path
                        ));
                    }
                    self.set_index_entry(&file.path, file.after.as_ref(), Some(&real_index_env))?;
                }
                if prep_idx.exists() {
                    fs::copy(&prep_idx, &lock_path).map_err(|e| e.to_string())?;
                }
                self.fs.rename(&lock_path, &real_index)?;
                owns_index_lock = false;
            }

            let release_errors = release_reference_locks(&mut reference_locks, self.fs.as_ref());
            let status = if release_errors.is_empty() {
                "Amended the commit".to_owned()
            } else {
                format!(
                    "Amended the commit; could not release Git reference locks: {}",
                    release_errors.join("; ")
                )
            };
            Ok(AmendResult {
                status,
                head: comm_head,
            })
        })();

        let final_result = match attempt {
            Ok(res) => Ok(res),
            Err(detail) => {
                let mut rollback_errors =
                    release_reference_locks(&mut reference_locks, self.fs.as_ref());
                if ref_updated
                    && let (Some(_), Some(pub_ref), Some(rb_head)) = (
                        committed_head.as_deref(),
                        published_ref.as_deref(),
                        rollback_head.as_deref(),
                    )
                    && let Err(rb_err) = self.run_text(
                        &[
                            "update-ref",
                            "-m",
                            "hixide: restore HEAD after failed amend",
                            pub_ref,
                            &old_head,
                            rb_head,
                        ],
                        None,
                        &root,
                    )
                {
                    rollback_errors.push(rb_err);
                }
                if owns_index_lock
                    && let Some(ref lock) = index_lock
                    && let Err(rb_err) = self.fs.remove(lock, false)
                {
                    rollback_errors.push(rb_err);
                }
                if rollback_errors.is_empty() {
                    Err(detail)
                } else {
                    Err(format!(
                        "{detail}; rollback failed: {}",
                        rollback_errors.join("; ")
                    ))
                }
            }
        };

        if let Some(ref prep) = prepared_index {
            let _ = self.fs.remove(prep, false);
        }
        let _ = self.fs.remove(&temp_dir, true);
        final_result
    }
}

/// Build the production [`GitRunner`] rooted at `cwd`.
pub fn real_git(cwd: impl AsRef<Path>) -> Arc<dyn GitRunner> {
    real_git_with_fs(cwd, Arc::new(DefaultGitFileSystem))
}

/// Build a [`GitRunner`] rooted at `cwd` with an injectable [`GitFileSystem`].
pub fn real_git_with_fs(cwd: impl AsRef<Path>, fs: Arc<dyn GitFileSystem>) -> Arc<dyn GitRunner> {
    Arc::new(RealGit {
        cwd: cwd.as_ref().to_path_buf(),
        fs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_repo_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("hixide-commitmsg-{label}-{pid}-{n}"));
            if fs::create_dir(&candidate).is_ok() {
                return candidate;
            }
        }
    }

    struct TempGuard(PathBuf);

    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git_run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn init_repo(dir: &Path) {
        git_run(dir, &["init", "-q", "-b", "main"]);
        git_run(dir, &["config", "user.email", "t@t.test"]);
        git_run(dir, &["config", "user.name", "Test"]);
        fs::write(dir.join("f.txt"), "one\ntwo\nthree\n").expect("write f.txt");
        git_run(dir, &["add", "f.txt"]);
        git_run(dir, &["commit", "-q", "-m", "initial subject\n\nbody text"]);
    }

    #[test]
    fn parses_standard_merge_parent_compact_and_email_commit_headers() {
        let sha1 = "0123456789abcdef0123456789abcdef01234567";
        let parent = "fedcba9876543210fedcba9876543210fedcba98";

        let show = [
            &format!("commit {sha1} (from {parent})"),
            "Author: A B <a@b.example>",
            "Date:   Wed Jul 1 12:00:00 2026 -0700",
            "",
            "    Subject line",
            "    ",
            "    Body paragraph.",
            "",
            "diff --git a/f b/f",
        ];
        let headers = find_commit_headers(&show);
        assert_eq!(
            headers,
            vec![CommitHeader {
                sha: sha1.to_owned(),
                line: 0,
                parent: Some(parent.to_owned()),
            }]
        );
        let msgs = find_commit_messages(&show);
        assert_eq!(
            msgs,
            vec![CommitMessage {
                sha: sha1.to_owned(),
                start: 4,
                end: 6,
            }]
        );
        assert_eq!(
            extract_message(&show, &msgs[0]),
            "Subject line\n\nBody paragraph."
        );
        assert_eq!(message_at(&msgs, 5), Some(&msgs[0]));
        assert_eq!(message_at(&msgs, 3), None);

        let compact = [
            "1234abcd First compact commit",
            "diff --git a/a b/a",
            "--- a/a",
            "+++ b/a",
            "@@ -1 +1 @@",
            "-1",
            "+2",
            "5678ef01 (from 1234abcd) Second compact commit",
        ];
        let compact_headers = find_commit_headers(&compact);
        assert_eq!(compact_headers.len(), 2);
        assert_eq!(compact_headers[1].parent.as_deref(), Some("1234abcd"));
        let compact_subjects = commit_subjects(&compact);
        assert_eq!(
            compact_subjects.get("1234abcd").map(String::as_str),
            Some("First compact commit")
        );

        let email = [
            &format!("From {sha1} Mon Sep 17 00:00:00 2001\r"),
            "From: A B <a@b.example>\r",
            "Date: Wed, 1 Jul 2026 12:00:00 -0700\r",
            "Subject: [PATCH 1/2] Fix the\r",
            " wrapped alignment\r",
            "\r",
            "diff --git a/f b/f\r",
        ];
        let email_headers = find_commit_headers(&email);
        assert_eq!(email_headers.len(), 1);
        assert_eq!(email_headers[0].sha, sha1);
        let email_subjects = commit_subjects(&email);
        assert_eq!(
            email_subjects.get(sha1).map(String::as_str),
            Some("Fix the wrapped alignment")
        );
        assert_eq!(find_commit_header_candidates(&email).len(), 1);
        assert!(find_commit_header_candidates(&show).is_empty());
    }

    #[test]
    fn real_git_amends_message_and_files_while_preserving_non_conflicting_staged_changes() {
        let repo = TempGuard(temp_repo_dir("amend"));
        init_repo(&repo.0);
        let runner = real_git(&repo.0);
        let head = runner.head_sha().expect("head sha");
        let head_ref = runner.head_ref().expect("head ref");
        assert_eq!(head_ref, "refs/heads/main");

        // Stage a non-conflicting change on line 1 while amending line 3 in HEAD.
        let file_path = fs::canonicalize(repo.0.join("f.txt")).expect("canonical f.txt");
        fs::write(&file_path, "ONE\ntwo\nthree\n").expect("write staged");
        git_run(&repo.0, &["add", "f.txt"]);
        fs::write(&file_path, "ONE\ntwo\nTHREE\n").expect("write working");

        let committed = runner
            .file_at_commit(&head, &file_path.to_string_lossy())
            .expect("file_at_commit ok")
            .expect("file exists");
        assert_eq!(committed, "one\ntwo\nthree\n");

        let merged_for_commit = runner
            .apply_file_changes(
                &committed,
                "ONE\ntwo\nthree\n",
                "ONE\ntwo\nTHREE\n",
                &file_path.to_string_lossy(),
            )
            .expect("apply_file_changes");
        assert_eq!(merged_for_commit, "one\ntwo\nTHREE\n");

        let mut amend_files = HashMap::new();
        amend_files.insert(file_path.to_string_lossy().into_owned(), merged_for_commit);
        let mut expected_ws = HashMap::new();
        expected_ws.insert(
            file_path.to_string_lossy().into_owned(),
            b"ONE\ntwo\nTHREE\n".to_vec(),
        );

        let res = runner
            .amend_commit(
                Some("amended subject\n\nnew body"),
                &amend_files,
                &head,
                Some(&head_ref),
                Some(&expected_ws),
            )
            .expect("amend_commit");
        assert_eq!(res.status, "Amended the commit");
        assert_ne!(res.head, head);
        assert_eq!(runner.head_sha().as_deref(), Some(res.head.as_str()));
        assert_eq!(
            git_run(&repo.0, &["show", "HEAD:f.txt"]),
            "one\ntwo\nTHREE\n"
        );
        // The staged change on line 1 merged cleanly with the amended line 3 in the index!
        assert_eq!(git_run(&repo.0, &["show", ":f.txt"]), "ONE\ntwo\nTHREE\n");
        assert_eq!(
            git_run(&repo.0, &["log", "-1", "--format=%B"]),
            "amended subject\n\nnew body\n\n"
        );
    }

    #[test]
    fn real_git_rejects_paths_escaping_repository_and_rolls_back_hook_mutations() {
        let parent = TempGuard(temp_repo_dir("escape"));
        let repo_dir = parent.0.join("repository");
        fs::create_dir(&repo_dir).expect("mkdir repo");
        init_repo(&repo_dir);
        std::os::unix::fs::symlink("repository", parent.0.join("alias")).expect("symlink");

        let runner = real_git(&repo_dir);
        let head = runner.head_sha().expect("head");
        let escaping = format!("{}/../alias/f.txt", repo_dir.to_string_lossy());
        let err = runner
            .file_at_commit(&head, &escaping)
            .expect_err("escaping path must fail");
        assert!(
            err.contains("outside the repository"),
            "unexpected error: {err}"
        );

        // Install a commit-msg hook that mutates the commit message; real_git must roll HEAD back!
        let hooks_dir = repo_dir.join(".git").join("hooks");
        fs::create_dir_all(&hooks_dir).expect("mkdir hooks");
        let hook = hooks_dir.join("commit-msg");
        fs::write(&hook, "#!/bin/sh\nprintf 'tampered\\n' > \"$1\"\n").expect("write hook");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod hook");

        let err2 = runner
            .amend_commit(Some("intended"), &HashMap::new(), &head, None, None)
            .expect_err("tampered message must be rolled back");
        assert!(
            err2.contains("A commit hook changed the amended message"),
            "unexpected: {err2}"
        );
        assert_eq!(runner.head_sha().as_deref(), Some(head.as_str()));
    }

    #[test]
    fn real_git_amends_utf8_bom_tracked_file_and_rejects_post_hook_workspace_divergence() {
        let repo = TempGuard(temp_repo_dir("bom"));
        init_repo(&repo.0);

        let bom_rel = repo.0.join("bom.txt");
        fs::write(&bom_rel, b"\xef\xbb\xbfalpha\nbeta\n").expect("write bom.txt");
        git_run(&repo.0, &["add", "bom.txt"]);
        git_run(&repo.0, &["commit", "-q", "-m", "track utf8 bom file"]);

        let runner = real_git(&repo.0);
        let head = runner.head_sha().expect("head sha");
        let head_ref = runner.head_ref().expect("head ref");
        let bom_path = fs::canonicalize(&bom_rel).expect("canonical bom.txt");
        let bom_key = bom_path.to_string_lossy().into_owned();

        assert_eq!(
            runner
                .file_at_commit(&head, &bom_key)
                .expect("read committed bom.txt")
                .as_deref(),
            Some("alpha\nbeta\n")
        );

        // Update working tree with leading UTF-8 BOM preserved and verify clean workspace match.
        fs::write(&bom_path, b"\xef\xbb\xbfalpha\nBETA\n").expect("write updated bom.txt");
        let mut amend_files = HashMap::new();
        amend_files.insert(bom_key.clone(), "alpha\nBETA\n".to_owned());
        let mut expected_ws = HashMap::new();
        expected_ws.insert(bom_key.clone(), b"\xef\xbb\xbfalpha\nBETA\n".to_vec());

        let amended = runner
            .amend_commit(
                Some("track utf8 bom file\n\nupdated body"),
                &amend_files,
                &head,
                Some(&head_ref),
                Some(&expected_ws),
            )
            .expect("clean utf8 bom workspace must amend");
        assert_ne!(amended.head, head);
        assert_eq!(
            fs::read(&bom_path).expect("read working bom.txt"),
            b"\xef\xbb\xbfalpha\nBETA\n"
        );
        assert_eq!(
            git_run(&repo.0, &["status", "--porcelain"]),
            "",
            "amended BOM blob must match working tree identically"
        );

        // A file with a leading UTF-8 byte order mark whose body also begins with U+FEFF amends cleanly.
        let double_rel = repo.0.join("double_bom.txt");
        fs::write(&double_rel, b"\xef\xbb\xbf\xef\xbb\xbfalpha\nbeta\n")
            .expect("write double_bom.txt");
        git_run(&repo.0, &["add", "double_bom.txt"]);
        git_run(&repo.0, &["commit", "-q", "-m", "track double bom file"]);
        let double_head = runner.head_sha().expect("double head sha");
        let double_path = fs::canonicalize(&double_rel).expect("canonical double_bom.txt");
        let double_key = double_path.to_string_lossy().into_owned();
        fs::write(&double_path, b"\xef\xbb\xbf\xef\xbb\xbfalpha\nBETA\n")
            .expect("write updated double_bom.txt");
        let mut double_files = HashMap::new();
        double_files.insert(double_key.clone(), "\u{FEFF}alpha\nBETA\n".to_owned());
        let mut double_expected_ws = HashMap::new();
        double_expected_ws.insert(
            double_key,
            b"\xef\xbb\xbf\xef\xbb\xbfalpha\nBETA\n".to_vec(),
        );
        let double_amended = runner
            .amend_commit(
                Some("track double bom file\n\nupdated"),
                &double_files,
                &double_head,
                Some(&head_ref),
                Some(&double_expected_ws),
            )
            .expect("BOM file whose body starts with U+FEFF must amend cleanly");
        assert_ne!(double_amended.head, double_head);
        assert_eq!(git_run(&repo.0, &["status", "--porcelain"]), "");

        // When a post-commit hook strips the UTF-8 byte order mark from bom.txt, amend_commit rolls HEAD back.
        let hooks_dir = repo.0.join(".git").join("hooks");
        fs::create_dir_all(&hooks_dir).expect("mkdir hooks");
        let post_commit = hooks_dir.join("post-commit");
        let strip_bom_hook = format!(
            "#!/bin/sh\nprintf 'alpha\\nBETA\\n' > '{}'\n",
            bom_path.to_string_lossy()
        );
        fs::write(&post_commit, strip_bom_hook).expect("write bom-stripping post-commit hook");
        fs::set_permissions(&post_commit, fs::Permissions::from_mode(0o755)).expect("chmod hook");

        let mut expected_bom_bytes = HashMap::new();
        expected_bom_bytes.insert(bom_key, b"\xef\xbb\xbfalpha\nBETA\n".to_vec());
        let diverge_err = runner
            .amend_commit(
                Some("should not stick"),
                &HashMap::new(),
                &double_amended.head,
                Some(&head_ref),
                Some(&expected_bom_bytes),
            )
            .expect_err("post-hook BOM stripping must fail");
        assert!(
            diverge_err.contains("changed while commit hooks ran; no commit was amended."),
            "unexpected error: {diverge_err}"
        );
        assert_eq!(
            runner.head_sha().as_deref(),
            Some(double_amended.head.as_str())
        );
    }

    #[test]
    fn gap_only_commit_headers_and_subjects_match_full_line_scans() {
        use crate::diff::parse_diff;

        let empty_model = DiffModel {
            files: Vec::new(),
            lines: Vec::new(),
        };

        // Single-commit `git show` output.
        let single = concat!(
            "commit 0123456789abcdef0123456789abcdef01234567 (from fedcba9876543210fedcba9876543210fedcba98)\n",
            "Author: A B <a@b.example>\n",
            "Date:   Wed Jul 1 12:00:00 2026 -0700\n",
            "\n",
            "    Single commit subject\n",
            "\n",
            "    Body paragraph.\n",
            "\n",
            "diff --git a/src/a.rs b/src/a.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/a.rs\n",
            "+++ b/src/a.rs\n",
            "@@ -1,2 +1,2 @@\n",
            " keep\n",
            "-old\n",
            "+commit deadbeef0000 inside hunk must be ignored\n",
        );

        // Multi-commit `git log -p` output with leading, middle, and trailing empty commits.
        let multi_with_empty = concat!(
            "commit 1111111111111111111111111111111111111111\n",
            "Author: A B <a@b.example>\n",
            "Date:   Wed Jul 1 12:00:00 2026 -0700\n",
            "\n",
            "    Leading empty commit\n",
            "\n",
            "commit 2222222222222222222222222222222222222222 (from 1111111111111111111111111111111111111111)\n",
            "Author: A B <a@b.example>\n",
            "Date:   Wed Jul 1 12:05:00 2026 -0700\n",
            "\n",
            "    Second commit with two files\n",
            "\n",
            "diff --git a/src/one.rs b/src/one.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/one.rs\n",
            "+++ b/src/one.rs\n",
            "@@ -1 +1 @@\n",
            "-a\n",
            "+b\n",
            "diff --git a/src/two.rs b/src/two.rs\n",
            "index 3333333..4444444 100644\n",
            "--- a/src/two.rs\n",
            "+++ b/src/two.rs\n",
            "@@ -1 +1 @@\n",
            "-c\n",
            "+d\n",
            "\n",
            "commit 3333333333333333333333333333333333333333\n",
            "Author: A B <a@b.example>\n",
            "Date:   Wed Jul 1 12:10:00 2026 -0700\n",
            "\n",
            "    Middle empty commit\n",
            "\n",
            "commit 4444444444444444444444444444444444444444\n",
            "Author: A B <a@b.example>\n",
            "Date:   Wed Jul 1 12:15:00 2026 -0700\n",
            "\n",
            "    Fourth commit with diff\n",
            "\n",
            "diff --git a/src/three.rs b/src/three.rs\n",
            "index 5555555..6666666 100644\n",
            "--- a/src/three.rs\n",
            "+++ b/src/three.rs\n",
            "@@ -1 +1 @@\n",
            "-e\n",
            "+f\n",
            "\n",
            "commit 5555555555555555555555555555555555555555\n",
            "Author: A B <a@b.example>\n",
            "Date:   Wed Jul 1 12:20:00 2026 -0700\n",
            "\n",
            "    Trailing empty commit\n",
        );

        // Multi-commit compact one-line output and multi-patch email output.
        let compact = concat!(
            "1234abcd First compact commit\n",
            "diff --git a/a b/a\n",
            "--- a/a\n",
            "+++ b/a\n",
            "@@ -1 +1 @@\n",
            "-1\n",
            "+2\n",
            "5678ef01 (from 1234abcd) Second compact commit\n",
            "diff --git a/b b/b\n",
            "--- a/b\n",
            "+++ b/b\n",
            "@@ -1 +1 @@\n",
            "-3\n",
            "+4\n",
        );

        let email = concat!(
            "From 0123456789abcdef0123456789abcdef01234567 Mon Sep 17 00:00:00 2001\r\n",
            "From: A B <a@b.example>\r\n",
            "Date: Wed, 1 Jul 2026 12:00:00 -0700\r\n",
            "Subject: [PATCH 1/2] First email\r\n",
            " subject\r\n",
            "\r\n",
            "diff --git a/f b/f\r\n",
            "--- a/f\r\n",
            "+++ b/f\r\n",
            "@@ -1 +1 @@\r\n",
            "-old\r\n",
            "+new\r\n",
            "-- \r\n",
            "2.45.0\r\n",
            "\r\n",
            "From 89abcdef0123456789abcdef0123456789abcdef Mon Sep 17 00:00:00 2001\r\n",
            "From: A B <a@b.example>\r\n",
            "Date: Wed, 1 Jul 2026 12:05:00 -0700\r\n",
            "Subject: [PATCH 2/2] Second email subject\r\n",
            "\r\n",
            "diff --git a/g b/g\r\n",
            "--- a/g\r\n",
            "+++ b/g\r\n",
            "@@ -1 +1 @@\r\n",
            "-x\r\n",
            "+y\r\n",
        );

        for sample in [single, multi_with_empty, compact, email] {
            let lines: Vec<&str> = sample.split('\n').collect();
            let starts = crate::lines::compute_line_starts(sample);
            let model = parse_diff(sample).expect("parse diff sample");
            for line_starts in [None, Some(starts.as_slice())] {
                assert_eq!(
                    find_commit_headers_for_diff(sample, line_starts, &model),
                    find_commit_headers(&lines),
                );
                assert_eq!(
                    commit_subjects_for_diff(sample, line_starts, &model),
                    commit_subjects(&lines),
                );
                assert_eq!(
                    find_commit_messages_for_diff(sample, line_starts, &model),
                    find_commit_messages(&lines),
                );
                assert_eq!(
                    find_commit_header_candidates_for_diff(sample, line_starts, &model),
                    find_commit_header_candidates(&lines),
                );
            }
        }
        assert_eq!(
            find_commit_headers_for_diff(
                multi_with_empty,
                None,
                &parse_diff(multi_with_empty).unwrap()
            )
            .len(),
            5
        );

        // A commit-only stream with an empty `DiffModel` scans every line.
        let log_only = concat!(
            "commit aaaa111122223333444455556666777788889999\n",
            "Author: A B <a@b.example>\n",
            "\n",
            "    Pure empty-commit log entry\n",
        );
        let log_lines: Vec<&str> = log_only.split('\n').collect();
        let log_starts = crate::lines::compute_line_starts(log_only);
        for line_starts in [None, Some(log_starts.as_slice())] {
            assert_eq!(
                find_commit_headers_for_diff(log_only, line_starts, &empty_model),
                find_commit_headers(&log_lines),
            );
            assert_eq!(
                commit_subjects_for_diff(log_only, line_starts, &empty_model),
                commit_subjects(&log_lines),
            );
            assert_eq!(
                find_commit_messages_for_diff(log_only, line_starts, &empty_model),
                find_commit_messages(&log_lines),
            );
        }

        // A working-tree diff without commit headers returns no headers and no subjects.
        let plain_diff = concat!(
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/lib.rs\n",
            "+++ b/src/lib.rs\n",
            "@@ -1,2 +1,2 @@\n",
            " keep\n",
            "-old\n",
            "+new\n",
        );
        let plain_model = parse_diff(plain_diff).expect("parse plain diff");
        assert!(find_commit_headers_for_diff(plain_diff, None, &plain_model).is_empty());
        assert!(commit_subjects_for_diff(plain_diff, None, &plain_model).is_empty());
        assert!(find_commit_messages_for_diff(plain_diff, None, &plain_model).is_empty());
        assert!(find_commit_header_candidates_for_diff(plain_diff, None, &plain_model).is_empty());
    }

    #[test]
    fn multi_commit_diff_with_hunkless_files_and_metadata_prefixed_messages_matches_full_scan() {
        use crate::diff::parse_diff;

        let patch = concat!(
            "commit aaaa111122223333444455556666777788889999\n",
            "Author: A B <a@b.example>\n",
            "Date:   Wed Jul 1 12:00:00 2026 -0700\n",
            "\n",
            "    Make helper executable and update icon\n",
            "\n",
            "diff --git a/bin/run.sh b/bin/run.sh\n",
            "old mode 100644\n",
            "new mode 100755\n",
            "diff --git a/assets/icon.png b/assets/icon.png\n",
            "index 1111111..2222222 100644\n",
            "Binary files a/assets/icon.png and b/assets/icon.png differ\n",
            "\n",
            "commit bbbb111122223333444455556666777788889999\n",
            "Author: A B <a@b.example>\n",
            "Date:   Wed Jul 1 12:05:00 2026 -0700\n",
            "\n",
            "    Document index and copy to metadata lines\n",
            "    \n",
            "    index 1234567..89abcde explains blob headers.\n",
            "    copy to dest/path explains rename metadata.\n",
            "index note outside four-space indent\n",
            "copy to note outside four-space indent\n",
            "\n",
            "commit cccc111122223333444455556666777788889999\n",
            "Author: A B <a@b.example>\n",
            "Date:   Wed Jul 1 12:10:00 2026 -0700\n",
            "\n",
            "    Follow up with normal hunk\n",
            "\n",
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "index 3333333..4444444 100644\n",
            "--- a/src/lib.rs\n",
            "+++ b/src/lib.rs\n",
            "@@ -1,2 +1,3 @@\n",
            " fn demo() {}\n",
            "+// commit ffff0000 inside hunk body is not a commit header\n",
            " \n",
        );

        let lines: Vec<&str> = patch.split('\n').collect();
        let starts = crate::lines::compute_line_starts(patch);
        let model = parse_diff(patch).expect("parse multi-commit patch");

        assert_eq!(find_commit_headers(&lines).len(), 3);
        assert_eq!(find_commit_messages(&lines).len(), 3);

        for line_starts in [None, Some(starts.as_slice())] {
            assert_eq!(
                find_commit_headers_for_diff(patch, line_starts, &model),
                find_commit_headers(&lines),
            );
            assert_eq!(
                find_commit_messages_for_diff(patch, line_starts, &model),
                find_commit_messages(&lines),
            );
            assert_eq!(
                commit_subjects_for_diff(patch, line_starts, &model),
                commit_subjects(&lines),
            );
        }

        // Negative check: an unprefixed `commit <sha>` line inside a verified hunk body
        // is skipped by `find_commit_headers_for_diff` even though raw `find_commit_headers` sees it.
        let hunk_spoof = concat!(
            "commit aaaa111122223333444455556666777788889999\n",
            "\n",
            "    First commit\n",
            "\n",
            "diff --git a/a.txt b/a.txt\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+added\n",
        );
        let spoof_model = parse_diff(hunk_spoof).expect("parse spoof diff");
        let tampered_text = hunk_spoof.replace("+added", "commit deadbeef1234");
        let tampered_lines: Vec<&str> = tampered_text.split('\n').collect();
        let tampered_starts = crate::lines::compute_line_starts(&tampered_text);
        assert_eq!(find_commit_headers(&tampered_lines).len(), 2);
        assert_eq!(
            find_commit_headers_for_diff(&tampered_text, Some(&tampered_starts), &spoof_model)
                .len(),
            1
        );
        assert_eq!(
            find_commit_headers_for_diff(&tampered_text, None, &spoof_model).len(),
            1
        );
    }
}
