use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

use regex::Regex;

use crate::ansi::cp_len;
use crate::commitmsg::lexical_normalize;
use crate::decoder::{DecoderId, encode_raw_bytes, encode_utf8, encode_utf8_with_bom};
use crate::diff::{DiffFile, DiffHunk, DiffLine, DiffLineKind, DiffModel, strip_first_char};
use crate::editsource::atomic_write_regular_file;
use crate::gitenv::clear_local_git_env;
use crate::languages::registry::{
    DecodeLanguageInputOptions, decode_language_input, filename_settles_language,
    language_matching_sources,
};
use crate::languages::{
    DiffOffsetMap, FileLocation, HunkStructureContext, Language, RenderLineTopology,
    can_render_diff_lines, lookup_language_for_file, plain_text_language, rendered_lines_for,
};
use crate::lines::{CodePointColumns, compute_line_starts, line_index_of};
use crate::model::{
    Definition, Document, Line, LineBg, Span, StructureKind, StructureNode, TokenClass, ViewMode,
    flatten_structure,
};

/// Source character budget parsed synchronously during the initial diff build before
/// remaining whole-file parses are deferred to background worker threads.
pub const IN_PLACE_PARSE_BUDGET: usize = 128 * 1024;

/// Source character batch threshold before recoloring a diff of `diff_length` characters.
pub fn recolor_batch(diff_length: usize) -> usize {
    IN_PLACE_PARSE_BUDGET.max(diff_length / 16)
}

/// Whether a background parse produces a full [`Document`] or syntax-highlighted [`Line`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParseKind {
    Document,
    Lines,
}

/// Finished whole-file parse output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseResult {
    Document(Document),
    Lines(Vec<Line>),
}

impl ParseResult {
    pub fn kind(&self) -> ParseKind {
        match self {
            Self::Document(_) => ParseKind::Document,
            Self::Lines(_) => ParseKind::Lines,
        }
    }
}

pub fn parse_for_kind(
    kind: ParseKind,
    language: &dyn Language,
    text: &str,
    file_name: Option<&str>,
) -> ParseResult {
    match kind {
        ParseKind::Document => ParseResult::Document(language.parse_document(text, file_name, false)),
        ParseKind::Lines => ParseResult::Lines(language.highlight_lines(text, file_name, false)),
    }
}

struct PendingEntry {
    kind: ParseKind,
    language: Arc<dyn Language>,
    text: String,
    file_name: Option<String>,
    result: Option<ParseResult>,
    failed: bool,
    released: bool,
}

struct PendingParsesInner {
    budget: usize,
    taken: bool,
    finished: usize,
    order: Vec<String>,
    parses: HashMap<String, Arc<Mutex<PendingEntry>>>,
}

/// Deferred whole-file parse job handed out by [`PendingParses::take`].
#[derive(Clone)]
pub struct ParseJob {
    pub kind: ParseKind,
    pub language: Arc<dyn Language>,
    pub text: String,
    pub file_name: Option<String>,
    entry: Arc<Mutex<PendingEntry>>,
    owner: Arc<Mutex<PendingParsesInner>>,
}

impl ParseJob {
    /// Execute this parse job on the calling thread without settling it yet.
    pub fn compute(&self) -> ParseResult {
        parse_for_kind(
            self.kind,
            self.language.as_ref(),
            &self.text,
            self.file_name.as_deref(),
        )
    }

    /// Record `result` for subsequent diff builds.
    pub fn finish(&self, result: ParseResult) -> Result<(), String> {
        if result.kind() != self.kind {
            return Err(format!(
                "A {:?} parse cannot finish with {:?}.",
                self.kind,
                result.kind()
            ));
        }
        {
            let mut entry = self.entry.lock().expect("pending entry mutex");
            if !entry.released {
                entry.result = Some(result);
            }
        }
        let mut owner = self.owner.lock().expect("pending parses mutex");
        owner.finished += 1;
        Ok(())
    }

    /// Mark this parse as failed so future builds render its file side as plain text.
    pub fn fail(&self) {
        {
            let mut entry = self.entry.lock().expect("pending entry mutex");
            if !entry.released {
                entry.failed = true;
            }
        }
        let mut owner = self.owner.lock().expect("pending parses mutex");
        owner.finished += 1;
    }
}

/// Completion outcome of one background [`ParseJob`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseOutcome {
    Parsed { index: usize, result: ParseResult },
    Failed { index: usize, failure: String },
}

/// Tracks whole-file parses across initial and background-recolored diff builds.
#[derive(Clone)]
pub struct PendingParses {
    inner: Arc<Mutex<PendingParsesInner>>,
}

impl Default for PendingParses {
    fn default() -> Self {
        Self::new(IN_PLACE_PARSE_BUDGET)
    }
}

impl PendingParses {
    pub fn new(budget: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PendingParsesInner {
                budget,
                taken: false,
                finished: 0,
                order: Vec::new(),
                parses: HashMap::new(),
            })),
        }
    }

    pub fn finished(&self) -> usize {
        self.inner.lock().expect("pending parses mutex").finished
    }

    pub fn document(
        &self,
        key: &str,
        language: &Arc<dyn Language>,
        text: &str,
        file_name: Option<&str>,
    ) -> Option<Document> {
        match self.parse_entry(key, ParseKind::Document, language, text, file_name) {
            Some(ParseResult::Document(doc)) => Some(doc),
            _ => None,
        }
    }

    pub fn lines(
        &self,
        key: &str,
        language: &Arc<dyn Language>,
        text: &str,
        file_name: Option<&str>,
    ) -> Option<Vec<Line>> {
        match self.parse_entry(key, ParseKind::Lines, language, text, file_name) {
            Some(ParseResult::Lines(lines)) => Some(lines),
            _ => None,
        }
    }

    pub fn waiting(&self, key: &str) -> bool {
        let inner = self.inner.lock().expect("pending parses mutex");
        let Some(entry_arc) = inner.parses.get(key) else {
            return false;
        };
        let entry = entry_arc.lock().expect("pending entry mutex");
        entry.result.is_none() && !entry.failed
    }

    pub fn keep_only(&self, keys: &HashSet<String>) {
        let mut inner = self.inner.lock().expect("pending parses mutex");
        let to_release: Vec<String> = inner
            .parses
            .iter()
            .filter_map(|(key, entry_arc)| {
                let has_result = entry_arc.lock().expect("pending entry mutex").result.is_some();
                if has_result && !keys.contains(key) {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .collect();
        for key in to_release {
            if let Some(entry_arc) = inner.parses.remove(&key) {
                let mut entry = entry_arc.lock().expect("pending entry mutex");
                entry.released = true;
                entry.result = None;
            }
        }
    }

    pub fn take(&self) -> Vec<ParseJob> {
        let mut inner = self.inner.lock().expect("pending parses mutex");
        inner.taken = true;
        let mut jobs = Vec::new();
        for key in &inner.order {
            let Some(entry_arc) = inner.parses.get(key) else {
                continue;
            };
            let entry = entry_arc.lock().expect("pending entry mutex");
            jobs.push(ParseJob {
                kind: entry.kind,
                language: Arc::clone(&entry.language),
                text: entry.text.clone(),
                file_name: entry.file_name.clone(),
                entry: Arc::clone(entry_arc),
                owner: Arc::clone(&self.inner),
            });
        }
        jobs
    }

    fn parse_entry(
        &self,
        key: &str,
        kind: ParseKind,
        language: &Arc<dyn Language>,
        text: &str,
        file_name: Option<&str>,
    ) -> Option<ParseResult> {
        enum Action {
            Return(Option<ParseResult>),
            ParsePlain,
            ParseLanguage,
        }

        let action = {
            let mut inner = self.inner.lock().expect("pending parses mutex");
            if let Some(existing_arc) = inner.parses.get(key).cloned() {
                let existing = existing_arc.lock().expect("pending entry mutex");
                if existing.kind == kind && existing.text == text {
                    if existing.failed {
                        Action::ParsePlain
                    } else {
                        Action::Return(existing.result.clone())
                    }
                } else {
                    drop(existing);
                    inner.parses.remove(key);
                    let mut entry = existing_arc.lock().expect("pending entry mutex");
                    entry.released = true;
                    entry.result = None;
                    Action::ParseLanguage
                }
            } else if inner.taken {
                Action::ParseLanguage
            } else {
                let char_len = text.chars().count();
                if char_len <= inner.budget {
                    inner.budget -= char_len;
                    Action::ParseLanguage
                } else {
                    let entry_arc = Arc::new(Mutex::new(PendingEntry {
                        kind,
                        language: Arc::clone(language),
                        text: text.to_owned(),
                        file_name: file_name.map(str::to_owned),
                        result: None,
                        failed: false,
                        released: false,
                    }));
                    inner.order.push(key.to_owned());
                    inner.parses.insert(key.to_owned(), entry_arc);
                    Action::Return(None)
                }
            }
        };

        match action {
            Action::Return(res) => res,
            Action::ParsePlain => Some(parse_for_kind(
                kind,
                plain_text_language().as_ref(),
                text,
                file_name,
            )),
            Action::ParseLanguage => Some(parse_for_kind(kind, language.as_ref(), text, file_name)),
        }
    }
}

fn execute_parse_job(index: usize, job: &ParseJob) -> ParseOutcome {
    let _guard = crate::pager::suppress_terminal_panic_hook();
    match catch_unwind(AssertUnwindSafe(|| job.compute())) {
        Ok(result) => ParseOutcome::Parsed { index, result },
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_owned()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "background parse panicked".to_owned()
            };
            ParseOutcome::Failed {
                index,
                failure: msg,
            }
        }
    }
}

/// Settle a [`ParseOutcome`] back into its originating [`ParseJob`].
pub fn settle_parse_outcome(jobs: &[ParseJob], outcome: ParseOutcome) {
    match outcome {
        ParseOutcome::Parsed { index, result } => {
            if let Some(job) = jobs.get(index)
                && job.finish(result).is_err()
            {
                job.fail();
            }
        }
        ParseOutcome::Failed { index, .. } => {
            if let Some(job) = jobs.get(index) {
                job.fail();
            }
        }
    }
}

/// Multi-threaded native background parser streaming [`ParseOutcome`]s over an [`mpsc::Receiver`].
pub struct BackgroundParser {
    jobs: Arc<Vec<ParseJob>>,
    rx: Receiver<ParseOutcome>,
    cancelled: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl BackgroundParser {
    pub fn jobs(&self) -> &[ParseJob] {
        &self.jobs
    }

    pub fn receiver(&self) -> &Receiver<ParseOutcome> {
        &self.rx
    }

    pub fn recv(&self) -> Option<ParseOutcome> {
        self.rx.recv().ok()
    }

    pub fn try_recv(&self) -> Option<ParseOutcome> {
        self.rx.try_recv().ok()
    }

    /// Receive the next outcome and settle its [`ParseJob`] immediately.
    pub fn recv_and_settle(&self) -> bool {
        let Some(outcome) = self.recv() else {
            return false;
        };
        settle_parse_outcome(&self.jobs, outcome);
        true
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Drop for BackgroundParser {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Start parsing `jobs` across native worker threads without serialization.
/// When `notify` is provided, a worker invokes it right after sending each outcome.
pub fn start_background_parse(
    jobs: Vec<ParseJob>,
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
) -> BackgroundParser {
    start_background_parse_with_cancel(jobs, notify, Arc::new(AtomicBool::new(false)))
}

/// Start parsing `jobs` across native worker threads sharing `cancelled`.
pub fn start_background_parse_with_cancel(
    jobs: Vec<ParseJob>,
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
    cancelled: Arc<AtomicBool>,
) -> BackgroundParser {
    let (tx, rx) = mpsc::channel();
    let jobs_arc = Arc::new(jobs);
    if jobs_arc.is_empty() {
        return BackgroundParser {
            jobs: jobs_arc,
            rx,
            cancelled,
            workers: Vec::new(),
        };
    }

    let parallelism = thread::available_parallelism().map_or(2, usize::from).max(1);
    let worker_count = jobs_arc.len().min(parallelism);
    let next_index = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::with_capacity(worker_count);

    for worker_idx in 0..worker_count {
        let tx = tx.clone();
        let jobs_ref = Arc::clone(&jobs_arc);
        let next_ref = Arc::clone(&next_index);
        let cancel_ref = Arc::clone(&cancelled);
        let notify_ref = notify.clone();
        let run_loop = move || {
            loop {
                if cancel_ref.load(Ordering::Relaxed) {
                    break;
                }
                let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                let Some(job) = jobs_ref.get(idx) else {
                    break;
                };
                let outcome = execute_parse_job(idx, job);
                if cancel_ref.load(Ordering::Relaxed) || tx.send(outcome).is_err() {
                    break;
                }
                if let Some(ref wake) = notify_ref {
                    wake();
                }
            }
        };
        if let Ok(handle) = thread::Builder::new()
            .name(format!("hixide-parse-{worker_idx}"))
            .stack_size(16 * 1024 * 1024)
            .spawn(run_loop)
        {
            workers.push(handle);
        }
    }

    BackgroundParser {
        jobs: jobs_arc,
        rx,
        cancelled,
        workers,
    }
}

/// Handle stopping a callback-driven background parse started with [`spawn_background_parser`].
pub struct BackgroundParseHandle {
    cancelled: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl BackgroundParseHandle {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn join(mut self) {
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for BackgroundParseHandle {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }
}

/// Parse `jobs` on background worker threads and deliver each [`ParseOutcome`] to `deliver`.
pub fn spawn_background_parser(
    jobs: Vec<ParseJob>,
    mut deliver: impl FnMut(ParseOutcome) + Send + 'static,
) -> BackgroundParseHandle {
    let cancelled = Arc::new(AtomicBool::new(false));
    if jobs.is_empty() {
        return BackgroundParseHandle {
            cancelled,
            join_handle: None,
        };
    }
    let cancel_ref = Arc::clone(&cancelled);
    let join_handle = thread::spawn(move || {
        let parser = start_background_parse_with_cancel(jobs, None, Arc::clone(&cancel_ref));
        while let Some(outcome) = parser.recv() {
            if cancel_ref.load(Ordering::Relaxed) {
                parser.cancel();
                break;
            }
            deliver(outcome);
        }
    });
    BackgroundParseHandle {
        cancelled,
        join_handle: Some(join_handle),
    }
}

/// Workspace file and Git object access for building and editing diff views.
pub trait DiffWorkspace: Send + Sync {
    fn resolve(&self, path: &str) -> Option<String>;
    fn read(&self, abs_path: &str) -> Option<String>;

    fn has_utf8_bom(&self, _abs_path: &str) -> Option<bool> {
        None
    }

    fn read_current(&self, abs_path: &str) -> Option<(String, bool)> {
        let text = self.read(abs_path)?;
        let has_bom = self.has_utf8_bom(abs_path).unwrap_or(false);
        Some((text, has_bom))
    }

    fn encode_file(&self, abs_path: &str, text: &str) -> Result<Vec<u8>, String> {
        if self.has_utf8_bom(abs_path) == Some(true) {
            Ok(encode_utf8_with_bom(text))
        } else {
            Ok(encode_utf8(text))
        }
    }

    fn write(&self, abs_path: &str, text: &str) -> Result<(), String> {
        fs::write(abs_path, text.as_bytes()).map_err(|e| e.to_string())
    }

    fn read_blob(&self, _object: &str) -> Option<String> {
        None
    }

    fn blob_has_utf8_bom(&self, _object: &str) -> Option<bool> {
        None
    }

    fn read_blobs(&self, _objects: &[String]) -> Option<HashMap<String, String>> {
        None
    }

    fn declared_tests(&self, _paths: &[String]) -> Option<HashMap<String, bool>> {
        None
    }
}

impl<T: DiffWorkspace + ?Sized> DiffWorkspace for Arc<T> {
    fn resolve(&self, path: &str) -> Option<String> {
        (**self).resolve(path)
    }

    fn read(&self, abs_path: &str) -> Option<String> {
        (**self).read(abs_path)
    }

    fn has_utf8_bom(&self, abs_path: &str) -> Option<bool> {
        (**self).has_utf8_bom(abs_path)
    }

    fn read_current(&self, abs_path: &str) -> Option<(String, bool)> {
        (**self).read_current(abs_path)
    }

    fn encode_file(&self, abs_path: &str, text: &str) -> Result<Vec<u8>, String> {
        (**self).encode_file(abs_path, text)
    }

    fn write(&self, abs_path: &str, text: &str) -> Result<(), String> {
        (**self).write(abs_path, text)
    }

    fn read_blob(&self, object: &str) -> Option<String> {
        (**self).read_blob(object)
    }

    fn blob_has_utf8_bom(&self, object: &str) -> Option<bool> {
        (**self).blob_has_utf8_bom(object)
    }

    fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, String>> {
        (**self).read_blobs(objects)
    }

    fn declared_tests(&self, paths: &[String]) -> Option<HashMap<String, bool>> {
        (**self).declared_tests(paths)
    }
}

impl<T: DiffWorkspace + ?Sized> DiffWorkspace for Box<T> {
    fn resolve(&self, path: &str) -> Option<String> {
        (**self).resolve(path)
    }

    fn read(&self, abs_path: &str) -> Option<String> {
        (**self).read(abs_path)
    }

    fn has_utf8_bom(&self, abs_path: &str) -> Option<bool> {
        (**self).has_utf8_bom(abs_path)
    }

    fn read_current(&self, abs_path: &str) -> Option<(String, bool)> {
        (**self).read_current(abs_path)
    }

    fn encode_file(&self, abs_path: &str, text: &str) -> Result<Vec<u8>, String> {
        (**self).encode_file(abs_path, text)
    }

    fn write(&self, abs_path: &str, text: &str) -> Result<(), String> {
        (**self).write(abs_path, text)
    }

    fn read_blob(&self, object: &str) -> Option<String> {
        (**self).read_blob(object)
    }

    fn blob_has_utf8_bom(&self, object: &str) -> Option<bool> {
        (**self).blob_has_utf8_bom(object)
    }

    fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, String>> {
        (**self).read_blobs(objects)
    }

    fn declared_tests(&self, paths: &[String]) -> Option<HashMap<String, bool>> {
        (**self).declared_tests(paths)
    }
}

const MAX_GIT_BATCH_REQUEST_BYTES: usize = 512;

fn batches<'a>(items: &'a [String], limit: usize) -> Vec<Vec<&'a str>> {
    let mut out = Vec::new();
    let mut batch: Vec<&'a str> = Vec::new();
    let mut length = 0usize;
    for item in items {
        if !batch.is_empty() && length + item.len() + 1 > limit {
            out.push(batch);
            batch = Vec::new();
            length = 0;
        }
        batch.push(item.as_str());
        length += item.len() + 1;
    }
    if !batch.is_empty() {
        out.push(batch);
    }
    out
}

pub(crate) fn valid_git_object(object: &str) -> bool {
    let len = object.len();
    (4..=64).contains(&len)
        && object
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !object.bytes().all(|b| b == b'0')
}

pub(crate) struct GitBatchOutput {
    pub status: Option<i32>,
    pub stdout: Option<Vec<u8>>,
}

pub(crate) fn parse_git_batch_output(
    objects: &[&str],
    output: &[u8],
    bom_states: &mut HashMap<String, bool>,
) -> HashMap<String, String> {
    static HEADER_RE: OnceLock<Regex> = OnceLock::new();
    let header_re = HEADER_RE.get_or_init(|| {
        Regex::new(r"^[0-9a-f]{4,64} ([^ ]+) ([0-9]+)$").expect("cat-file header regex")
    });

    let mut blobs = HashMap::new();
    let mut offset = 0usize;
    for &object in objects {
        let Some(rel_nl) = output[offset..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let header_end = offset + rel_nl;
        let Ok(header) = std::str::from_utf8(&output[offset..header_end]) else {
            break;
        };
        offset = header_end + 1;
        let Some(caps) = header_re.captures(header) else {
            continue;
        };
        let Ok(size) = caps[2].parse::<usize>() else {
            break;
        };
        if offset.saturating_add(size) >= output.len() || output[offset + size] != b'\n' {
            break;
        }
        let content = &output[offset..offset + size];
        offset += size + 1;
        if &caps[1] != "blob" {
            continue;
        }
        let (lang, source) =
            decode_language_input(None, content, DecodeLanguageInputOptions::default());
        if lang.read_only_reason().is_none() {
            blobs.insert(object.to_owned(), source.text);
            bom_states.insert(object.to_owned(), source.has_utf8_bom);
        }
    }
    blobs
}

pub(crate) fn read_git_blobs_with_runner(
    repo_root: &Path,
    objects: &[String],
    mut run: impl FnMut(&Path, &str) -> Result<GitBatchOutput, String>,
    bom_states: &mut HashMap<String, bool>,
) -> HashMap<String, String> {
    if objects.is_empty() {
        return HashMap::new();
    }
    let mut blobs = HashMap::new();
    let mut loaded_bom_states = HashMap::new();
    for batch in batches(objects, MAX_GIT_BATCH_REQUEST_BYTES) {
        let mut input = batch.join("\n");
        input.push('\n');
        let Ok(result) = run(repo_root, &input) else {
            return HashMap::new();
        };
        let Some(stdout) = result.stdout else {
            return HashMap::new();
        };
        if result.status != Some(0) {
            return HashMap::new();
        }
        for (obj, text) in parse_git_batch_output(&batch, &stdout, &mut loaded_bom_states) {
            blobs.insert(obj, text);
        }
    }
    for (obj, has_bom) in loaded_bom_states {
        bom_states.insert(obj, has_bom);
    }
    blobs
}

fn spawn_git_cat_file_batch(repo_root: &Path, input: &str) -> Result<GitBatchOutput, String> {
    let mut cmd = Command::new("git");
    clear_local_git_env(&mut cmd);
    let mut child = cmd
        .args(["cat-file", "--batch"])
        .current_dir(repo_root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    Ok(GitBatchOutput {
        status: output.status.code(),
        stdout: Some(output.stdout),
    })
}

fn read_test_attributes(repo_root: &Path, paths: &[String]) -> Vec<Option<bool>> {
    if paths.is_empty() {
        return Vec::new();
    }
    let mut payload = Vec::new();
    for p in paths {
        payload.extend_from_slice(p.as_bytes());
        payload.push(0);
    }
    let mut cmd = Command::new("git");
    clear_local_git_env(&mut cmd);
    let Ok(mut child) = cmd
        .args(["check-attr", "--stdin", "-z", "test"])
        .current_dir(repo_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return vec![None; paths.len()];
    };
    let stdin = child.stdin.take();
    let output = thread::scope(|scope| {
        let writer = scope.spawn(move || {
            if let Some(mut s) = stdin {
                let _ = s.write_all(&payload);
            }
        });
        let res = child.wait_with_output();
        let _ = writer.join();
        res
    });
    let Ok(out) = output else {
        return vec![None; paths.len()];
    };
    if !out.status.success() {
        return vec![None; paths.len()];
    }
    let decoded = String::from_utf8_lossy(&out.stdout);
    let fields: Vec<&str> = decoded.split('\0').collect();
    let mut declared = Vec::with_capacity(paths.len());
    for i in 0..paths.len() {
        let state = fields.get(i * 3 + 2).copied().unwrap_or("");
        declared.push(match state {
            "set" => Some(true),
            "unset" => Some(false),
            _ => None,
        });
    }
    declared
}

fn find_repo_root(cwd: &Path) -> Option<PathBuf> {
    let mut starts = vec![cwd.to_path_buf()];
    if let Ok(real) = fs::canonicalize(cwd)
        && real != cwd
    {
        starts.push(real);
    }
    for start in starts {
        let mut dir = start;
        for _ in 0..64 {
            if fs::metadata(dir.join(".git")).is_ok() {
                return Some(dir);
            }
            match dir.parent() {
                Some(parent) if parent != dir => dir = parent.to_path_buf(),
                _ => break,
            }
        }
    }
    None
}

fn within(abs: &Path, base: &Path) -> bool {
    let norm_abs = lexical_normalize(abs);
    let norm_base = lexical_normalize(base);
    norm_abs.starts_with(&norm_base)
}

fn has_git_component(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(s) if s == ".git"))
}

fn encode_with_spec(spec: (DecoderId, bool), text: &str) -> Result<Vec<u8>, String> {
    match spec {
        (DecoderId::Utf8, true) => Ok(encode_utf8_with_bom(text)),
        (DecoderId::Utf8, false) => Ok(encode_utf8(text)),
        (DecoderId::RawBytes, _) => encode_raw_bytes(text),
    }
}

fn read_regular_file_bytes(path: &Path) -> Option<Vec<u8>> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

#[derive(Default)]
struct RealWorkspaceState {
    blob_cache: HashMap<String, Option<String>>,
    blob_bom_cache: HashMap<String, bool>,
    encoders: HashMap<String, (DecoderId, bool)>,
    file_bom_cache: HashMap<String, bool>,
    test_attributes: HashMap<String, Option<bool>>,
}

struct RealWorkspaceInner {
    repo_root: Option<PathBuf>,
    bases: Vec<PathBuf>,
    real_bases: Vec<PathBuf>,
    state: Mutex<RealWorkspaceState>,
}

impl RealWorkspaceInner {
    fn bounded(&self, abs: &Path) -> bool {
        if abs.as_os_str().as_encoded_bytes().contains(&0) || has_git_component(abs) {
            return false;
        }
        if !self.bases.iter().any(|base| within(abs, base)) {
            return false;
        }
        let Ok(real) = fs::canonicalize(abs) else {
            return false;
        };
        !has_git_component(&real) && self.real_bases.iter().any(|base| within(&real, base))
    }
}

/// Real filesystem and Git workspace bounded physically and lexically to the repository
/// and invocation directory.
#[derive(Clone)]
pub struct RealWorkspace {
    inner: Arc<RealWorkspaceInner>,
}

/// Construct a [`RealWorkspace`] rooted at the enclosing Git repository and `cwd`.
pub fn real_workspace(cwd: impl AsRef<Path>) -> RealWorkspace {
    let raw_cwd = cwd.as_ref();
    let abs_cwd = if raw_cwd.is_absolute() {
        raw_cwd.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cur| cur.join(raw_cwd))
            .unwrap_or_else(|_| raw_cwd.to_path_buf())
    };
    let cwd_path = lexical_normalize(&abs_cwd);
    let repo_root = find_repo_root(&cwd_path);
    let bases = match repo_root.as_ref() {
        Some(root) if root != &cwd_path => vec![root.clone(), cwd_path],
        _ => vec![cwd_path],
    };
    let real_bases = bases
        .iter()
        .map(|b| fs::canonicalize(b).unwrap_or_else(|_| b.clone()))
        .collect();
    RealWorkspace {
        inner: Arc::new(RealWorkspaceInner {
            repo_root,
            bases,
            real_bases,
            state: Mutex::new(RealWorkspaceState::default()),
        }),
    }
}

impl RealWorkspace {
    fn decode_regular_file(&self, abs_path: &str) -> Option<(String, DecoderId, bool)> {
        let p = Path::new(abs_path);
        if !self.inner.bounded(p) {
            return None;
        }
        if lookup_language_for_file(Some(abs_path))
            .read_only_reason()
            .is_some()
        {
            return None;
        }
        let bytes = read_regular_file_bytes(p)?;
        let (language, source) = decode_language_input(
            Some(abs_path),
            &bytes,
            DecodeLanguageInputOptions::default(),
        );
        if language.read_only_reason().is_some() {
            return None;
        }
        Some((source.text, source.decoder_id, source.has_utf8_bom))
    }
}

impl DiffWorkspace for RealWorkspace {
    fn resolve(&self, path: &str) -> Option<String> {
        if path.contains('\0') || Path::new(path).is_absolute() {
            return None;
        }
        for base in &self.inner.bases {
            let abs = lexical_normalize(&base.join(path));
            if !self.inner.bounded(&abs) {
                continue;
            }
            if fs::metadata(&abs).is_ok_and(|m| m.is_file()) {
                return Some(abs.to_string_lossy().into_owned());
            }
        }
        None
    }

    fn read(&self, abs_path: &str) -> Option<String> {
        let (text, decoder_id, has_bom) = self.decode_regular_file(abs_path)?;
        let mut state = self.inner.state.lock().expect("workspace state mutex");
        state
            .encoders
            .insert(abs_path.to_owned(), (decoder_id, has_bom));
        state.file_bom_cache.insert(abs_path.to_owned(), has_bom);
        Some(text)
    }

    fn read_current(&self, abs_path: &str) -> Option<(String, bool)> {
        let (text, _, has_bom) = self.decode_regular_file(abs_path)?;
        Some((text, has_bom))
    }

    fn has_utf8_bom(&self, abs_path: &str) -> Option<bool> {
        self.inner
            .state
            .lock()
            .expect("workspace state mutex")
            .file_bom_cache
            .get(abs_path)
            .copied()
    }

    fn encode_file(&self, abs_path: &str, text: &str) -> Result<Vec<u8>, String> {
        let p = Path::new(abs_path);
        if !self.inner.bounded(p) {
            return Err(format!("Cannot write outside the workspace: {abs_path}"));
        }
        let selected = lookup_language_for_file(Some(abs_path));
        if let Some(reason) = selected.read_only_reason() {
            return Err(reason.to_owned());
        }
        let encoder = {
            let state = self.inner.state.lock().expect("workspace state mutex");
            state.encoders.get(abs_path).copied()
        };
        let spec = match encoder {
            Some(spec) => spec,
            None => {
                let bytes = read_regular_file_bytes(p)
                    .ok_or_else(|| format!("Cannot write non-regular file: {abs_path}"))?;
                let (lang, source) = decode_language_input(
                    Some(abs_path),
                    &bytes,
                    DecodeLanguageInputOptions::default(),
                );
                if let Some(reason) = lang.read_only_reason() {
                    return Err(reason.to_owned());
                }
                let spec = (source.decoder_id, source.has_utf8_bom);
                let mut state = self.inner.state.lock().expect("workspace state mutex");
                state
                    .file_bom_cache
                    .insert(abs_path.to_owned(), source.has_utf8_bom);
                state.encoders.insert(abs_path.to_owned(), spec);
                spec
            }
        };
        encode_with_spec(spec, text)
    }

    fn write(&self, abs_path: &str, text: &str) -> Result<(), String> {
        let encoded = self.encode_file(abs_path, text)?;
        atomic_write_regular_file(Path::new(abs_path), &encoded)
    }

    fn read_blob(&self, object: &str) -> Option<String> {
        self.read_blobs(&[object.to_owned()])?.remove(object)
    }

    fn blob_has_utf8_bom(&self, object: &str) -> Option<bool> {
        self.inner
            .state
            .lock()
            .expect("workspace state mutex")
            .blob_bom_cache
            .get(object)
            .copied()
    }

    fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, String>> {
        let mut seen = HashSet::new();
        let mut valid = Vec::new();
        for obj in objects {
            if valid_git_object(obj) && seen.insert(obj.clone()) {
                valid.push(obj.clone());
            }
        }
        let missing: Vec<String> = {
            let state = self.inner.state.lock().expect("workspace state mutex");
            valid
                .iter()
                .filter(|obj| !state.blob_cache.contains_key(*obj))
                .cloned()
                .collect()
        };
        if !missing.is_empty() {
            let mut loaded_bom = HashMap::new();
            let loaded = match self.inner.repo_root.as_ref() {
                None => HashMap::new(),
                Some(root) => read_git_blobs_with_runner(
                    root,
                    &missing,
                    spawn_git_cat_file_batch,
                    &mut loaded_bom,
                ),
            };
            let mut state = self.inner.state.lock().expect("workspace state mutex");
            for obj in missing {
                state.blob_cache.insert(obj.clone(), loaded.get(&obj).cloned());
                if let Some(&has_bom) = loaded_bom.get(&obj) {
                    state.blob_bom_cache.insert(obj, has_bom);
                }
            }
        }
        let state = self.inner.state.lock().expect("workspace state mutex");
        let mut found = HashMap::new();
        for obj in valid {
            if let Some(Some(text)) = state.blob_cache.get(&obj) {
                found.insert(obj, text.clone());
            }
        }
        Some(found)
    }

    fn declared_tests(&self, paths: &[String]) -> Option<HashMap<String, bool>> {
        let Some(ref repo_root) = self.inner.repo_root else {
            return Some(HashMap::new());
        };
        let mut unread = Vec::new();
        let mut repo_paths = Vec::new();
        {
            let mut state = self.inner.state.lock().expect("workspace state mutex");
            let mut seen = HashSet::new();
            for path in paths {
                if !seen.insert(path.as_str()) || state.test_attributes.contains_key(path) {
                    continue;
                }
                state.test_attributes.insert(path.clone(), None);
                let abs_opt = self
                    .resolve(path)
                    .map(PathBuf::from)
                    .or_else(|| (!Path::new(path).is_absolute()).then(|| lexical_normalize(&repo_root.join(path))));
                if let Some(abs) = abs_opt
                    && abs != *repo_root
                    && within(&abs, repo_root)
                    && let Ok(rel) = abs.strip_prefix(repo_root)
                {
                    let rel_str = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/");
                    if !rel_str.is_empty() {
                        unread.push(path.clone());
                        repo_paths.push(rel_str);
                    }
                }
            }
        }
        if !repo_paths.is_empty() {
            let results = read_test_attributes(repo_root, &repo_paths);
            let mut state = self.inner.state.lock().expect("workspace state mutex");
            for (idx, is_test) in results.into_iter().enumerate() {
                state.test_attributes.insert(unread[idx].clone(), is_test);
            }
        }
        let state = self.inner.state.lock().expect("workspace state mutex");
        let mut declared = HashMap::new();
        for path in paths {
            if let Some(Some(is_test)) = state.test_attributes.get(path) {
                declared.insert(path.clone(), *is_test);
            }
        }
        Some(declared)
    }
}

/// Languages chosen for the old and new sides of a single diff file.
#[derive(Clone)]
pub struct DiffFileLanguages {
    pub old_language: Arc<dyn Language>,
    pub new_language: Arc<dyn Language>,
}

impl std::fmt::Debug for DiffFileLanguages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiffFileLanguages")
            .field("old_language", &self.old_language.id())
            .field("new_language", &self.new_language.id())
            .finish()
    }
}

/// Mapping from a verified new-side diff line to its workspace file line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLineTarget {
    pub abs_path: String,
    pub new_line: usize,
    pub marker_len: usize,
}

/// Per-hunk workspace verification and encoding metadata captured when a diff opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunkInfo {
    pub abs_path: Option<String>,
    pub new_start: usize,
    pub new_count: usize,
    pub verified: bool,
    pub old_file_has_utf8_bom: Option<bool>,
    pub new_file_has_utf8_bom: Option<bool>,
    pub old_no_trailing_newline: bool,
    pub new_no_trailing_newline: bool,
}

/// Captured workspace state and verified line mappings driving in-place diff editing.
#[derive(Clone)]
pub struct DiffEdit {
    pub source_text: Option<String>,
    pub lines: HashMap<usize, DiffLineTarget>,
    pub file_text: HashMap<String, String>,
    pub file_boms: HashMap<String, bool>,
    old_file_lines: Arc<dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync>,
    pub languages: Vec<DiffFileLanguages>,
    pub hunks: Vec<DiffHunkInfo>,
}

impl DiffEdit {
    pub fn new(
        source_text: Option<String>,
        lines: HashMap<usize, DiffLineTarget>,
        file_text: HashMap<String, String>,
        old_file_lines: Arc<dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync>,
        languages: Vec<DiffFileLanguages>,
        hunks: Vec<DiffHunkInfo>,
    ) -> Self {
        Self {
            source_text,
            lines,
            file_text,
            file_boms: HashMap::new(),
            old_file_lines,
            languages,
            hunks,
        }
    }

    pub fn old_file_lines(&self, file_index: usize) -> Option<Vec<Line>> {
        (self.old_file_lines)(file_index)
    }

    pub fn old_file_lines_fn(&self) -> Arc<dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync> {
        Arc::clone(&self.old_file_lines)
    }
}

#[derive(Clone)]
struct FileMapping {
    abs_path: String,
    language: Arc<dyn Language>,
    file_text: String,
    has_utf8_bom: Option<bool>,
    file_line_starts: Vec<usize>,
    new_to_diff: HashMap<usize, usize>,
}

/// Bidirectional UTF-8 byte offset map between verified diff lines and workspace files.
#[derive(Clone)]
pub struct DiffMaps {
    root_files: Vec<(String, Arc<dyn Language>)>,
    mappings: HashMap<String, FileMapping>,
    by_diff_line: HashMap<usize, (String, usize)>,
    diff_line_starts: Vec<usize>,
    raw_lines: Vec<String>,
}

impl DiffMaps {
    pub fn root_files_with_languages(&self) -> &[(String, Arc<dyn Language>)] {
        &self.root_files
    }

    pub fn to_file(&self, diff_offset: usize) -> Option<FileLocation> {
        let d = line_index_of(&self.diff_line_starts, diff_offset);
        let (path, new_line) = self.by_diff_line.get(&d)?;
        let m = self.mappings.get(path)?;
        let col_bytes = diff_offset.saturating_sub(self.diff_line_starts[d]);
        let raw = self.raw_lines.get(d).map(String::as_str).unwrap_or("");
        let marker_bytes = raw.chars().next().map_or(0, char::len_utf8);
        if col_bytes < marker_bytes || marker_bytes == 0 && col_bytes < 1 {
            // An empty trimmed context line has no marker; any other line's column 0 is its marker.
            if !raw.is_empty() {
                return None;
            }
        }
        let bom_bytes = if *new_line == 0 && raw[marker_bytes..].starts_with('\u{FEFF}') {
            '\u{FEFF}'.len_utf8()
        } else {
            0
        };
        let file_rel = col_bytes.saturating_sub(marker_bytes + bom_bytes);
        Some(FileLocation {
            path: m.abs_path.clone(),
            offset: m.file_line_starts[*new_line] + file_rel,
        })
    }

    pub fn from_file(&self, file_path: &str, file_offset: usize) -> Option<usize> {
        let m = self.mappings.get(file_path)?;
        let n = line_index_of(&m.file_line_starts, file_offset);
        let &diff_line = m.new_to_diff.get(&n)?;
        let col_bytes = file_offset.saturating_sub(m.file_line_starts[n]);
        let raw = self
            .raw_lines
            .get(diff_line)
            .map(String::as_str)
            .unwrap_or("");
        let marker_bytes = raw.chars().next().map_or(0, char::len_utf8);
        let bom_bytes = if n == 0 && raw[marker_bytes..].starts_with('\u{FEFF}') {
            '\u{FEFF}'.len_utf8()
        } else {
            0
        };
        Some(self.diff_line_starts[diff_line] + marker_bytes + bom_bytes + col_bytes)
    }
}

impl DiffOffsetMap for DiffMaps {
    fn root_files(&self) -> Vec<String> {
        self.root_files.iter().map(|(p, _)| p.clone()).collect()
    }

    fn to_file(&self, diff_offset: usize) -> Option<FileLocation> {
        DiffMaps::to_file(self, diff_offset)
    }

    fn from_file(&self, file_path: &str, file_offset: usize) -> Option<usize> {
        DiffMaps::from_file(self, file_path, file_offset)
    }
}

/// Split diff lines and their byte/code-point column tables.
#[derive(Clone)]
pub struct TextLines {
    pub text: String,
    pub raw_lines: Vec<String>,
    pub line_starts: Vec<usize>,
    pub columns: CodePointColumns,
}

/// Cached workspace file text and UTF-8 BOM flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFile {
    pub file_text: Option<String>,
    pub has_utf8_bom: Option<bool>,
}

#[derive(Clone)]
struct LoadedFile {
    file_text: Option<String>,
    file_doc: Option<Document>,
    file_line_starts: Vec<usize>,
    has_utf8_bom: Option<bool>,
    highlighted_lines: Option<Vec<Line>>,
    rendered_lines: Option<Option<Vec<Line>>>,
    pending: bool,
    key: Option<String>,
}

#[derive(Clone)]
struct BuiltSection {
    line: usize,
    offset: usize,
    abs_path: Option<String>,
    lines: Vec<Line>,
    node: StructureNode,
    definitions: HashMap<String, Vec<Definition>>,
    hunks: Vec<DiffHunkInfo>,
    mapping: Option<FileMapping>,
    old_file_lines: Arc<dyn Fn() -> Option<Vec<Line>> + Send + Sync>,
    waiting_on: Vec<String>,
}

#[derive(Clone)]
struct OriginCache {
    cache: WorkspaceCache,
    abs_paths: HashSet<String>,
}

#[derive(Default)]
struct WorkspaceCacheState {
    files: HashMap<String, WorkspaceFile>,
    sections: HashMap<ViewMode, HashMap<String, BuiltSection>>,
    recent_parses: HashMap<String, LoadedFile>,
    lines: Option<TextLines>,
    origin: Option<OriginCache>,
}

/// Session-scoped cache reusing workspace file reads and unchanged diff sections across builds.
#[derive(Clone, Default)]
pub struct WorkspaceCache {
    state: Arc<Mutex<WorkspaceCacheState>>,
}

impl WorkspaceCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lines_of(&self, text: &str) -> TextLines {
        let mut state = self.state.lock().expect("workspace cache mutex");
        if let Some(ref existing) = state.lines
            && existing.text == text
        {
            return existing.clone();
        }
        let line_starts = compute_line_starts(text);
        let columns = CodePointColumns::new(text, line_starts.clone());
        let built = TextLines {
            text: text.to_owned(),
            raw_lines: text.split('\n').map(str::to_owned).collect(),
            line_starts,
            columns,
        };
        state.lines = Some(built.clone());
        built
    }

    pub fn file(&self, abs_path: &str) -> Option<WorkspaceFile> {
        self.state
            .lock()
            .expect("workspace cache mutex")
            .files
            .get(abs_path)
            .cloned()
    }

    pub fn remember_file(&self, abs_path: &str, file: WorkspaceFile) -> WorkspaceFile {
        let origin = {
            let mut state = self.state.lock().expect("workspace cache mutex");
            state.files.insert(abs_path.to_owned(), file.clone());
            state.origin.clone()
        };
        if let Some(orig) = origin
            && !orig.abs_paths.contains(abs_path)
        {
            orig.cache.remember_file(abs_path, file.clone());
        }
        file
    }

    fn section(&self, key: &str) -> Option<BuiltSection> {
        let state = self.state.lock().expect("workspace cache mutex");
        let mut waiting = None;
        for mode in [ViewMode::Source, ViewMode::Rendered] {
            if let Some(sections) = state.sections.get(&mode)
                && let Some(section) = sections.get(key)
            {
                if section.waiting_on.is_empty() {
                    return Some(section.clone());
                }
                if waiting.is_none() {
                    waiting = Some(section.clone());
                }
            }
        }
        waiting
    }

    fn sections_for_mode(&self, view_mode: ViewMode) -> HashMap<String, BuiltSection> {
        self.state
            .lock()
            .expect("workspace cache mutex")
            .sections
            .get(&view_mode)
            .cloned()
            .unwrap_or_default()
    }

    fn recent_parses(&self) -> HashMap<String, LoadedFile> {
        self.state
            .lock()
            .expect("workspace cache mutex")
            .recent_parses
            .clone()
    }

    pub fn waited_on(&self) -> HashSet<String> {
        let origin = self
            .state
            .lock()
            .expect("workspace cache mutex")
            .origin
            .clone();
        if let Some(orig) = origin {
            return orig.cache.waited_on();
        }
        let state = self.state.lock().expect("workspace cache mutex");
        let latest: Vec<&HashMap<String, BuiltSection>> = state.sections.values().collect();
        let mut waited = HashSet::new();
        for sections in &latest {
            for (key, section) in *sections {
                if latest
                    .iter()
                    .all(|other| other.get(key).is_none_or(|s| !s.waiting_on.is_empty()))
                {
                    for parse in &section.waiting_on {
                        waited.insert(parse.clone());
                    }
                }
            }
        }
        waited
    }

    fn remember_build(
        &self,
        view_mode: ViewMode,
        sections: HashMap<String, BuiltSection>,
        recent_parses: Option<HashMap<String, LoadedFile>>,
    ) {
        let origin = {
            let mut state = self.state.lock().expect("workspace cache mutex");
            state.sections.insert(view_mode, sections.clone());
            if let Some(recent) = recent_parses {
                state.recent_parses = recent;
            }
            state.origin.clone()
        };
        if let Some(orig) = origin {
            let is_fresh = |section: &BuiltSection| -> bool {
                section
                    .abs_path
                    .as_ref()
                    .is_some_and(|p| orig.abs_paths.contains(p))
            };
            let mut merged = HashMap::new();
            for (k, sec) in orig.cache.sections_for_mode(view_mode) {
                if is_fresh(&sec) {
                    merged.insert(k, sec);
                }
            }
            for (k, sec) in sections {
                if !is_fresh(&sec) {
                    merged.insert(k, sec);
                }
            }
            orig.cache.remember_build(view_mode, merged, None);
        }
    }

    pub fn forget(&self, abs_path: &str) {
        let mut state = self.state.lock().expect("workspace cache mutex");
        state.files.remove(abs_path);
        for sections in state.sections.values_mut() {
            sections.retain(|_, sec| sec.abs_path.as_deref() != Some(abs_path));
        }
        let prefix = new_file_key(abs_path, "");
        state
            .recent_parses
            .retain(|key, _| !key.starts_with(&prefix));
    }

    pub fn editing<I, S>(&self, abs_paths: I) -> WorkspaceCache
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let fresh_paths: HashSet<String> = abs_paths.into_iter().map(Into::into).collect();
        let copy = {
            let state = self.state.lock().expect("workspace cache mutex");
            WorkspaceCache {
                state: Arc::new(Mutex::new(WorkspaceCacheState {
                    files: state.files.clone(),
                    sections: state.sections.clone(),
                    recent_parses: state.recent_parses.clone(),
                    lines: state.lines.clone(),
                    origin: Some(OriginCache {
                        cache: self.clone(),
                        abs_paths: fresh_paths.clone(),
                    }),
                })),
            }
        };
        for path in &fresh_paths {
            copy.forget(path);
        }
        copy
    }
}

fn placed_section(section: &BuiltSection, line: usize, offset: usize) -> BuiltSection {
    let line_delta = line as isize - section.line as isize;
    let offset_delta = offset as isize - section.offset as isize;
    if line_delta == 0 && offset_delta == 0 {
        return section.clone();
    }

    let shift_usize = |val: usize, delta: isize| -> usize { (val as isize + delta).max(0) as usize };

    enum Step<'a> {
        Enter(&'a StructureNode),
        Leave(usize),
    }

    let mut stack = vec![Step::Enter(&section.node)];
    let mut built_stack: Vec<StructureNode> = Vec::new();
    while let Some(step) = stack.pop() {
        match step {
            Step::Enter(node) => {
                built_stack.push(StructureNode {
                    kind: node.kind,
                    label: node.label.clone(),
                    name: node.name.clone(),
                    name_offset: node.name_offset.map(|n| shift_usize(n, offset_delta)),
                    start_line: shift_usize(node.start_line, line_delta),
                    end_line: shift_usize(node.end_line, line_delta),
                    start_col: node.start_col,
                    end_col: node.end_col,
                    start_offset: shift_usize(node.start_offset, offset_delta),
                    end_offset: shift_usize(node.end_offset, offset_delta),
                    depth: node.depth,
                    children: Vec::new(),
                    meta: node.meta.clone(),
                    ast_kinds: node.ast_kinds.clone(),
                });
                if !node.children.is_empty() {
                    stack.push(Step::Leave(node.children.len()));
                    for child in node.children.iter().rev() {
                        stack.push(Step::Enter(child));
                    }
                }
            }
            Step::Leave(count) => {
                let split_at = built_stack.len() - count;
                let children = built_stack.split_off(split_at);
                if let Some(parent) = built_stack.last_mut() {
                    parent.children = children;
                }
            }
        }
    }

    let definitions = section
        .definitions
        .iter()
        .map(|(name, list)| {
            let shifted = list
                .iter()
                .map(|d| Definition {
                    name: d.name.clone(),
                    kind: d.kind,
                    start_line: shift_usize(d.start_line, line_delta),
                    end_line: shift_usize(d.end_line, line_delta),
                    start_offset: shift_usize(d.start_offset, offset_delta),
                    end_offset: shift_usize(d.end_offset, offset_delta),
                })
                .collect();
            (name.clone(), shifted)
        })
        .collect();

    let mapping = section.mapping.as_ref().map(|m| FileMapping {
        abs_path: m.abs_path.clone(),
        language: Arc::clone(&m.language),
        file_text: m.file_text.clone(),
        has_utf8_bom: m.has_utf8_bom,
        file_line_starts: m.file_line_starts.clone(),
        new_to_diff: m
            .new_to_diff
            .iter()
            .map(|(&file_line, &diff_line)| (file_line, shift_usize(diff_line, line_delta)))
            .collect(),
    });

    BuiltSection {
        line,
        offset,
        abs_path: section.abs_path.clone(),
        lines: section.lines.clone(),
        node: built_stack.pop().expect("placed section root"),
        definitions,
        hunks: section.hunks.clone(),
        mapping,
        old_file_lines: Arc::clone(&section.old_file_lines),
        waiting_on: section.waiting_on.clone(),
    }
}

struct SharedParses {
    remaining: HashMap<String, usize>,
    recent: HashMap<String, LoadedFile>,
    parsed: HashMap<String, LoadedFile>,
}

impl SharedParses {
    fn new(keys: &[String], recent: HashMap<String, LoadedFile>) -> Self {
        let mut remaining = HashMap::new();
        for key in keys {
            *remaining.entry(key.clone()).or_insert(0) += 1;
        }
        Self {
            remaining,
            recent,
            parsed: HashMap::new(),
        }
    }

    fn get_or_parse(&mut self, key: &str, parse_fn: impl FnOnce() -> LoadedFile) -> LoadedFile {
        let left = *self
            .remaining
            .get(key)
            .unwrap_or_else(|| panic!("A diff build parsed {key}, which it did not count."));
        let file = if let Some(f) = self.parsed.get(key) {
            f.clone()
        } else if let Some(f) = self.recent.get(key) {
            f.clone()
        } else {
            parse_fn()
        };
        if left > 1 {
            self.remaining.insert(key.to_owned(), left - 1);
            self.parsed.insert(key.to_owned(), file.clone());
        } else {
            self.remaining.insert(key.to_owned(), 0);
            self.parsed.remove(key);
        }
        file
    }
}

#[derive(Clone, Default)]
struct SectionParses {
    new_file: Option<(String, String)>,
    old_blob: Option<(String, String)>,
}

fn new_file_key(abs_path: &str, language_id: &str) -> String {
    format!("{abs_path}\0{language_id}")
}

fn old_blob_key(file_name: Option<&str>, object: &str, language: &dyn Language) -> String {
    format!(
        "\0diff-old-blob:{:?}:{}:{}",
        file_name,
        object,
        language.id()
    )
}

fn reconstructed_old_key(file: &DiffFile, file_index: usize, language: &dyn Language) -> String {
    format!(
        "\0diff-old:{}:{:?}:{:?}:{}",
        file_index,
        file.old_path,
        file.new_path,
        language.id()
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Old,
    New,
}

fn first_char_str(s: &str) -> &str {
    s.chars().next().map_or("", |c| &s[..c.len_utf8()])
}

fn is_no_newline_marker(line: Option<&str>) -> bool {
    line.is_some_and(|l| l.strip_suffix('\r').unwrap_or(l) == "\\ No newline at end of file")
}

fn diff_body_text<'a>(
    raw_lines: &'a [String],
    hunk: &DiffHunk,
    line: usize,
    strip_transport: bool,
) -> &'a str {
    let mut text = raw_lines.get(line).map_or("", |s| strip_first_char(s));
    if raw_lines
        .get(hunk.header_line)
        .is_some_and(|h| h.ends_with('\r'))
        && (strip_transport || is_no_newline_marker(raw_lines.get(line + 1).map(String::as_str)))
        && let Some(stripped) = text.strip_suffix('\r')
    {
        text = stripped;
    }
    text
}

fn decoded_initial_diff_body_line(body: &str, source_line: Option<usize>) -> &str {
    if source_line == Some(0) {
        body.strip_prefix('\u{FEFF}').unwrap_or(body)
    } else {
        body
    }
}

fn diff_body_matches(
    source_text: Option<&str>,
    raw_lines: &[String],
    hunk: &DiffHunk,
    line: usize,
    source_line: Option<usize>,
    source_has_utf8_bom: Option<bool>,
) -> bool {
    let Some(source_text) = source_text else {
        return false;
    };
    let exact_body = diff_body_text(raw_lines, hunk, line, false);
    if source_line == Some(0)
        && let Some(has_bom) = source_has_utf8_bom
        && exact_body.starts_with('\u{FEFF}') != has_bom
    {
        return false;
    }
    let exact = decoded_initial_diff_body_line(exact_body, source_line);
    let transport_stripped =
        decoded_initial_diff_body_line(diff_body_text(raw_lines, hunk, line, true), source_line);
    source_text == exact || source_text == transport_stripped
}

fn content_lines(text: &str, has_utf8_bom: bool) -> Vec<String> {
    if text.is_empty() {
        return if has_utf8_bom {
            vec![String::new()]
        } else {
            Vec::new()
        };
    }
    let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn belongs_to_side(kind: Option<DiffLineKind>, side: Side) -> bool {
    matches!(
        (kind, side),
        (Some(DiffLineKind::Ctx), _)
            | (Some(DiffLineKind::Del), Side::Old)
            | (Some(DiffLineKind::Add), Side::New)
    )
}

fn no_trailing_newline(
    hunk: &DiffHunk,
    side: Side,
    raw_lines: &[String],
    model_lines: &[DiffLine],
) -> bool {
    for i in (hunk.header_line + 1)..=hunk.end_line {
        if !is_no_newline_marker(raw_lines.get(i).map(String::as_str)) {
            continue;
        }
        let previous = i.checked_sub(1).and_then(|p| model_lines.get(p)).map(|l| l.kind);
        if belongs_to_side(previous, side) {
            return true;
        }
    }
    false
}

fn hunk_side_has_utf8_bom(
    hunk: &DiffHunk,
    side: Side,
    raw_lines: &[String],
    model_lines: &[DiffLine],
) -> Option<bool> {
    for i in (hunk.header_line + 1)..=hunk.end_line {
        let Some(entry) = model_lines.get(i) else {
            continue;
        };
        if !belongs_to_side(Some(entry.kind), side) {
            continue;
        }
        let source_line = match side {
            Side::Old => entry.old_line,
            Side::New => entry.new_line,
        };
        if source_line == Some(0) {
            return Some(diff_body_text(raw_lines, hunk, i, false).starts_with('\u{FEFF}'));
        }
    }
    None
}

fn file_side_has_utf8_bom(
    file: &DiffFile,
    side: Side,
    raw_lines: &[String],
    model_lines: &[DiffLine],
) -> Option<bool> {
    for hunk in &file.hunks {
        if let Some(has_bom) = hunk_side_has_utf8_bom(hunk, side, raw_lines, model_lines) {
            return Some(has_bom);
        }
    }
    None
}

fn file_matches_side(
    file: &DiffFile,
    side: Side,
    text: &str,
    raw_lines: &[String],
    model_lines: &[DiffLine],
    has_utf8_bom: Option<bool>,
) -> bool {
    if text.is_empty()
        && has_utf8_bom == Some(true)
        && file_side_has_utf8_bom(file, side, raw_lines, model_lines) != Some(true)
    {
        return false;
    }
    let source_lines = content_lines(text, has_utf8_bom.unwrap_or(false));
    for hunk in &file.hunks {
        for i in (hunk.header_line + 1)..=hunk.end_line {
            let Some(entry) = model_lines.get(i) else {
                continue;
            };
            if !belongs_to_side(Some(entry.kind), side) {
                continue;
            }
            let source_line = match side {
                Side::Old => entry.old_line,
                Side::New => entry.new_line,
            };
            let Some(sl) = source_line else {
                return false;
            };
            if !diff_body_matches(
                source_lines.get(sl).map(String::as_str),
                raw_lines,
                hunk,
                i,
                Some(sl),
                has_utf8_bom,
            ) {
                return false;
            }
        }
        if no_trailing_newline(hunk, side, raw_lines, model_lines) && text.ends_with('\n') {
            return false;
        }
    }
    true
}

fn hunk_side_lines(
    hunk: &DiffHunk,
    side: Side,
    raw_lines: &[String],
    model_lines: &[DiffLine],
    strip_transport: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    for i in (hunk.header_line + 1)..=hunk.end_line {
        let Some(entry) = model_lines.get(i) else {
            continue;
        };
        if belongs_to_side(Some(entry.kind), side) {
            let source_line = match side {
                Side::Old => entry.old_line,
                Side::New => entry.new_line,
            };
            let text = diff_body_text(raw_lines, hunk, i, strip_transport);
            out.push(decoded_initial_diff_body_line(text, source_line).to_owned());
        }
    }
    out
}

fn hunk_start(start: usize, count: usize) -> usize {
    if count == 0 {
        start
    } else {
        start.saturating_sub(1)
    }
}

pub(crate) fn reconstruct_old_file(
    file: &DiffFile,
    new_text: &str,
    raw_lines: &[String],
    model_lines: &[DiffLine],
    new_has_utf8_bom: Option<bool>,
) -> Option<String> {
    if !file_matches_side(file, Side::New, new_text, raw_lines, model_lines, new_has_utf8_bom) {
        return None;
    }
    let mut lines = content_lines(new_text, new_has_utf8_bom.unwrap_or(false));
    let mut trailing_newline = new_text.ends_with('\n');
    let mut hunks: Vec<&DiffHunk> = file.hunks.iter().collect();
    hunks.sort_by(|a, b| {
        hunk_start(b.new_start, b.new_count)
            .cmp(&hunk_start(a.new_start, a.new_count))
            .then_with(|| b.header_line.cmp(&a.header_line))
    });
    for hunk in hunks {
        let mut old_side = hunk_side_lines(hunk, Side::Old, raw_lines, model_lines, false);
        let mut new_side = hunk_side_lines(hunk, Side::New, raw_lines, model_lines, false);
        if old_side.len() != hunk.old_count || new_side.len() != hunk.new_count {
            return None;
        }
        let start = hunk_start(hunk.new_start, hunk.new_count);
        if start + new_side.len() > lines.len() {
            return None;
        }
        if lines[start..start + new_side.len()] != new_side[..] {
            new_side = hunk_side_lines(hunk, Side::New, raw_lines, model_lines, true);
            if lines[start..start + new_side.len()] != new_side[..] {
                return None;
            }
            old_side = hunk_side_lines(hunk, Side::Old, raw_lines, model_lines, true);
        }
        let touches_end = start + new_side.len() == lines.len();
        lines.splice(start..start + new_side.len(), old_side);
        if touches_end {
            trailing_newline = !no_trailing_newline(hunk, Side::Old, raw_lines, model_lines);
        }
    }
    let old_text = if lines.is_empty() {
        String::new()
    } else {
        let mut joined = lines.join("\n");
        if trailing_newline {
            joined.push('\n');
        }
        joined
    };
    let old_has_utf8_bom =
        file_side_has_utf8_bom(file, Side::Old, raw_lines, model_lines).or(new_has_utf8_bom);
    if file_matches_side(file, Side::Old, &old_text, raw_lines, model_lines, old_has_utf8_bom) {
        Some(old_text)
    } else {
        None
    }
}

fn old_blob_text(
    object: &str,
    old_blobs: Option<&HashMap<String, String>>,
    ws: &dyn DiffWorkspace,
) -> Option<String> {
    if !valid_git_object(object) {
        return None;
    }
    match old_blobs {
        Some(map) => map.get(object).cloned(),
        None => ws.read_blob(object),
    }
}

fn shown_old_object(file: &DiffFile) -> Option<&str> {
    if file.hunks.is_empty() {
        return None;
    }
    let obj = file.old_object.as_deref()?;
    valid_git_object(obj).then_some(obj)
}

fn old_objects(model: &DiffModel, wanted: impl Fn(&DiffFile, usize) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    for (idx, file) in model.files.iter().enumerate() {
        if let Some(obj) = shown_old_object(file)
            && wanted(file, idx)
        {
            out.push(obj.to_owned());
        }
    }
    out
}

/// Select old-side and new-side [`Language`]s for every file in `model`.
pub fn diff_languages(
    text: &str,
    model: &DiffModel,
    ws: &dyn DiffWorkspace,
) -> Vec<DiffFileLanguages> {
    let raw_lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    let needed_objects = old_objects(model, |file, _| {
        !filename_settles_language(file.old_path.as_deref().or(file.new_path.as_deref()))
    });
    let old_blobs = ws.read_blobs(&needed_objects);

    let first_lines = |file: &DiffFile, side: Side| -> Option<String> {
        let hunk = file.hunks.iter().find(|h| match side {
            Side::Old => h.old_start == 1 && h.old_count > 0,
            Side::New => h.new_start == 1 && h.new_count > 0,
        })?;
        Some(hunk_side_lines(hunk, side, &raw_lines, &model.lines, false).join("\n"))
    };

    model
        .files
        .iter()
        .map(|file| {
            let new_name = file.new_path.as_deref().or(file.old_path.as_deref());
            let new_language = if filename_settles_language(new_name) {
                Some(lookup_language_for_file(new_name))
            } else {
                let first = first_lines(file, Side::New);
                let mut selected = language_matching_sources(new_name, first.as_deref());
                if selected.is_none()
                    && !file.hunks.is_empty()
                    && let Some(ref np) = file.new_path
                    && let Some(abs) = ws.resolve(np)
                    && let Some(ft) = ws.read(&abs)
                {
                    selected = language_matching_sources(new_name, [ft.as_str()]);
                }
                selected
            };

            let old_name = file.old_path.as_deref().or(file.new_path.as_deref());
            let old_language = if filename_settles_language(old_name) {
                Some(lookup_language_for_file(old_name))
            } else {
                let first = first_lines(file, Side::Old);
                let mut selected = language_matching_sources(old_name, first.as_deref());
                if selected.is_none()
                    && let Some(ref obj) = file.old_object
                    && let Some(blob) = old_blob_text(obj, old_blobs.as_ref(), ws)
                {
                    selected = language_matching_sources(old_name, [blob.as_str()]);
                }
                selected
            };

            let fallback = plain_text_language();
            let resolved_old = old_language
                .clone()
                .or_else(|| new_language.clone())
                .unwrap_or_else(|| Arc::clone(&fallback));
            let resolved_new = new_language
                .or(old_language)
                .unwrap_or(fallback);
            DiffFileLanguages {
                old_language: resolved_old,
                new_language: resolved_new,
            }
        })
        .collect()
}

/// Complete output of [`build_diff_document`].
pub struct BuiltDiffDocument {
    pub doc: Document,
    pub maps: Arc<DiffMaps>,
    pub edit: DiffEdit,
}

/// Build a diff [`Document`], semantic [`DiffMaps`], and editable [`DiffEdit`] with default options.
pub fn build_diff_document(
    text: &str,
    model: &DiffModel,
    ws: &dyn DiffWorkspace,
) -> BuiltDiffDocument {
    build_diff_document_with_options(text, model, ws, None, ViewMode::Source, None, None)
        .expect("default diff languages match model.files length")
}

/// Build a diff [`Document`], semantic [`DiffMaps`], and editable [`DiffEdit`] with explicit
/// cache, view mode, per-file languages, and deferred background parse state.
pub fn build_diff_document_with_options(
    text: &str,
    model: &DiffModel,
    ws: &dyn DiffWorkspace,
    cache: Option<&WorkspaceCache>,
    view_mode: ViewMode,
    languages: Option<&[DiffFileLanguages]>,
    pending: Option<&PendingParses>,
) -> Result<BuiltDiffDocument, String> {
    let owned_cache;
    let cache = match cache {
        Some(c) => c,
        None => {
            owned_cache = WorkspaceCache::new();
            &owned_cache
        }
    };
    let owned_languages;
    let languages = match languages {
        Some(langs) => langs,
        None => {
            owned_languages = diff_languages(text, model, ws);
            &owned_languages
        }
    };
    if languages.len() != model.files.len() {
        return Err(format!(
            "A diff of {} files was given languages for {}.",
            model.files.len(),
            languages.len()
        ));
    }

    let text_lines = cache.lines_of(text);
    let raw_lines = &text_lines.raw_lines;
    let diff_line_starts = &text_lines.line_starts;
    let diff_columns = &text_lines.columns;

    let mut lines: Vec<Line> = vec![Line::default(); raw_lines.len()];
    let fill_plain = |lines: &mut [Line], from: usize, to: usize| {
        for (i, slot) in lines.iter_mut().enumerate().take(to).skip(from) {
            let raw = raw_lines.get(i).map_or("", String::as_str);
            let kind = model.lines.get(i).map_or(DiffLineKind::Other, |l| l.kind);
            *slot = plain_diff_line(raw, kind);
        }
    };

    let mut unclaimed = 0usize;
    for file in &model.files {
        fill_plain(&mut lines, unclaimed, file.header_line);
        unclaimed = file.end_line + 1;
    }
    fill_plain(&mut lines, unclaimed, raw_lines.len());

    struct SectionPlan {
        key: String,
        reused: Option<BuiltSection>,
        parses: SectionParses,
    }

    let plans: Vec<SectionPlan> = model
        .files
        .iter()
        .enumerate()
        .map(|(file_index, file)| {
            let langs = &languages[file_index];
            let sec_start = diff_line_starts[file.header_line];
            let sec_end = line_end_offset(diff_line_starts, text, file.end_line);
            let section_text = &text[sec_start..sec_end];
            let mode_tag = if can_render_diff_lines(langs.old_language.as_ref())
                || can_render_diff_lines(langs.new_language.as_ref())
            {
                match view_mode {
                    ViewMode::Source => "source",
                    ViewMode::Rendered => "rendered",
                }
            } else {
                ""
            };
            let key = format!(
                "{}\0{}\0{}\0{}",
                langs.old_language.id(),
                langs.new_language.id(),
                mode_tag,
                section_text
            );
            let known = cache.section(&key);
            let reused = known.filter(|sec| {
                sec.waiting_on.is_empty()
                    || sec
                        .waiting_on
                        .iter()
                        .any(|p| pending.is_some_and(|pend| pend.waiting(p)))
            });
            let parses = if reused.is_some() {
                SectionParses::default()
            } else {
                section_parses(file, langs, ws)
            };
            SectionPlan {
                key,
                reused,
                parses,
            }
        })
        .collect();

    let needed_blob_objects: Vec<String> = plans
        .iter()
        .filter_map(|p| {
            if p.reused.is_none() {
                p.parses.old_blob.as_ref().map(|(_, obj)| obj.clone())
            } else {
                None
            }
        })
        .collect();
    let old_blobs = ws.read_blobs(&needed_blob_objects);

    let parse_keys: Vec<String> = plans
        .iter()
        .flat_map(|p| {
            if p.reused.is_none() {
                let mut keys = Vec::new();
                if let Some((ref k, _)) = p.parses.new_file {
                    keys.push(k.clone());
                }
                if let Some((ref k, _)) = p.parses.old_blob {
                    keys.push(k.clone());
                }
                keys
            } else {
                Vec::new()
            }
        })
        .collect();
    let mut shared = SharedParses::new(&parse_keys, cache.recent_parses());

    let mut used = HashMap::new();
    let mut recent_parses: Option<HashMap<String, LoadedFile>> = None;
    let mut structure = Vec::with_capacity(model.files.len());
    let mut definitions: HashMap<String, Vec<Definition>> = HashMap::new();
    let mut section_mappings: Vec<FileMapping> = Vec::new();
    let mut hunks: Vec<DiffHunkInfo> = Vec::new();
    let mut old_file_line_fns: Vec<Arc<dyn Fn() -> Option<Vec<Line>> + Send + Sync>> =
        Vec::with_capacity(model.files.len());

    for (file_index, file) in model.files.iter().enumerate() {
        let plan = &plans[file_index];
        let section = if let Some(ref reused) = plan.reused {
            let placed = placed_section(reused, file.header_line, diff_line_starts[file.header_line]);
            for (i, line) in placed.lines.iter().enumerate() {
                lines[file.header_line + i] = line.clone();
            }
            placed
        } else {
            fill_plain(&mut lines, file.header_line, file.end_line + 1);
            let mut recorded = HashMap::new();
            let built = build_section(
                file,
                file_index,
                &languages[file_index],
                &plan.parses,
                SectionBuildCtx {
                    text,
                    raw_lines,
                    model_lines: &model.lines,
                    lines: &mut lines,
                    diff_line_starts,
                    diff_columns,
                    ws,
                    cache,
                    view_mode,
                    pending,
                    old_blobs: old_blobs.as_ref(),
                    shared: &mut shared,
                    recorded: &mut recorded,
                },
            );
            if built.waiting_on.is_empty() {
                recent_parses = Some(recorded);
            }
            built
        };

        used.insert(plan.key.clone(), section.clone());
        structure.push(section.node);
        for (name, list) in section.definitions {
            definitions.entry(name).or_default().extend(list);
        }
        hunks.extend(section.hunks);
        if let Some(mapping) = section.mapping {
            section_mappings.push(mapping);
        }
        old_file_line_fns.push(section.old_file_lines);
    }

    cache.remember_build(view_mode, used, recent_parses);
    if let Some(pend) = pending {
        pend.keep_only(&cache.waited_on());
    }

    let flat_structure = flatten_structure(&structure);
    let doc = Document {
        text: text.to_owned(),
        lines,
        structure,
        flat_structure,
        definitions,
    };

    let (ordered_paths, merged) = merged_mappings(&section_mappings);
    let maps = Arc::new(build_maps(
        diff_line_starts,
        raw_lines,
        &ordered_paths,
        &merged,
    ));
    let edit = build_edit(
        text,
        raw_lines,
        &ordered_paths,
        &merged,
        hunks,
        latest_old_file_lines(old_file_line_fns),
        languages.to_vec(),
    );

    Ok(BuiltDiffDocument { doc, maps, edit })
}

fn plain_diff_line(text: &str, kind: DiffLineKind) -> Line {
    let spans = if kind == DiffLineKind::Other && !text.is_empty() {
        vec![Span::simple(0, text, TokenClass::Plain)]
    } else {
        Vec::new()
    };
    Line::with_spans(text, spans)
}

fn section_parses(
    file: &DiffFile,
    langs: &DiffFileLanguages,
    ws: &dyn DiffWorkspace,
) -> SectionParses {
    if file.hunks.is_empty() {
        return SectionParses::default();
    }
    let abs_path = file
        .new_path
        .as_deref()
        .filter(|_| langs.new_language.read_only_reason().is_none())
        .and_then(|p| ws.resolve(p));
    let new_file = abs_path.map(|abs| {
        let key = new_file_key(&abs, langs.new_language.id());
        (key, abs)
    });
    let old_blob = shown_old_object(file)
        .filter(|_| langs.old_language.read_only_reason().is_none())
        .map(|obj| {
            let key = old_blob_key(
                file.old_path.as_deref().or(file.new_path.as_deref()),
                obj,
                langs.old_language.as_ref(),
            );
            (key, obj.to_owned())
        });
    SectionParses { new_file, old_blob }
}

struct SectionBuildCtx<'a> {
    text: &'a str,
    raw_lines: &'a [String],
    model_lines: &'a [DiffLine],
    lines: &'a mut [Line],
    diff_line_starts: &'a [usize],
    diff_columns: &'a CodePointColumns,
    ws: &'a dyn DiffWorkspace,
    cache: &'a WorkspaceCache,
    view_mode: ViewMode,
    pending: Option<&'a PendingParses>,
    old_blobs: Option<&'a HashMap<String, String>>,
    shared: &'a mut SharedParses,
    recorded: &'a mut HashMap<String, LoadedFile>,
}

impl SectionBuildCtx<'_> {
    fn parse_recorded(&mut self, key: &str, f: impl FnOnce() -> LoadedFile) -> LoadedFile {
        let loaded = self.shared.get_or_parse(key, f);
        self.recorded.insert(key.to_owned(), loaded.clone());
        loaded
    }
}

fn read_workspace_file(ws: &dyn DiffWorkspace, abs_path: &str) -> WorkspaceFile {
    let file_text = ws.read(abs_path);
    let has_utf8_bom = file_text.as_ref().and_then(|_| ws.has_utf8_bom(abs_path));
    WorkspaceFile {
        file_text,
        has_utf8_bom,
    }
}

fn load_new_file(
    key: &str,
    abs_path: &str,
    language: &Arc<dyn Language>,
    ctx: &mut SectionBuildCtx<'_>,
) -> LoadedFile {
    let ws = ctx.ws;
    let cache = ctx.cache;
    let pending = ctx.pending;
    ctx.parse_recorded(key, || {
        let WorkspaceFile {
            file_text,
            has_utf8_bom,
        } = cache
            .file(abs_path)
            .unwrap_or_else(|| cache.remember_file(abs_path, read_workspace_file(ws, abs_path)));
        let Some(text) = file_text else {
            return LoadedFile {
                file_text: None,
                file_doc: None,
                file_line_starts: Vec::new(),
                has_utf8_bom,
                highlighted_lines: None,
                rendered_lines: None,
                pending: false,
                key: None,
            };
        };
        let parsed_doc = match pending {
            Some(pend) => pend.document(key, language, &text, Some(abs_path)),
            None => Some(language.parse_document(&text, Some(abs_path), false)),
        };
        let is_pending = parsed_doc.is_none();
        let file_doc = parsed_doc
            .unwrap_or_else(|| plain_text_language().parse_document(&text, Some(abs_path), false));
        let file_line_starts = compute_line_starts(&text);
        LoadedFile {
            file_text: Some(text),
            file_doc: Some(file_doc),
            file_line_starts,
            has_utf8_bom,
            highlighted_lines: None,
            rendered_lines: None,
            pending: is_pending,
            key: Some(key.to_owned()),
        }
    })
}

fn old_file_highlight(
    key: &str,
    text: &str,
    file_name: Option<&str>,
    language: &Arc<dyn Language>,
    pending: Option<&PendingParses>,
) -> Option<Vec<Line>> {
    match pending {
        Some(pend) => pend.lines(key, language, text, file_name),
        None => Some(language.highlight_lines(text, file_name, false)),
    }
}

fn highlighted_old_file(
    key: &str,
    file_text: Option<String>,
    file_name: Option<&str>,
    language: &Arc<dyn Language>,
    has_utf8_bom: Option<bool>,
    pending: Option<&PendingParses>,
) -> LoadedFile {
    let lines = file_text
        .as_deref()
        .and_then(|t| old_file_highlight(key, t, file_name, language, pending));
    let is_pending = file_text.is_some() && lines.is_none();
    let highlighted_lines = match (&file_text, lines) {
        (Some(t), None) => Some(plain_text_language().highlight_lines(t, file_name, false)),
        (_, l) => l,
    };
    LoadedFile {
        file_text,
        file_doc: None,
        file_line_starts: Vec::new(),
        has_utf8_bom,
        highlighted_lines,
        rendered_lines: None,
        pending: is_pending,
        key: Some(key.to_owned()),
    }
}

fn load_old_file(
    file: &DiffFile,
    language: &Arc<dyn Language>,
    new_file: Option<&LoadedFile>,
    old_blob: Option<&(String, String)>,
    reconstructed_key: &str,
    ctx: &mut SectionBuildCtx<'_>,
) -> LoadedFile {
    if file.hunks.is_empty() || language.read_only_reason().is_some() {
        return LoadedFile {
            file_text: None,
            file_doc: None,
            file_line_starts: Vec::new(),
            has_utf8_bom: None,
            highlighted_lines: None,
            rendered_lines: None,
            pending: false,
            key: None,
        };
    }
    let file_name = file.old_path.as_deref().or(file.new_path.as_deref());
    let inferred_old_bom = file_side_has_utf8_bom(file, Side::Old, ctx.raw_lines, ctx.model_lines)
        .or_else(|| new_file.and_then(|nf| nf.has_utf8_bom));

    if let Some((key, object)) = old_blob {
        let ws = ctx.ws;
        let old_blobs = ctx.old_blobs;
        let pending = ctx.pending;
        let blob = ctx.parse_recorded(key, || {
            let blob_text = old_blob_text(object, old_blobs, ws);
            let bom = blob_text
                .as_ref()
                .and_then(|_| ws.blob_has_utf8_bom(object).or(inferred_old_bom));
            highlighted_old_file(key, blob_text, file_name, language, bom, pending)
        });
        if let Some(ref bt) = blob.file_text
            && file_matches_side(
                file,
                Side::Old,
                bt,
                ctx.raw_lines,
                ctx.model_lines,
                blob.has_utf8_bom,
            )
        {
            return blob;
        }
    }

    let reconstructed_text = new_file
        .and_then(|nf| nf.file_text.as_deref())
        .and_then(|nt| {
            reconstruct_old_file(
                file,
                nt,
                ctx.raw_lines,
                ctx.model_lines,
                new_file.and_then(|nf| nf.has_utf8_bom),
            )
        });
    highlighted_old_file(
        reconstructed_key,
        reconstructed_text,
        file_name,
        language,
        inferred_old_bom,
        ctx.pending,
    )
}

fn displayed_file_lines(
    file: Option<&mut LoadedFile>,
    language: &dyn Language,
    file_name: Option<&str>,
    mode: ViewMode,
) -> Option<Vec<Line>> {
    let file = file?;
    let source = file
        .file_doc
        .as_ref()
        .map(|d| d.lines.clone())
        .or_else(|| file.highlighted_lines.clone());
    if mode == ViewMode::Source || !can_render_diff_lines(language) || file.file_text.is_none() {
        return source;
    }
    if file.rendered_lines.is_none() {
        let text = file.file_text.as_deref().unwrap_or("");
        let rendered = rendered_lines_for(language, text, file_name, None)
            .ok()
            .flatten();
        file.rendered_lines = Some(rendered);
    }
    file.rendered_lines.clone().flatten().or(source)
}

fn old_file_lines_closure(
    old_file: &LoadedFile,
    file_name: Option<&str>,
    language: &Arc<dyn Language>,
    pending: Option<&PendingParses>,
) -> Arc<dyn Fn() -> Option<Vec<Line>> + Send + Sync> {
    let (Some(key), Some(file_text)) = (old_file.key.clone(), old_file.file_text.clone()) else {
        return Arc::new(|| None);
    };
    let file_name_owned = file_name.map(str::to_owned);
    let lang = Arc::clone(language);
    let pend = pending.cloned();
    Arc::new(move || {
        old_file_highlight(
            &key,
            &file_text,
            file_name_owned.as_deref(),
            &lang,
            pend.as_ref(),
        )
    })
}

fn latest_old_file_lines(
    closures: Vec<Arc<dyn Fn() -> Option<Vec<Line>> + Send + Sync>>,
) -> Arc<dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync> {
    let latest: Mutex<Option<(usize, Vec<Line>)>> = Mutex::new(None);
    Arc::new(move |file_index| {
        if let Some((cached_idx, ref cached_lines)) = *latest.lock().expect("old_file_lines mutex")
            && cached_idx == file_index
        {
            return Some(cached_lines.clone());
        }
        let lines = closures.get(file_index).and_then(|f| f());
        if let Some(ref l) = lines {
            *latest.lock().expect("old_file_lines mutex") = Some((file_index, l.clone()));
        }
        lines
    })
}

fn build_section(
    file: &DiffFile,
    file_index: usize,
    langs: &DiffFileLanguages,
    parses: &SectionParses,
    mut ctx: SectionBuildCtx<'_>,
) -> BuiltSection {
    let mut loaded = parses
        .new_file
        .as_ref()
        .map(|(key, abs)| load_new_file(key, abs, &langs.new_language, &mut ctx));
    let abs_path = parses.new_file.as_ref().map(|(_, abs)| abs.clone());

    let recon_key = reconstructed_old_key(file, file_index, langs.old_language.as_ref());
    let mut old_file = load_old_file(
        file,
        &langs.old_language,
        loaded.as_ref(),
        parses.old_blob.as_ref(),
        &recon_key,
        &mut ctx,
    );

    let new_file_name = file.new_path.as_deref().or(file.old_path.as_deref());
    let old_file_name = file.old_path.as_deref().or(file.new_path.as_deref());

    let new_source_lines = loaded.as_ref().and_then(|l| {
        l.file_doc
            .as_ref()
            .map(|d| d.lines.clone())
            .or_else(|| l.highlighted_lines.clone())
    });
    let old_source_lines = old_file
        .highlighted_lines
        .clone()
        .or_else(|| old_file.file_doc.as_ref().map(|d| d.lines.clone()));

    let new_file_lines = displayed_file_lines(
        loaded.as_mut(),
        langs.new_language.as_ref(),
        new_file_name,
        ctx.view_mode,
    );
    let old_displayed_lines = displayed_file_lines(
        Some(&mut old_file),
        langs.old_language.as_ref(),
        old_file_name,
        ctx.view_mode,
    );

    let file_text = loaded.as_ref().and_then(|l| l.file_text.clone());
    let file_doc = loaded.as_ref().and_then(|l| l.file_doc.clone());
    let file_line_starts = loaded
        .as_ref()
        .map_or_else(Vec::new, |l| l.file_line_starts.clone());

    let mut mapping = match (abs_path.as_ref(), file_text.as_ref()) {
        (Some(abs), Some(ft)) => Some(FileMapping {
            abs_path: abs.clone(),
            language: Arc::clone(&langs.new_language),
            file_text: ft.clone(),
            has_utf8_bom: loaded.as_ref().and_then(|l| l.has_utf8_bom),
            file_line_starts: file_line_starts.clone(),
            new_to_diff: HashMap::new(),
        }),
        _ => None,
    };

    for i in file.header_line..=file.end_line {
        if ctx.model_lines.get(i).map(|l| l.kind) != Some(DiffLineKind::Meta) {
            continue;
        }
        let t = ctx.raw_lines.get(i).map_or("", String::as_str);
        if t.is_empty() {
            continue;
        }
        let cls = if t.starts_with("diff --git ") {
            TokenClass::SectionHeader
        } else {
            TokenClass::DiffMeta
        };
        ctx.lines[i].spans = vec![Span::simple(0, t, cls)];
    }

    let mut definitions: HashMap<String, Vec<Definition>> = HashMap::new();
    let mut hunks: Vec<DiffHunkInfo> = Vec::with_capacity(file.hunks.len());
    let mut hunk_nodes: Vec<StructureNode> = Vec::with_capacity(file.hunks.len());

    let raw_slice_refs: Vec<&str> = ctx.raw_lines.iter().map(String::as_str).collect();

    for hunk in &file.hunks {
        hunk_nodes.push(build_hunk(
            hunk,
            HunkBuildCtx {
                raw_lines: ctx.raw_lines,
                raw_line_refs: &raw_slice_refs,
                model_lines: ctx.model_lines,
                lines: ctx.lines,
                diff_line_starts: ctx.diff_line_starts,
                diff_columns: ctx.diff_columns,
                file_doc: file_doc.as_ref(),
                file_text: file_text.as_deref(),
                file_line_starts: &file_line_starts,
                old_file_has_utf8_bom: old_file.has_utf8_bom,
                new_file_has_utf8_bom: loaded.as_ref().and_then(|l| l.has_utf8_bom),
                new_file_lines: new_file_lines.as_deref(),
                old_file_lines: old_displayed_lines.as_deref(),
                new_source_lines: new_source_lines.as_deref(),
                old_source_lines: old_source_lines.as_deref(),
                mapping: mapping.as_mut(),
                definitions: &mut definitions,
                hunks: &mut hunks,
                new_language: langs.new_language.as_ref(),
                old_language: langs.old_language.as_ref(),
                new_file_name,
                old_file_name,
                view_mode: ctx.view_mode,
            },
        ));
    }

    let label = file
        .new_path
        .as_deref()
        .or(file.old_path.as_deref())
        .unwrap_or("(unknown file)");
    let mut waiting_on = Vec::new();
    if loaded.as_ref().is_some_and(|l| l.pending)
        && let Some((ref k, _)) = parses.new_file
    {
        waiting_on.push(k.clone());
    }
    if old_file.pending
        && let Some(ref k) = old_file.key
    {
        waiting_on.push(k.clone());
    }

    BuiltSection {
        line: file.header_line,
        offset: ctx.diff_line_starts[file.header_line],
        abs_path,
        lines: ctx.lines[file.header_line..=file.end_line].to_vec(),
        node: StructureNode {
            kind: StructureKind::Section,
            label: format!("▸ {label}"),
            name: file.new_path.clone(),
            name_offset: None,
            start_line: file.header_line,
            end_line: file.end_line,
            start_col: 0,
            end_col: cp_len(
                ctx.raw_lines
                    .get(file.end_line)
                    .map_or("", String::as_str),
            ),
            start_offset: ctx.diff_line_starts[file.header_line],
            end_offset: line_end_offset(ctx.diff_line_starts, ctx.text, file.end_line),
            depth: 0,
            children: hunk_nodes,
            meta: None,
            ast_kinds: Vec::new(),
        },
        definitions,
        hunks,
        mapping,
        old_file_lines: old_file_lines_closure(
            &old_file,
            old_file_name,
            &langs.old_language,
            ctx.pending,
        ),
        waiting_on,
    }
}

struct FragmentLine {
    diff_line: usize,
    code: String,
    omits_utf8_bom: bool,
    render: bool,
}

struct HunkBuildCtx<'a> {
    raw_lines: &'a [String],
    raw_line_refs: &'a [&'a str],
    model_lines: &'a [DiffLine],
    lines: &'a mut [Line],
    diff_line_starts: &'a [usize],
    diff_columns: &'a CodePointColumns,
    file_doc: Option<&'a Document>,
    file_text: Option<&'a str>,
    file_line_starts: &'a [usize],
    old_file_has_utf8_bom: Option<bool>,
    new_file_has_utf8_bom: Option<bool>,
    new_file_lines: Option<&'a [Line]>,
    old_file_lines: Option<&'a [Line]>,
    new_source_lines: Option<&'a [Line]>,
    old_source_lines: Option<&'a [Line]>,
    mapping: Option<&'a mut FileMapping>,
    definitions: &'a mut HashMap<String, Vec<Definition>>,
    hunks: &'a mut Vec<DiffHunkInfo>,
    new_language: &'a dyn Language,
    old_language: &'a dyn Language,
    new_file_name: Option<&'a str>,
    old_file_name: Option<&'a str>,
    view_mode: ViewMode,
}

fn file_line_text<'a>(
    file_text: Option<&'a str>,
    file_line_starts: &[usize],
    n: usize,
) -> Option<&'a str> {
    let ft = file_text?;
    let &start = file_line_starts.get(n)?;
    let end = if n + 1 < file_line_starts.len() {
        file_line_starts[n + 1] - 1
    } else {
        ft.len()
    };
    Some(&ft[start..end])
}

fn build_hunk(hunk: &DiffHunk, mut ctx: HunkBuildCtx<'_>) -> StructureNode {
    let header_raw = ctx
        .raw_lines
        .get(hunk.header_line)
        .map_or("", String::as_str);
    ctx.lines[hunk.header_line].spans = vec![Span::simple(0, header_raw, TokenClass::DiffHunk)];

    let old_no_trailing_newline =
        no_trailing_newline(hunk, Side::Old, ctx.raw_lines, ctx.model_lines);
    let new_no_trailing_newline =
        no_trailing_newline(hunk, Side::New, ctx.raw_lines, ctx.model_lines);
    let diff_has_utf8_bom = hunk_side_has_utf8_bom(hunk, Side::New, ctx.raw_lines, ctx.model_lines);

    let mut verified = ctx.file_doc.is_some()
        && !(ctx.file_text == Some("")
            && ctx.new_file_has_utf8_bom == Some(true)
            && diff_has_utf8_bom != Some(true));

    for i in (hunk.header_line + 1)..=hunk.end_line {
        if !verified {
            break;
        }
        let Some(entry) = ctx.model_lines.get(i) else {
            continue;
        };
        if !matches!(entry.kind, DiffLineKind::Ctx | DiffLineKind::Add) {
            continue;
        }
        let Some(new_line) = entry.new_line else {
            verified = false;
            break;
        };
        let fl = file_line_text(ctx.file_text, ctx.file_line_starts, new_line);
        if !diff_body_matches(
            fl,
            ctx.raw_lines,
            hunk,
            i,
            Some(new_line),
            ctx.new_file_has_utf8_bom,
        ) {
            verified = false;
        }
    }
    if verified
        && new_no_trailing_newline
        && ctx.file_text.is_some_and(|ft| ft.ends_with('\n'))
    {
        verified = false;
    }

    ctx.hunks.push(DiffHunkInfo {
        abs_path: ctx.mapping.as_ref().map(|m| m.abs_path.clone()),
        new_start: hunk.new_start,
        new_count: hunk.new_count,
        verified,
        old_file_has_utf8_bom: ctx.old_file_has_utf8_bom,
        new_file_has_utf8_bom: ctx.new_file_has_utf8_bom,
        old_no_trailing_newline,
        new_no_trailing_newline,
    });

    let mut new_to_diff: HashMap<usize, usize> = HashMap::new();
    let mut new_fragment: Vec<FragmentLine> = Vec::new();
    let mut old_fragment: Vec<FragmentLine> = Vec::new();
    let mut source_fallbacks: HashMap<usize, Line> = HashMap::new();

    for i in (hunk.header_line + 1)..=hunk.end_line {
        let Some(entry) = ctx.model_lines.get(i) else {
            continue;
        };
        let t = ctx.raw_lines.get(i).map_or("", String::as_str);
        if entry.kind == DiffLineKind::Meta {
            if !t.is_empty() {
                ctx.lines[i].spans = vec![Span::simple(0, t, TokenClass::DiffMeta)];
            }
            continue;
        }
        if !matches!(
            entry.kind,
            DiffLineKind::Ctx | DiffLineKind::Add | DiffLineKind::Del
        ) {
            continue;
        }

        let body = strip_first_char(t);
        let old_code = decoded_initial_diff_body_line(body, entry.old_line);
        let new_code = decoded_initial_diff_body_line(body, entry.new_line);
        if entry.kind == DiffLineKind::Add {
            ctx.lines[i].bg = Some(LineBg::Add);
        } else if entry.kind == DiffLineKind::Del {
            ctx.lines[i].bg = Some(LineBg::Del);
        }

        if entry.kind == DiffLineKind::Ctx {
            old_fragment.push(FragmentLine {
                diff_line: i,
                code: old_code.to_owned(),
                omits_utf8_bom: old_code.len() != body.len(),
                render: false,
            });
        }

        if entry.kind == DiffLineKind::Del {
            let mut render_via_fragment = false;
            if let Some(old_idx) = entry.old_line {
                if let Some(sl) = ctx.old_source_lines.and_then(|s| s.get(old_idx)) {
                    source_fallbacks.insert(i, sl.clone());
                }
                let displayed = ctx.old_file_lines.and_then(|s| s.get(old_idx));
                let line_text = match displayed {
                    Some(disp)
                        if ctx.view_mode == ViewMode::Rendered
                            && can_render_diff_lines(ctx.old_language) =>
                    {
                        format!("{}{}", first_char_str(t), disp.text)
                    }
                    _ => t.to_owned(),
                };
                if ctx.view_mode == ViewMode::Rendered
                    && displayed.is_some_and(|d| d.rendered_source_hidden)
                {
                    ctx.lines[i].rendered_source_hidden = true;
                }
                if let Some(disp) = displayed
                    && let Some(shown) = complete_file_line(&ctx.lines[i], &line_text, &disp.spans)
                {
                    ctx.lines[i] = shown;
                } else {
                    render_via_fragment = true;
                }
            } else {
                render_via_fragment = true;
            }
            old_fragment.push(FragmentLine {
                diff_line: i,
                code: old_code.to_owned(),
                omits_utf8_bom: old_code.len() != body.len(),
                render: render_via_fragment,
            });
            continue;
        }

        let Some(n) = entry.new_line else {
            continue;
        };
        let verified_doc = verified.then_some(ctx.file_doc).flatten();
        if verified_doc.is_some() {
            new_to_diff.insert(n, i);
            if let Some(sl) = ctx.new_source_lines.and_then(|s| s.get(n)) {
                source_fallbacks.insert(i, sl.clone());
            }
            if let Some(ref mut m) = ctx.mapping {
                m.new_to_diff.entry(n).or_insert(i);
            }
        }
        let rendered = if ctx.view_mode == ViewMode::Rendered
            && can_render_diff_lines(ctx.new_language)
        {
            ctx.new_file_lines.and_then(|s| s.get(n))
        } else {
            None
        };
        let line_text = match rendered {
            Some(r) => format!("{}{}", first_char_str(t), r.text),
            None => t.to_owned(),
        };
        let shown = verified_doc.and_then(|doc| {
            let spans = ctx
                .new_file_lines
                .and_then(|s| s.get(n))
                .map(|l| l.spans.as_slice())
                .or_else(|| doc.lines.get(n).map(|l| l.spans.as_slice()))?;
            complete_file_line(&ctx.lines[i], &line_text, spans)
        });
        if let Some(mut shown_line) = shown {
            if rendered.is_some_and(|r| r.rendered_source_hidden) {
                shown_line.rendered_source_hidden = true;
            }
            ctx.lines[i] = shown_line;
        } else {
            new_fragment.push(FragmentLine {
                diff_line: i,
                code: new_code.to_owned(),
                omits_utf8_bom: new_code.len() != body.len(),
                render: true,
            });
        }
    }

    let new_parsed = apply_fragment_spans(
        &new_fragment,
        ctx.lines,
        ctx.raw_lines,
        FragmentRenderSpec {
            language: ctx.new_language,
            file_name: ctx.new_file_name,
            view_mode: ctx.view_mode,
            mid_file: hunk.new_start > 1,
            complete_file: verified,
        },
    );
    if let Some(ref parsed) = new_parsed {
        for (index, frag) in new_fragment.iter().enumerate() {
            if let Some(sl) = parsed.lines.get(index) {
                source_fallbacks.insert(frag.diff_line, sl.clone());
            }
        }
    }

    if old_fragment.iter().any(|f| f.render) {
        let old_parsed = apply_fragment_spans(
            &old_fragment,
            ctx.lines,
            ctx.raw_lines,
            FragmentRenderSpec {
                language: ctx.old_language,
                file_name: ctx.old_file_name,
                view_mode: ctx.view_mode,
                mid_file: hunk.old_start > 1,
                complete_file: ctx.old_file_lines.is_some(),
            },
        );
        if let Some(ref parsed) = old_parsed {
            for (index, frag) in old_fragment.iter().enumerate() {
                if let Some(sl) = parsed.lines.get(index) {
                    source_fallbacks.insert(frag.diff_line, sl.clone());
                }
            }
        }
    }

    if ctx.view_mode == ViewMode::Rendered {
        restore_lossy_rendered_changes(hunk, &mut ctx, &source_fallbacks);
    }

    let mut children = Vec::new();
    if let Some(doc) = ctx.file_doc
        && !new_to_diff.is_empty()
    {
        children = ctx.new_language.hunk_structure(HunkStructureContext {
            doc,
            line_to_diff: &new_to_diff,
            source_omits_utf8_bom: ctx.new_file_has_utf8_bom == Some(true),
            source_line_starts: ctx.file_line_starts,
            hunk_end: hunk.end_line,
            diff_line_starts: ctx.diff_line_starts,
            diff_columns: ctx.diff_columns,
            raw_lines: ctx.raw_line_refs,
            definitions: ctx.definitions,
        });
    } else if let Some(ref parsed) = new_parsed
        && !new_fragment.is_empty()
    {
        let frag_to_diff: HashMap<usize, usize> = new_fragment
            .iter()
            .enumerate()
            .map(|(idx, f)| (idx, f.diff_line))
            .collect();
        let frag_text = new_fragment
            .iter()
            .map(|f| f.code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let frag_starts = compute_line_starts(&frag_text);
        let omits_bom = new_fragment.iter().any(|f| f.omits_utf8_bom);
        children = ctx.new_language.hunk_structure(HunkStructureContext {
            doc: parsed,
            line_to_diff: &frag_to_diff,
            source_omits_utf8_bom: omits_bom,
            source_line_starts: &frag_starts,
            hunk_end: hunk.end_line,
            diff_line_starts: ctx.diff_line_starts,
            diff_columns: ctx.diff_columns,
            raw_lines: ctx.raw_line_refs,
            definitions: ctx.definitions,
        });
    }

    let note = if ctx.file_doc.is_none() {
        "  (no workspace file)"
    } else if verified {
        ""
    } else {
        "  (workspace differs)"
    };
    let base_label = if !hunk.context.is_empty() {
        format!("@@ {}", hunk.context)
    } else {
        format!(
            "@@ -{},{} +{},{}",
            hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count
        )
    };
    let end_raw = ctx.raw_lines.get(hunk.end_line).map_or("", String::as_str);

    StructureNode {
        kind: StructureKind::Hunk,
        label: format!("{base_label}{note}"),
        name: None,
        name_offset: None,
        start_line: hunk.header_line,
        end_line: hunk.end_line,
        start_col: 0,
        end_col: cp_len(end_raw),
        start_offset: ctx.diff_line_starts[hunk.header_line],
        end_offset: ctx.diff_line_starts[hunk.end_line] + end_raw.len(),
        depth: 1,
        children,
        meta: None,
        ast_kinds: Vec::new(),
    }
}

fn restore_lossy_rendered_changes(
    hunk: &DiffHunk,
    ctx: &mut HunkBuildCtx<'_>,
    source_fallbacks: &HashMap<usize, Line>,
) {
    let mut deletions: Vec<usize> = Vec::new();
    let mut additions: Vec<usize> = Vec::new();
    for line in (hunk.header_line + 1)..=hunk.end_line {
        let kind = ctx.model_lines.get(line).map(|l| l.kind);
        match kind {
            Some(DiffLineKind::Del) => deletions.push(line),
            Some(DiffLineKind::Add) => additions.push(line),
            Some(DiffLineKind::Meta)
                if is_no_newline_marker(ctx.raw_lines.get(line).map(String::as_str)) => {}
            _ => {
                if !deletions.is_empty() || !additions.is_empty() {
                    restore_lossy_change_group(&deletions, &additions, ctx, source_fallbacks);
                    deletions.clear();
                    additions.clear();
                }
            }
        }
    }
    if !deletions.is_empty() || !additions.is_empty() {
        restore_lossy_change_group(&deletions, &additions, ctx, source_fallbacks);
    }
}

fn restore_lossy_change_group(
    deletions: &[usize],
    additions: &[usize],
    ctx: &mut HunkBuildCtx<'_>,
    source_fallbacks: &HashMap<usize, Line>,
) {
    let mut restore = HashSet::new();
    for &line in deletions.iter().chain(additions.iter()) {
        let raw_body = strip_first_char(&ctx.raw_lines[line]);
        let disp_body = strip_first_char(&ctx.lines[line].text);
        if ctx.lines[line].rendered_source_hidden || (!raw_body.is_empty() && disp_body.is_empty())
        {
            restore.insert(line);
        }
    }
    for &del in deletions {
        for &add in additions {
            if strip_first_char(&ctx.raw_lines[del]) != strip_first_char(&ctx.raw_lines[add])
                && strip_first_char(&ctx.lines[del].text) == strip_first_char(&ctx.lines[add].text)
            {
                restore.insert(del);
                restore.insert(add);
            }
        }
    }
    for line in restore {
        let raw = ctx.raw_lines[line].clone();
        ctx.lines[line].text = raw.clone();
        ctx.lines[line].rendered_source_hidden = false;
        let shown = source_fallbacks
            .get(&line)
            .and_then(|src| complete_file_line(&ctx.lines[line], &raw, &src.spans));
        if let Some(s) = shown {
            ctx.lines[line] = s;
        } else {
            let body = strip_first_char(&raw);
            let body_spans = if body.is_empty() {
                Vec::new()
            } else {
                vec![Span::simple(0, body, TokenClass::Plain)]
            };
            ctx.lines[line].spans = shift_spans(marker_span(&raw), &body_spans);
        }
    }
}

fn marker_span(line_text: &str) -> Span {
    let marker = first_char_str(line_text);
    let cls = match marker {
        "+" => TokenClass::DiffAdd,
        "-" => TokenClass::DiffDel,
        _ => TokenClass::Whitespace,
    };
    Span::simple(0, marker, cls)
}

fn shift_spans(marker: Span, spans: &[Span]) -> Vec<Span> {
    let mut out = Vec::with_capacity(1 + spans.len());
    out.push(marker);
    for s in spans {
        let mut shifted = s.clone();
        shifted.col += 1;
        out.push(shifted);
    }
    out
}

fn shift_fragment_spans(line_text: &str, spans: &[Span], omits_utf8_bom: bool) -> Vec<Span> {
    if !omits_utf8_bom {
        return shift_spans(marker_span(line_text), spans);
    }
    let mut with_bom = Vec::with_capacity(1 + spans.len());
    with_bom.push(Span::simple(0, "\u{FEFF}", TokenClass::Whitespace));
    for s in spans {
        let mut shifted = s.clone();
        shifted.col += 1;
        with_bom.push(shifted);
    }
    shift_spans(marker_span(line_text), &with_bom)
}

fn spans_end(line_text: &str, spans: &[Span], start: usize) -> Option<usize> {
    if start > line_text.len() {
        return None;
    }
    let mut at = start;
    for span in spans {
        if !line_text[at..].starts_with(&span.text) {
            return None;
        }
        at += span.text.len();
    }
    if at == line_text.len() || (at + 1 == line_text.len() && line_text.ends_with('\r')) {
        Some(at)
    } else {
        None
    }
}

pub(crate) fn complete_file_line(base: &Line, line_text: &str, spans: &[Span]) -> Option<Line> {
    if line_text.is_empty() {
        return None;
    }
    let marker_bytes = first_char_str(line_text).len();
    let bom_bytes = '\u{FEFF}'.len_utf8();
    let restores_utf8_bom = line_text[marker_bytes..].starts_with('\u{FEFF}')
        && spans_end(line_text, spans, marker_bytes + bom_bytes).is_some();
    let start = if restores_utf8_bom {
        marker_bytes + bom_bytes
    } else {
        marker_bytes
    };
    let end = spans_end(line_text, spans, start)?;
    let mut shifted = shift_fragment_spans(line_text, spans, restores_utf8_bom);
    if end < line_text.len() {
        shifted.push(Span::simple(
            cp_len(&line_text[marker_bytes..end]) + 1,
            &line_text[end..],
            TokenClass::Whitespace,
        ));
    }
    Some(Line {
        text: line_text.to_owned(),
        spans: shifted,
        bg: base.bg,
        rendered_source_hidden: base.rendered_source_hidden,
        ..Line::default()
    })
}

struct FragmentRenderSpec<'a> {
    language: &'a dyn Language,
    file_name: Option<&'a str>,
    view_mode: ViewMode,
    mid_file: bool,
    complete_file: bool,
}

fn apply_fragment_spans(
    fragment: &[FragmentLine],
    lines: &mut [Line],
    raw_lines: &[String],
    spec: FragmentRenderSpec<'_>,
) -> Option<Document> {
    let FragmentRenderSpec {
        language,
        file_name,
        view_mode,
        mid_file,
        complete_file,
    } = spec;
    if fragment.is_empty() {
        return None;
    }
    let text = fragment
        .iter()
        .map(|f| f.code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let parsed = language.parse_document(&text, file_name, mid_file);
    let source_lines = if language.render_line_topology() == RenderLineTopology::Independent {
        language.highlight_lines(&text, file_name, mid_file)
    } else {
        parsed.lines.clone()
    };
    let should_render = view_mode == ViewMode::Rendered
        && can_render_diff_lines(language)
        && (!language.render_needs_complete_file() || complete_file || !mid_file);
    let displayed = if should_render {
        rendered_lines_for(language, &text, file_name, None)
            .ok()
            .flatten()
            .unwrap_or(source_lines)
    } else {
        source_lines
    };

    for (i, frag) in fragment.iter().enumerate() {
        if !frag.render {
            continue;
        }
        let diff_line = frag.diff_line;
        let decoded_bom = if frag.omits_utf8_bom { "\u{FEFF}" } else { "" };
        let disp_line = displayed.get(i);
        let line_text = if should_render {
            format!(
                "{}{}{}",
                first_char_str(&raw_lines[diff_line]),
                decoded_bom,
                disp_line.map_or("", |l| l.text.as_str())
            )
        } else {
            raw_lines[diff_line].clone()
        };
        lines[diff_line].text = line_text.clone();
        if should_render && disp_line.is_some_and(|l| l.rendered_source_hidden) {
            lines[diff_line].rendered_source_hidden = true;
        }
        lines[diff_line].spans = shift_fragment_spans(
            &line_text,
            disp_line.map_or(&[], |l| l.spans.as_slice()),
            frag.omits_utf8_bom,
        );
    }
    Some(parsed)
}

fn merged_mappings(
    section_mappings: &[FileMapping],
) -> (Vec<String>, HashMap<String, FileMapping>) {
    let mut order = Vec::new();
    let mut mappings: HashMap<String, FileMapping> = HashMap::new();
    for sm in section_mappings {
        if !mappings.contains_key(&sm.abs_path) {
            order.push(sm.abs_path.clone());
            mappings.insert(
                sm.abs_path.clone(),
                FileMapping {
                    abs_path: sm.abs_path.clone(),
                    language: Arc::clone(&sm.language),
                    file_text: sm.file_text.clone(),
                    has_utf8_bom: sm.has_utf8_bom,
                    file_line_starts: sm.file_line_starts.clone(),
                    new_to_diff: HashMap::new(),
                },
            );
        }
        let target = mappings.get_mut(&sm.abs_path).expect("inserted mapping");
        for (&file_line, &diff_line) in &sm.new_to_diff {
            target.new_to_diff.entry(file_line).or_insert(diff_line);
        }
    }
    (order, mappings)
}

fn build_maps(
    diff_line_starts: &[usize],
    raw_lines: &[String],
    ordered_paths: &[String],
    mappings: &HashMap<String, FileMapping>,
) -> DiffMaps {
    let mut by_diff_line = HashMap::new();
    let mut root_files = Vec::with_capacity(ordered_paths.len());
    for path in ordered_paths {
        let m = &mappings[path];
        root_files.push((m.abs_path.clone(), Arc::clone(&m.language)));
        for (&new_line, &diff_line) in &m.new_to_diff {
            by_diff_line.insert(diff_line, (m.abs_path.clone(), new_line));
        }
    }
    DiffMaps {
        root_files,
        mappings: mappings.clone(),
        by_diff_line,
        diff_line_starts: diff_line_starts.to_vec(),
        raw_lines: raw_lines.to_vec(),
    }
}

fn build_edit(
    source_text: &str,
    raw_lines: &[String],
    ordered_paths: &[String],
    mappings: &HashMap<String, FileMapping>,
    hunks: Vec<DiffHunkInfo>,
    old_file_lines: Arc<dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync>,
    languages: Vec<DiffFileLanguages>,
) -> DiffEdit {
    let mut lines = HashMap::new();
    let mut file_text = HashMap::new();
    let mut file_boms = HashMap::new();
    for path in ordered_paths {
        let m = &mappings[path];
        file_text.insert(m.abs_path.clone(), m.file_text.clone());
        if let Some(has_bom) = m.has_utf8_bom {
            file_boms.insert(m.abs_path.clone(), has_bom);
        }
        for (&new_line, &diff_line) in &m.new_to_diff {
            let marker_len = if raw_lines.get(diff_line).is_none_or(String::is_empty) {
                0
            } else {
                1
            };
            lines.insert(
                diff_line,
                DiffLineTarget {
                    abs_path: m.abs_path.clone(),
                    new_line,
                    marker_len,
                },
            );
        }
    }
    DiffEdit {
        source_text: Some(source_text.to_owned()),
        lines,
        file_text,
        file_boms,
        old_file_lines,
        languages,
        hunks,
    }
}

fn line_end_offset(line_starts: &[usize], text: &str, line: usize) -> usize {
    if line + 1 < line_starts.len() {
        line_starts[line + 1] - 1
    } else {
        text.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse_diff;
    use std::sync::atomic::AtomicU64;

    fn temp_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("hixide-diffdoc-{label}-{pid}-{n}"));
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

    #[test]
    fn read_git_blobs_batches_within_512_bytes_and_discards_partial_results_on_failure() {
        let objects: Vec<String> = (1..=13)
            .map(|i| format!("{i:040x}"))
            .collect();

        let mut requests = Vec::new();
        let mut bom_states = HashMap::new();
        let blobs = read_git_blobs_with_runner(
            Path::new("/repo"),
            &objects,
            |_root, input| {
                requests.push(input.to_owned());
                let mut out = Vec::new();
                for obj in input.trim_end().split('\n') {
                    let body = format!("\u{FEFF}content for {obj}");
                    let header = format!("{obj} blob {}\n", body.len());
                    out.extend_from_slice(header.as_bytes());
                    out.extend_from_slice(body.as_bytes());
                    out.push(b'\n');
                }
                Ok(GitBatchOutput {
                    status: Some(0),
                    stdout: Some(out),
                })
            },
            &mut bom_states,
        );

        assert!(requests.len() > 1);
        assert!(requests.iter().all(|req| req.len() <= 512));
        assert_eq!(blobs.len(), objects.len());
        for obj in &objects {
            assert_eq!(
                blobs.get(obj).map(String::as_str),
                Some(format!("content for {obj}").as_str())
            );
            assert_eq!(bom_states.get(obj), Some(&true));
        }

        // Failure on the second batch leaves both blobs and BOM states untouched.
        let mut attempt = 0;
        let mut failed_boms = HashMap::new();
        let empty = read_git_blobs_with_runner(
            Path::new("/repo"),
            &objects,
            |_root, input| {
                attempt += 1;
                if attempt == 2 {
                    return Ok(GitBatchOutput {
                        status: Some(1),
                        stdout: Some(Vec::new()),
                    });
                }
                let mut out = Vec::new();
                for obj in input.trim_end().split('\n') {
                    let body = "\u{FEFF}one";
                    out.extend_from_slice(format!("{obj} blob {}\n{body}\n", body.len()).as_bytes());
                }
                Ok(GitBatchOutput {
                    status: Some(0),
                    stdout: Some(out),
                })
            },
            &mut failed_boms,
        );
        assert_eq!(attempt, 2);
        assert!(empty.is_empty());
        assert!(failed_boms.is_empty());
    }

    #[test]
    fn real_workspace_blocks_escaping_symlinks_tracks_bom_and_reads_gitattributes_and_blobs() {
        let root = TempGuard(temp_dir("ws"));
        let outside = TempGuard(temp_dir("outside"));
        fs::write(outside.0.join("secret.txt"), "top secret\n").expect("write secret");

        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root.0)
            .status()
            .expect("git init");
        assert!(status.success());

        fs::write(root.0.join(".gitattributes"), "scripts/check-* test\nnot-a-test.test.rs -test\n")
            .expect("write gitattributes");
        fs::create_dir(root.0.join("scripts")).expect("mkdir scripts");
        fs::write(root.0.join("scripts/check-one"), "ok\n").expect("write check-one");
        fs::write(root.0.join("bom.txt"), "\u{FEFF}hello\nworld\n").expect("write bom");
        std::os::unix::fs::symlink(outside.0.join("secret.txt"), root.0.join("leak.txt"))
            .expect("symlink outside");

        let blob_out = Command::new("git")
            .args(["hash-object", "-w", "bom.txt"])
            .current_dir(&root.0)
            .output()
            .expect("hash-object");
        assert!(blob_out.status.success());
        let blob_sha = String::from_utf8_lossy(&blob_out.stdout).trim().to_owned();

        let ws = real_workspace(&root.0);
        assert!(ws.resolve("leak.txt").is_none(), "symlink escaping workspace must be rejected");
        assert!(ws.resolve("../secret.txt").is_none(), "parent traversal must be rejected");

        let resolved_bom = ws.resolve("bom.txt").expect("resolve bom.txt");
        assert_eq!(ws.read(&resolved_bom).as_deref(), Some("hello\nworld\n"));
        assert_eq!(ws.has_utf8_bom(&resolved_bom), Some(true));

        ws.write(&resolved_bom, "updated\n").expect("write bom.txt");
        let raw_bytes = fs::read(&resolved_bom).expect("read raw bom.txt");
        assert!(raw_bytes.starts_with(&crate::decoder::UTF8_BOM));
        assert_eq!(&raw_bytes[3..], b"updated\n");

        assert_eq!(ws.read_blob(&blob_sha).as_deref(), Some("hello\nworld\n"));
        assert_eq!(ws.blob_has_utf8_bom(&blob_sha), Some(true));

        let attrs = ws
            .declared_tests(&[
                "scripts/check-one".to_owned(),
                "not-a-test.test.rs".to_owned(),
                "bom.txt".to_owned(),
            ])
            .expect("declared_tests");
        assert_eq!(attrs.get("scripts/check-one"), Some(&true));
        assert_eq!(attrs.get("not-a-test.test.rs"), Some(&false));
        assert!(!attrs.contains_key("bom.txt"));
    }

    #[test]
    fn skips_workspace_reads_for_pure_renames_and_maps_offsets_including_bom() {
        let diff = "\
diff --git a/old.txt b/moved.txt
similarity index 100%
rename from old.txt
rename to moved.txt
diff --git a/edited.txt b/edited.txt
index 1111111..2222222 100644
--- a/edited.txt
+++ b/edited.txt
@@ -1,2 +1,2 @@
 \u{FEFF}first
-old second
+new second
";
        struct MockWs {
            reads: Mutex<Vec<String>>,
        }
        impl DiffWorkspace for MockWs {
            fn resolve(&self, path: &str) -> Option<String> {
                Some(format!("/ws/{path}"))
            }
            fn read(&self, abs_path: &str) -> Option<String> {
                self.reads.lock().unwrap().push(abs_path.to_owned());
                if abs_path == "/ws/edited.txt" {
                    Some("first\nnew second\n".to_owned())
                } else {
                    Some("moved\n".to_owned())
                }
            }
            fn has_utf8_bom(&self, abs_path: &str) -> Option<bool> {
                Some(abs_path == "/ws/edited.txt")
            }
        }

        let ws = MockWs {
            reads: Mutex::new(Vec::new()),
        };
        let model = parse_diff(diff).expect("parse diff");
        let built = build_diff_document(diff, &model, &ws);

        assert_eq!(*ws.reads.lock().unwrap(), vec!["/ws/edited.txt".to_owned()]);
        assert!(built.edit.hunks[0].verified);
        assert_eq!(built.maps.root_files(), vec!["/ws/edited.txt".to_owned()]);
        assert_eq!(built.doc.structure.len(), 2);
        assert_eq!(built.doc.structure[1].children[0].kind, StructureKind::Hunk);

        // Verify bidirectional offset mapping on BOM-prefixed line 0 and line 1.
        let diff_off_0 = built
            .maps
            .from_file("/ws/edited.txt", 2)
            .expect("from_file line 0");
        assert_eq!(&diff[diff_off_0..diff_off_0 + 3], "rst");
        let loc_0 = built.maps.to_file(diff_off_0).expect("to_file line 0");
        assert_eq!(loc_0.path, "/ws/edited.txt");
        assert_eq!(loc_0.offset, 2);

        let line1_file_off = "first\n".len() + 4;
        let diff_off_1 = built
            .maps
            .from_file("/ws/edited.txt", line1_file_off)
            .expect("from_file line 1");
        assert_eq!(&diff[diff_off_1..diff_off_1 + 6], "second");
        assert_eq!(
            built.maps.to_file(diff_off_1).expect("to_file line 1").offset,
            line1_file_off
        );
    }

    #[test]
    fn background_parser_settles_deferred_pending_parses_across_threads() {
        let file_text = "alpha\nbeta\ngamma\ndelta\n";
        let diff = "\
diff --git a/big.txt b/big.txt
--- a/big.txt
+++ b/big.txt
@@ -1,4 +1,4 @@
 alpha
-old beta
+beta
 gamma
 delta
";
        struct SimpleWs(&'static str);
        impl DiffWorkspace for SimpleWs {
            fn resolve(&self, _path: &str) -> Option<String> {
                Some("/ws/big.txt".to_owned())
            }
            fn read(&self, _abs_path: &str) -> Option<String> {
                Some(self.0.to_owned())
            }
        }

        let ws = SimpleWs(file_text);
        let model = parse_diff(diff).expect("parse diff");
        let cache = WorkspaceCache::new();
        // Zero budget defers both the new-side document parse and old-side reconstructed highlight.
        let pending = PendingParses::new(0);

        let first = build_diff_document_with_options(
            diff,
            &model,
            &ws,
            Some(&cache),
            ViewMode::Source,
            None,
            Some(&pending),
        )
        .expect("initial build");
        assert_eq!(first.doc.lines.len(), diff.split('\n').count());

        let jobs = pending.take();
        assert_eq!(jobs.len(), 2);
        assert_eq!(pending.finished(), 0);

        let bg = start_background_parse(jobs, None);
        let mut settled = 0;
        while bg.recv_and_settle() {
            settled += 1;
        }
        assert_eq!(settled, 2);
        assert_eq!(pending.finished(), 2);

        let second = build_diff_document_with_options(
            diff,
            &model,
            &ws,
            Some(&cache),
            ViewMode::Source,
            None,
            Some(&pending),
        )
        .expect("recolored build");
        assert!(cache.waited_on().is_empty());
        assert_eq!(second.doc.text, diff);
    }
}
