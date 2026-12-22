use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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
use crate::lines::{CodePointColumns, LineSlice, compute_line_starts, line_index_of, slice_line};
use crate::model::{
    Definition, Document, Line, LineBg, Span, StructureKind, StructureNode, TokenClass, ViewMode,
    flatten_structure,
};

/// Source character budget parsed synchronously during the initial diff build before
/// remaining whole-file parses are deferred to background worker threads.
pub const IN_PLACE_PARSE_BUDGET: usize = 128 * 1024;

#[derive(Clone)]
struct DeferredSectionPlan {
    text_lines: TextLines,
    model: Arc<DiffModel>,
    languages: Arc<Vec<DiffFileLanguages>>,
    cache: WorkspaceCache,
    view_mode: ViewMode,
    pending_files: Vec<usize>,
}

struct PendingParsesInner {
    budget: usize,
    taken: bool,
    in_budget_keys: HashSet<String>,
    deferred_keys: HashSet<String>,
    shared_model: Option<Arc<DiffModel>>,
    shared_ws: Option<Arc<dyn DiffWorkspace>>,
    deferred_plan: Option<DeferredSectionPlan>,
}

/// Tracks startup parse budget, deferred parse keys, unfinished file indices, and the deferred
/// section highlighting plan recorded during the initial diff build.
#[derive(Clone)]
pub struct PendingParses {
    inner: Arc<Mutex<PendingParsesInner>>,
    settled: Arc<AtomicBool>,
    unfinished_files: Arc<Mutex<HashSet<usize>>>,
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
                in_budget_keys: HashSet::new(),
                deferred_keys: HashSet::new(),
                shared_model: None,
                shared_ws: None,
                deferred_plan: None,
            })),
            settled: Arc::new(AtomicBool::new(false)),
            unfinished_files: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn set_shared_model(&self, model: Arc<DiffModel>) {
        self.inner.lock().expect("pending parses mutex").shared_model = Some(model);
    }

    pub fn shared_model(&self) -> Option<Arc<DiffModel>> {
        self.inner
            .lock()
            .expect("pending parses mutex")
            .shared_model
            .clone()
    }

    pub fn set_workspace(&self, ws: Arc<dyn DiffWorkspace>) {
        self.inner.lock().expect("pending parses mutex").shared_ws = Some(ws);
    }

    pub fn is_taken(&self) -> bool {
        self.inner.lock().expect("pending parses mutex").taken
    }

    pub fn is_settled(&self) -> bool {
        self.settled.load(Ordering::Acquire)
    }

    pub fn is_file_unfinished(&self, file_index: usize) -> bool {
        self.unfinished_files
            .lock()
            .expect("unfinished files mutex")
            .contains(&file_index)
    }

    pub(crate) fn clear_unfinished_files(&self) {
        self.unfinished_files
            .lock()
            .expect("unfinished files mutex")
            .clear();
    }

    pub fn settle(&self) {
        self.settled.store(true, Ordering::Release);
        let mut inner = self.inner.lock().expect("pending parses mutex");
        inner.taken = true;
        inner.in_budget_keys.clear();
        inner.deferred_keys.clear();
        inner.deferred_plan = None;
    }

    pub fn exhaust_budget(&self) {
        self.inner.lock().expect("pending parses mutex").budget = 0;
    }

    /// Extract the viewport-prioritized [`DeferredSectionHighlighter`] recorded during the initial
    /// diff build.
    pub fn take_section_highlighter(
        &self,
        ws: Arc<dyn DiffWorkspace>,
    ) -> Option<Arc<DeferredSectionHighlighter>> {
        let plan = {
            let mut inner = self.inner.lock().expect("pending parses mutex");
            let Some(plan) = inner.deferred_plan.take() else {
                if !inner.taken {
                    self.settled.store(true, Ordering::Release);
                    inner.taken = true;
                    inner.in_budget_keys.clear();
                    inner.deferred_keys.clear();
                    drop(inner);
                    self.clear_unfinished_files();
                }
                return None;
            };
            if plan.pending_files.is_empty() {
                self.settled.store(true, Ordering::Release);
                inner.taken = true;
                inner.in_budget_keys.clear();
                inner.deferred_keys.clear();
                drop(inner);
                self.clear_unfinished_files();
                return None;
            }
            inner.taken = true;
            plan
        };
        Some(Arc::new(DeferredSectionHighlighter::from_plan_with_state(
            plan,
            ws,
            Arc::clone(&self.settled),
            Some(Arc::clone(&self.unfinished_files)),
        )))
    }

    /// Extract the [`DeferredSectionHighlighter`] when a workspace was pre-bound via
    /// [`PendingParses::set_workspace`].
    pub fn take_bound_section_highlighter(&self) -> Option<Arc<DeferredSectionHighlighter>> {
        let ws = self
            .inner
            .lock()
            .expect("pending parses mutex")
            .shared_ws
            .clone()?;
        self.take_section_highlighter(ws)
    }

    fn record_deferred_plan(&self, plan: DeferredSectionPlan) {
        let mut inner = self.inner.lock().expect("pending parses mutex");
        if !inner.taken {
            *self
                .unfinished_files
                .lock()
                .expect("unfinished files mutex") = plan.pending_files.iter().copied().collect();
            inner.deferred_plan = (!plan.pending_files.is_empty()).then_some(plan);
        }
    }

    fn allow_parse(&self, key: &str, text: &str) -> bool {
        if self.settled.load(Ordering::Acquire) {
            return true;
        }
        let mut inner = self.inner.lock().expect("pending parses mutex");
        if inner.taken {
            return inner.in_budget_keys.contains(key);
        }
        if inner.deferred_keys.contains(key) {
            return false;
        }
        if !inner.in_budget_keys.contains(key) {
            let char_len = if inner.budget == 0 {
                usize::MAX
            } else {
                text.chars().count()
            };
            if char_len <= inner.budget {
                inner.budget -= char_len;
                inner.in_budget_keys.insert(key.to_owned());
            } else {
                inner.deferred_keys.insert(key.to_owned());
                return false;
            }
        }
        true
    }

    pub fn document_arc(
        &self,
        key: &str,
        language: &Arc<dyn Language>,
        text: &Arc<str>,
        file_name: Option<&str>,
    ) -> Option<Document> {
        self.allow_parse(key, text)
            .then(|| language.parse_document(text, file_name, false))
    }

    pub fn lines_arc(
        &self,
        key: &str,
        language: &Arc<dyn Language>,
        text: &Arc<str>,
        file_name: Option<&str>,
    ) -> Option<Vec<Line>> {
        self.allow_parse(key, text)
            .then(|| language.highlight_lines(text, file_name, false))
    }

    pub fn waiting(&self, key: &str) -> bool {
        !self.settled.load(Ordering::Acquire)
            && self
                .inner
                .lock()
                .expect("pending parses mutex")
                .deferred_keys
                .contains(key)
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

    fn read_blobs(&self, _objects: &[String]) -> Option<HashMap<String, Arc<str>>> {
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

    fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, Arc<str>>> {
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

    fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, Arc<str>>> {
        (**self).read_blobs(objects)
    }

    fn declared_tests(&self, paths: &[String]) -> Option<HashMap<String, bool>> {
        (**self).declared_tests(paths)
    }
}

const MAX_GIT_BATCH_REQUEST_BYTES: usize = 256 * 1024;
const MAX_CACHED_SECTION_FILES: usize = 512;
const MAX_BLOB_CACHE_ENTRIES: usize = 256;
const MAX_EAGER_FLAT_STRUCTURE_FILES: usize = 256;
const MAX_IN_FLIGHT_SECTIONS: usize = 64;
const SECTION_BLOB_PREFETCH_WINDOW: usize = 32;
const SECTION_WORKER_MAX_CLAIM_FILES: usize = 4;
const SECTION_WORKER_MAX_CLAIM_BYTES: usize = 16 * 1024;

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
    let stdin = child.stdin.take();
    let input_bytes = input.as_bytes();
    let (output, write_res) = thread::scope(|scope| {
        let writer = scope.spawn(move || -> Result<(), std::io::Error> {
            if let Some(mut s) = stdin {
                s.write_all(input_bytes)?;
            }
            Ok(())
        });
        let res = child.wait_with_output();
        let wres = writer.join().unwrap_or_else(|_| {
            Err(std::io::Error::other("git cat-file stdin writer panicked"))
        });
        (res, wres)
    });
    let output = output.map_err(|e| e.to_string())?;
    if output.status.success() {
        write_res.map_err(|e| e.to_string())?;
    }
    Ok(GitBatchOutput {
        status: output.status.code(),
        stdout: Some(output.stdout),
    })
}

fn read_test_attributes(repo_root: &Path, paths: &[String]) -> Vec<Option<bool>> {
    if paths.is_empty() {
        return Vec::new();
    }
    let mut payload = Vec::with_capacity(paths.iter().map(|p| p.len() + 1).sum());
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

fn is_clean_relative_repo_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\0') || path.contains("//") || path.ends_with('/') {
        return false;
    }
    let p = Path::new(path);
    if p.is_absolute() {
        return false;
    }
    let mut saw_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(seg) if seg != ".git" => saw_normal = true,
            _ => return false,
        }
    }
    saw_normal
}

#[derive(Default)]
struct RealWorkspaceState {
    blob_cache: HashMap<String, Option<Arc<str>>>,
    blob_bom_cache: HashMap<String, bool>,
    encoders: HashMap<String, (DecoderId, bool)>,
    file_bom_cache: HashMap<String, bool>,
    declared_tests_cache: HashMap<String, Option<bool>>,
}

struct RealWorkspaceInner {
    repo_root: Option<PathBuf>,
    cwd_at_repo_root: bool,
    bases: Vec<PathBuf>,
    real_bases: Vec<PathBuf>,
    state: Mutex<RealWorkspaceState>,
    blob_io_lock: Mutex<()>,
    declared_tests_io_lock: Mutex<()>,
}

impl RealWorkspaceInner {
    fn check_bounded(&self, abs: &Path) -> Option<fs::Metadata> {
        let raw = abs.as_os_str().as_encoded_bytes();
        if raw.contains(&0) || has_git_component(abs) {
            return None;
        }
        if !self.bases.iter().any(|base| within(abs, base)) {
            return None;
        }
        let meta = fs::symlink_metadata(abs).ok()?;
        let real = fs::canonicalize(abs).ok()?;
        let ok =
            !has_git_component(&real) && self.real_bases.iter().any(|base| within(&real, base));
        ok.then_some(meta)
    }

    fn bounded(&self, abs: &Path) -> bool {
        self.check_bounded(abs).is_some()
    }

    fn bounded_regular_file(&self, abs: &Path) -> bool {
        let Some(meta) = self.check_bounded(abs) else {
            return false;
        };
        if meta.file_type().is_symlink() {
            fs::metadata(abs).is_ok_and(|m| m.is_file())
        } else {
            meta.is_file()
        }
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
    let cwd_at_repo_root = repo_root.as_ref() == Some(&cwd_path);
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
            cwd_at_repo_root,
            bases,
            real_bases,
            state: Mutex::new(RealWorkspaceState::default()),
            blob_io_lock: Mutex::new(()),
            declared_tests_io_lock: Mutex::new(()),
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
            if self.inner.bounded_regular_file(&abs) {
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
        self.read_blobs(&[object.to_owned()])?
            .get(object)
            .map(|s| (**s).to_owned())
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

    fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, Arc<str>>> {
        let mut seen = HashSet::new();
        let mut valid = Vec::new();
        for obj in objects {
            if valid_git_object(obj) && seen.insert(obj.clone()) {
                valid.push(obj.clone());
            }
        }
        let mut found = HashMap::new();
        let has_missing = {
            let state = self.inner.state.lock().expect("workspace state mutex");
            let mut has_missing = false;
            for obj in &valid {
                match state.blob_cache.get(obj) {
                    Some(Some(text)) => {
                        found.insert(obj.clone(), Arc::clone(text));
                    }
                    Some(None) => {}
                    None => has_missing = true,
                }
            }
            has_missing
        };
        if has_missing {
            let _io_guard = self
                .inner
                .blob_io_lock
                .lock()
                .expect("workspace blob io mutex");
            let missing: Vec<String> = {
                let state = self.inner.state.lock().expect("workspace state mutex");
                let mut missing = Vec::new();
                for obj in &valid {
                    if found.contains_key(obj) {
                        continue;
                    }
                    match state.blob_cache.get(obj) {
                        Some(Some(text)) => {
                            found.insert(obj.clone(), Arc::clone(text));
                        }
                        Some(None) => {}
                        None => missing.push(obj.clone()),
                    }
                }
                missing
            };
            if !missing.is_empty() {
                let mut loaded_bom = HashMap::new();
                let mut loaded = match self.inner.repo_root.as_ref() {
                    None => HashMap::new(),
                    Some(root) => read_git_blobs_with_runner(
                        root,
                        &missing,
                        spawn_git_cat_file_batch,
                        &mut loaded_bom,
                    ),
                };
                let mut state = self.inner.state.lock().expect("workspace state mutex");
                let new_count = missing
                    .iter()
                    .filter(|obj| !state.blob_cache.contains_key(*obj))
                    .count();
                if state.blob_cache.len() + new_count > MAX_BLOB_CACHE_ENTRIES {
                    state.blob_cache.clear();
                }
                for obj in missing {
                    let entry: Option<Arc<str>> = loaded.remove(&obj).map(Arc::from);
                    if let Some(&has_bom) = loaded_bom.get(&obj) {
                        state.blob_bom_cache.insert(obj.clone(), has_bom);
                    }
                    if state.blob_cache.len() < MAX_BLOB_CACHE_ENTRIES {
                        state.blob_cache.insert(obj.clone(), entry.clone());
                    }
                    if let Some(text) = entry {
                        found.insert(obj, text);
                    }
                }
            }
        }
        Some(found)
    }

    fn declared_tests(&self, paths: &[String]) -> Option<HashMap<String, bool>> {
        let Some(ref repo_root) = self.inner.repo_root else {
            return Some(HashMap::new());
        };
        let has_uncached = {
            let state = self.inner.state.lock().expect("workspace state mutex");
            paths
                .iter()
                .any(|path| !state.declared_tests_cache.contains_key(path))
        };
        if has_uncached {
            let _io_guard = self
                .inner
                .declared_tests_io_lock
                .lock()
                .expect("declared tests io mutex");
            let candidates: Vec<String> = {
                let state = self.inner.state.lock().expect("workspace state mutex");
                let mut seen = HashSet::new();
                paths
                    .iter()
                    .filter(|path| {
                        seen.insert(path.as_str())
                            && !state.declared_tests_cache.contains_key(*path)
                    })
                    .cloned()
                    .collect()
            };
            if !candidates.is_empty() {
                let mut unmapped = Vec::new();
                let mut unread = Vec::with_capacity(candidates.len());
                let mut repo_paths = Vec::with_capacity(candidates.len());
                for path in candidates {
                    if self.inner.cwd_at_repo_root && is_clean_relative_repo_path(&path) {
                        repo_paths.push(path.clone());
                        unread.push(path);
                        continue;
                    }
                    let abs_opt = self
                        .resolve(&path)
                        .map(PathBuf::from)
                        .or_else(|| {
                            (!Path::new(&path).is_absolute())
                                .then(|| lexical_normalize(&repo_root.join(&path)))
                        });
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
                            unread.push(path);
                            repo_paths.push(rel_str);
                            continue;
                        }
                    }
                    unmapped.push(path);
                }
                let results = if repo_paths.is_empty() {
                    Vec::new()
                } else {
                    read_test_attributes(repo_root, &repo_paths)
                };
                let mut state = self.inner.state.lock().expect("workspace state mutex");
                for path in unmapped {
                    state.declared_tests_cache.insert(path, None);
                }
                for (path, is_test) in unread.into_iter().zip(results) {
                    state.declared_tests_cache.insert(path, is_test);
                }
            }
        }
        let state = self.inner.state.lock().expect("workspace state mutex");
        let mut declared = HashMap::new();
        for path in paths {
            if let Some(Some(is_test)) = state.declared_tests_cache.get(path) {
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

/// Captured workspace state and verified hunk metadata driving in-place diff editing.
#[derive(Clone)]
pub struct DiffEdit {
    pub source_text: Option<Arc<str>>,
    pub line_starts: Option<Arc<Vec<usize>>>,
    pub model: Option<Arc<DiffModel>>,
    pub has_verified_lines: bool,
    pub file_text: HashMap<String, Arc<str>>,
    pub file_boms: HashMap<String, bool>,
    old_file_lines: Arc<dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync>,
    pub languages: Vec<DiffFileLanguages>,
    pub hunks: Vec<DiffHunkInfo>,
}

impl DiffEdit {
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
    file_text: Arc<str>,
    has_utf8_bom: Option<bool>,
    file_line_starts: Arc<Vec<usize>>,
    new_to_diff: HashMap<usize, usize>,
}

/// Bidirectional UTF-8 byte offset map between verified diff lines and workspace files.
#[derive(Clone)]
pub struct DiffMaps {
    root_files: Vec<(String, Arc<dyn Language>)>,
    mappings: HashMap<String, FileMapping>,
    by_diff_line: HashMap<usize, (Arc<str>, usize)>,
    text_lines: TextLines,
}

impl DiffMaps {
    pub fn root_files_with_languages(&self) -> &[(String, Arc<dyn Language>)] {
        &self.root_files
    }

    pub fn to_file(&self, diff_offset: usize) -> Option<FileLocation> {
        let d = line_index_of(&self.text_lines.line_starts, diff_offset);
        let (path, new_line) = self.by_diff_line.get(&d)?;
        let m = self.mappings.get(path.as_ref())?;
        let col_bytes = diff_offset.saturating_sub(self.text_lines.line_starts[d]);
        let raw = self.text_lines.raw_line(d);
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
        let raw = self.text_lines.raw_line(diff_line);
        let marker_bytes = raw.chars().next().map_or(0, char::len_utf8);
        let bom_bytes = if n == 0 && raw[marker_bytes..].starts_with('\u{FEFF}') {
            '\u{FEFF}'.len_utf8()
        } else {
            0
        };
        Some(self.text_lines.line_starts[diff_line] + marker_bytes + bom_bytes + col_bytes)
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

/// Indexed diff text with $O(1)$ line slicing and lazy byte/code-point column tables.
#[derive(Clone)]
pub struct TextLines {
    pub text: Arc<str>,
    pub line_starts: Arc<Vec<usize>>,
    columns: Arc<OnceLock<Arc<CodePointColumns>>>,
}

impl TextLines {
    pub fn from_arc(text: Arc<str>) -> Self {
        let line_starts = Arc::new(compute_line_starts(&text));
        Self {
            text,
            line_starts,
            columns: Arc::new(OnceLock::new()),
        }
    }

    pub fn new(text: &str) -> Self {
        Self::from_arc(Arc::from(text))
    }

    pub fn columns(&self) -> &Arc<CodePointColumns> {
        self.columns.get_or_init(|| {
            Arc::new(CodePointColumns::new(&self.text, (*self.line_starts).clone()))
        })
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    pub fn raw_line(&self, idx: usize) -> &str {
        self.as_slice().line(idx)
    }

    pub fn raw_line_opt(&self, idx: usize) -> Option<&str> {
        self.as_slice().get(idx)
    }

    fn as_slice(&self) -> LineSlice<'_> {
        LineSlice::new(&self.text, &self.line_starts)
    }
}

/// Cached workspace file text and UTF-8 BOM flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFile {
    pub file_text: Option<Arc<str>>,
    pub has_utf8_bom: Option<bool>,
}

#[derive(Clone)]
struct LoadedFile {
    file_text: Option<Arc<str>>,
    file_doc: Option<Document>,
    file_line_starts: Arc<Vec<usize>>,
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
    deferred_off_budget: bool,
}

#[derive(Clone)]
struct SectionCacheKey {
    old_lang: String,
    new_lang: String,
    mode_tag: &'static str,
    text: Arc<str>,
    start: usize,
    end: usize,
}

impl SectionCacheKey {
    fn section_str(&self) -> &str {
        &self.text[self.start..self.end]
    }
}

impl PartialEq for SectionCacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.old_lang == other.old_lang
            && self.new_lang == other.new_lang
            && self.mode_tag == other.mode_tag
            && self.section_str() == other.section_str()
    }
}

impl Eq for SectionCacheKey {}

impl std::hash::Hash for SectionCacheKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.old_lang.hash(state);
        self.new_lang.hash(state);
        self.mode_tag.hash(state);
        self.section_str().hash(state);
    }
}

#[derive(Clone)]
struct OriginCache {
    cache: WorkspaceCache,
    abs_paths: HashSet<String>,
}

#[derive(Default)]
struct WorkspaceCacheState {
    files: HashMap<String, WorkspaceFile>,
    sections: HashMap<ViewMode, HashMap<SectionCacheKey, BuiltSection>>,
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
            && existing.text.as_ref() == text
        {
            return existing.clone();
        }
        let built = TextLines::new(text);
        state.lines = Some(built.clone());
        built
    }

    pub fn lines_of_arc(&self, text: &Arc<str>) -> TextLines {
        let mut state = self.state.lock().expect("workspace cache mutex");
        if let Some(ref existing) = state.lines
            && (Arc::ptr_eq(&existing.text, text) || existing.text.as_ref() == text.as_ref())
        {
            return existing.clone();
        }
        let built = TextLines::from_arc(Arc::clone(text));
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
            if state.origin.is_some()
                || state.files.len() < MAX_CACHED_SECTION_FILES
                || state.files.contains_key(abs_path)
            {
                state.files.insert(abs_path.to_owned(), file.clone());
            }
            state.origin.clone()
        };
        if let Some(orig) = origin
            && !orig.abs_paths.contains(abs_path)
        {
            orig.cache.remember_file(abs_path, file.clone());
        }
        file
    }

    fn has_sections(&self) -> bool {
        let state = self.state.lock().expect("workspace cache mutex");
        state.sections.values().any(|m| !m.is_empty())
    }

    fn section(&self, key: &SectionCacheKey) -> Option<BuiltSection> {
        let state = self.state.lock().expect("workspace cache mutex");
        let mut waiting = None;
        for mode in [ViewMode::Source, ViewMode::Rendered] {
            if let Some(sections) = state.sections.get(&mode)
                && let Some(section) = sections.get(key)
            {
                if section.waiting_on.is_empty() && !section.deferred_off_budget {
                    return Some(section.clone());
                }
                if waiting.is_none() {
                    waiting = Some(section.clone());
                }
            }
        }
        waiting
    }

    fn sections_for_mode(&self, view_mode: ViewMode) -> HashMap<SectionCacheKey, BuiltSection> {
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

    fn remember_section(&self, view_mode: ViewMode, key: SectionCacheKey, section: BuiltSection) {
        let origin = {
            let mut state = self.state.lock().expect("workspace cache mutex");
            state
                .sections
                .entry(view_mode)
                .or_default()
                .insert(key.clone(), section.clone());
            state.origin.clone()
        };
        if let Some(orig) = origin
            && !section
                .abs_path
                .as_ref()
                .is_some_and(|p| orig.abs_paths.contains(p))
        {
            orig.cache.remember_section(view_mode, key, section);
        }
    }

    fn remember_build(
        &self,
        view_mode: ViewMode,
        sections: HashMap<SectionCacheKey, BuiltSection>,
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
        file_text: Arc::clone(&m.file_text),
        has_utf8_bom: m.has_utf8_bom,
        file_line_starts: Arc::clone(&m.file_line_starts),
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
        deferred_off_budget: section.deferred_off_budget,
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
    raw_lines: &LineSlice<'a>,
    hunk: &DiffHunk,
    line: usize,
    strip_transport: bool,
) -> &'a str {
    let mut text = raw_lines.get(line).map_or("", strip_first_char);
    if raw_lines
        .get(hunk.header_line)
        .is_some_and(|h| h.ends_with('\r'))
        && (strip_transport || is_no_newline_marker(raw_lines.get(line + 1)))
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
    raw_lines: &LineSlice<'_>,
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
    raw_lines: &LineSlice<'_>,
    model_lines: &[DiffLine],
) -> bool {
    for i in (hunk.header_line + 1)..=hunk.end_line {
        if !is_no_newline_marker(raw_lines.get(i)) {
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
    raw_lines: &LineSlice<'_>,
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
    raw_lines: &LineSlice<'_>,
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
    raw_lines: &LineSlice<'_>,
    model_lines: &[DiffLine],
    has_utf8_bom: Option<bool>,
) -> bool {
    if text.is_empty()
        && has_utf8_bom == Some(true)
        && file_side_has_utf8_bom(file, side, raw_lines, model_lines) != Some(true)
    {
        return false;
    }
    let file_starts = compute_line_starts(text);
    let total_lines = if text.is_empty() {
        usize::from(has_utf8_bom == Some(true))
    } else {
        file_starts.len() - usize::from(text.ends_with('\n'))
    };
    let line_at = |idx: usize| -> Option<&str> {
        if idx >= total_lines {
            return None;
        }
        if text.is_empty() {
            return Some("");
        }
        Some(file_line_text(Some(text), &file_starts, idx).unwrap_or(""))
    };
    for hunk in &file.hunks {
        for i in (hunk.header_line + 1)..=hunk.end_line {
            let Some(entry) = model_lines.get(i) else {
                continue;
            };
            if !belongs_to_side(Some(entry.kind), side) {
                continue;
            };
            let source_line = match side {
                Side::Old => entry.old_line,
                Side::New => entry.new_line,
            };
            let Some(sl) = source_line else {
                return false;
            };
            if !diff_body_matches(
                line_at(sl),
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
    raw_lines: &LineSlice<'_>,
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
    raw_lines: &LineSlice<'_>,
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

pub(crate) fn compute_old_file_lines(
    file: &DiffFile,
    old_language: &dyn Language,
    text: &str,
    line_starts: &[usize],
    model_lines: &[DiffLine],
    ws: &dyn DiffWorkspace,
    new_file: Option<(&str, Option<bool>)>,
) -> Option<Vec<Line>> {
    if file.hunks.is_empty() || old_language.read_only_reason().is_some() {
        return None;
    }
    let raw_lines = LineSlice::new(text, line_starts);
    let file_name = file.old_path.as_deref().or(file.new_path.as_deref());
    let inferred_old_bom = file_side_has_utf8_bom(file, Side::Old, &raw_lines, model_lines)
        .or_else(|| new_file.and_then(|(_, bom)| bom));
    if let Some(object) = shown_old_object(file)
        && let Some(blob_text) = old_blob_text(object, None, ws)
    {
        let bom = ws.blob_has_utf8_bom(object).or(inferred_old_bom);
        if file_matches_side(file, Side::Old, &blob_text, &raw_lines, model_lines, bom) {
            return Some(old_language.highlight_lines(&blob_text, file_name, false));
        }
    }
    let (new_text, new_bom) = new_file?;
    let reconstructed = reconstruct_old_file(file, new_text, &raw_lines, model_lines, new_bom)?;
    Some(old_language.highlight_lines(&reconstructed, file_name, false))
}

fn old_blob_text(
    object: &str,
    old_blobs: Option<&HashMap<String, Arc<str>>>,
    ws: &dyn DiffWorkspace,
) -> Option<Arc<str>> {
    if !valid_git_object(object) {
        return None;
    }
    match old_blobs {
        Some(map) => map.get(object).cloned(),
        None => ws
            .read_blobs(std::slice::from_ref(&object.to_owned()))
            .and_then(|mut m| m.remove(object))
            .or_else(|| ws.read_blob(object).map(Arc::from)),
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
    let needed_objects = old_objects(model, |file, _| {
        !filename_settles_language(file.old_path.as_deref().or(file.new_path.as_deref()))
    });
    let old_blobs = if needed_objects.is_empty() {
        None
    } else {
        ws.read_blobs(&needed_objects)
    };
    let mut lazy_line_starts: Option<Vec<usize>> = None;

    model
        .files
        .iter()
        .map(|file| {
            let first_lines = |line_starts: &mut Option<Vec<usize>>, side: Side| -> Option<String> {
                let hunk = file.hunks.iter().find(|h| match side {
                    Side::Old => h.old_start == 1 && h.old_count > 0,
                    Side::New => h.new_start == 1 && h.new_count > 0,
                })?;
                let starts = line_starts.get_or_insert_with(|| compute_line_starts(text));
                let raw_slice = LineSlice::new(text, starts);
                Some(hunk_side_lines(hunk, side, &raw_slice, &model.lines, false).join("\n"))
            };

            let new_name = file.new_path.as_deref().or(file.old_path.as_deref());
            let new_language = if filename_settles_language(new_name) {
                Some(lookup_language_for_file(new_name))
            } else {
                let first = first_lines(&mut lazy_line_starts, Side::New);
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
                let first = first_lines(&mut lazy_line_starts, Side::Old);
                let mut selected = language_matching_sources(old_name, first.as_deref());
                if selected.is_none()
                    && let Some(ref obj) = file.old_object
                    && let Some(blob) = old_blob_text(obj, old_blobs.as_ref(), ws)
                {
                    selected = language_matching_sources(old_name, [blob.as_ref()]);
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
    let caller_supplied_cache = cache.is_some();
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
    let raw_lines = text_lines.as_slice();
    let diff_line_starts = text_lines.line_starts.as_slice();
    let retain_sections = caller_supplied_cache && model.files.len() <= MAX_CACHED_SECTION_FILES;
    let lookup_cached_sections = retain_sections && cache.has_sections();
    let recording_startup = pending.is_some_and(|pend| !pend.is_taken());
    let deferring_startup = pending.is_some_and(|pend| !pend.is_settled());

    let mut lines: Vec<Line> = vec![Line::default(); raw_lines.len()];
    let fill_plain = |lines: &mut [Line], from: usize, to: usize| {
        for (i, slot) in lines.iter_mut().enumerate().take(to).skip(from) {
            let raw = raw_lines.line(i);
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
        key: Option<SectionCacheKey>,
        reused: Option<BuiltSection>,
        parses: SectionParses,
        off_budget: bool,
    }

    let mut cumulative_section_bytes = 0usize;
    let plans: Vec<SectionPlan> = model
        .files
        .iter()
        .enumerate()
        .map(|(file_index, file)| {
            let langs = &languages[file_index];
            let sec_start = diff_line_starts[file.header_line];
            let sec_end = line_end_offset(diff_line_starts, text, file.end_line);
            let sec_bytes = sec_end.saturating_sub(sec_start);
            cumulative_section_bytes = cumulative_section_bytes.saturating_add(sec_bytes);
            let off_budget = deferring_startup && cumulative_section_bytes > IN_PLACE_PARSE_BUDGET;

            let key = retain_sections
                .then(|| section_cache_key(&text_lines, file, langs, view_mode));

            let known = if lookup_cached_sections {
                key.as_ref().and_then(|k| cache.section(k))
            } else {
                None
            };
            let reused = known.filter(|sec| {
                !sec.deferred_off_budget
                    && (sec.waiting_on.is_empty()
                        || sec
                            .waiting_on
                            .iter()
                            .any(|p| pending.is_some_and(|pend| pend.waiting(p))))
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
                off_budget,
            }
        })
        .collect();

    let needed_blob_objects: Vec<String> = plans
        .iter()
        .filter_map(|p| {
            if p.reused.is_none() && !p.off_budget {
                p.parses.old_blob.as_ref().map(|(_, obj)| obj.clone())
            } else {
                None
            }
        })
        .collect();
    let old_blobs = if needed_blob_objects.is_empty() {
        None
    } else {
        ws.read_blobs(&needed_blob_objects)
    };

    let parse_keys: Vec<String> = plans
        .iter()
        .flat_map(|p| {
            if p.reused.is_none() {
                let mut keys = Vec::new();
                if let Some((ref k, _)) = p.parses.new_file {
                    keys.push(k.clone());
                }
                if !p.off_budget
                    && let Some((ref k, _)) = p.parses.old_blob
                {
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
    let mut deferred_files: Vec<usize> = Vec::new();
    let mut recent_parses: Option<HashMap<String, LoadedFile>> = None;
    let mut structure = Vec::with_capacity(model.files.len());
    let mut definitions: HashMap<String, Vec<Definition>> = HashMap::new();
    let mut section_mappings: Vec<FileMapping> = Vec::new();
    let mut hunks: Vec<DiffHunkInfo> = Vec::new();
    let mut old_file_line_fns: Vec<Arc<dyn Fn() -> Option<Vec<Line>> + Send + Sync>> =
        Vec::with_capacity(model.files.len());

    for (file_index, file) in model.files.iter().enumerate() {
        let plan = &plans[file_index];
        if plan.off_budget
            && let Some(pend) = pending
        {
            pend.exhaust_budget();
        }
        let section = if let Some(ref reused) = plan.reused {
            let placed =
                placed_section(reused, file.header_line, diff_line_starts[file.header_line]);
            for (i, line) in placed.lines.iter().enumerate() {
                lines[file.header_line + i] = line.clone();
            }
            placed
        } else {
            fill_plain(&mut lines, file.header_line, file.end_line + 1);
            let mut recorded = HashMap::new();
            let mut section_lines = SectionLines {
                base: file.header_line,
                lines: &mut lines[file.header_line..=file.end_line],
            };
            let built = build_section(
                file,
                file_index,
                &languages[file_index],
                &plan.parses,
                SectionBuildCtx {
                    text_lines: &text_lines,
                    model_lines: &model.lines,
                    lines: &mut section_lines,
                    ws,
                    cache,
                    view_mode,
                    pending,
                    old_blobs: old_blobs.as_ref(),
                    shared: &mut shared,
                    recorded: &mut recorded,
                    off_budget: plan.off_budget,
                    retain_lines: retain_sections,
                },
            );
            if built.waiting_on.is_empty() && !built.deferred_off_budget && retain_sections {
                recent_parses = Some(recorded);
            }
            built
        };

        if !section.waiting_on.is_empty() || section.deferred_off_budget {
            deferred_files.push(file_index);
        }
        if retain_sections
            && let Some(ref key) = plan.key
        {
            used.insert(key.clone(), section.clone());
        }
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

    if retain_sections {
        cache.remember_build(view_mode, used, recent_parses);
    }

    let model_arc = pending
        .and_then(PendingParses::shared_model)
        .unwrap_or_else(|| Arc::new(model.clone()));

    if !deferring_startup {
        if let Some(pend) = pending {
            pend.clear_unfinished_files();
        }
    } else if recording_startup
        && let Some(pend) = pending
    {
        if deferred_files.is_empty() {
            pend.clear_unfinished_files();
            pend.settle();
        } else {
            pend.record_deferred_plan(DeferredSectionPlan {
                text_lines: text_lines.clone(),
                model: Arc::clone(&model_arc),
                languages: Arc::new(languages.to_vec()),
                cache: cache.clone(),
                view_mode,
                pending_files: deferred_files,
            });
        }
    }

    let flat_structure =
        if deferring_startup && model.files.len() > MAX_EAGER_FLAT_STRUCTURE_FILES {
            Vec::new()
        } else {
            flatten_structure(&structure)
        };
    let doc = Document {
        text: Arc::clone(&text_lines.text),
        lines,
        structure,
        flat_structure,
        definitions,
    };

    let (ordered_paths, merged) = merged_mappings(&section_mappings);
    let maps = Arc::new(build_maps(text_lines.clone(), &ordered_paths, &merged));
    let edit = build_edit(
        &text_lines,
        model_arc,
        &ordered_paths,
        &merged,
        hunks,
        latest_old_file_lines(old_file_line_fns),
        languages.to_vec(),
    );

    Ok(BuiltDiffDocument { doc, maps, edit })
}

/// Build a [`ViewMode::Rendered`] diff [`Document`] from `source`, re-rendering only renderable
/// file sections that are not still waiting on background section workers and preserving
/// syntax highlighting, structure, and definitions for all other sections.
pub(crate) fn render_diff_document_from_source(
    source: &Document,
    model: &DiffModel,
    ws: &dyn DiffWorkspace,
    cache: Option<&WorkspaceCache>,
    languages: &[DiffFileLanguages],
    pending: Option<&PendingParses>,
) -> Result<Document, String> {
    if languages.len() != model.files.len()
        || source.lines.len() != model.lines.len()
        || source.structure.len() != model.files.len()
    {
        return build_diff_document_with_options(
            &source.text,
            model,
            ws,
            cache,
            ViewMode::Rendered,
            Some(languages),
            pending,
        )
        .map(|b| b.doc);
    }

    let settled = pending.is_none_or(PendingParses::is_settled);
    let mut any_unfinished_renderable = false;
    let mut target_files = Vec::new();
    for (file_index, langs) in languages.iter().enumerate() {
        let can_render = can_render_diff_lines(langs.old_language.as_ref())
            || can_render_diff_lines(langs.new_language.as_ref());
        let unfinished = pending.is_some_and(|pend| pend.is_file_unfinished(file_index));
        if !settled && can_render && unfinished {
            any_unfinished_renderable = true;
        }
        let include = if settled {
            can_render || unfinished
        } else {
            can_render && !unfinished
        };
        if include {
            target_files.push((file_index, can_render));
        }
    }
    let retain_sections = cache.is_some() && model.files.len() <= MAX_CACHED_SECTION_FILES;
    if target_files.is_empty() {
        if retain_sections
            && !any_unfinished_renderable
            && let Some(c) = cache
            && !c.sections_for_mode(ViewMode::Rendered).is_empty()
        {
            c.remember_build(ViewMode::Rendered, HashMap::new(), None);
        }
        return Ok(source.clone());
    }

    let owned_cache;
    let cache = match cache {
        Some(c) => c,
        None => {
            owned_cache = WorkspaceCache::new();
            &owned_cache
        }
    };
    let lookup_cached_sections = retain_sections && cache.has_sections();
    let text_lines = cache.lines_of_arc(&source.text);
    let raw_lines = text_lines.as_slice();
    let diff_line_starts = text_lines.line_starts.as_slice();

    struct TargetSectionPlan {
        file_index: usize,
        can_render: bool,
        key: Option<SectionCacheKey>,
        reused: Option<BuiltSection>,
        parses: SectionParses,
    }

    let plans: Vec<TargetSectionPlan> = target_files
        .into_iter()
        .map(|(file_index, can_render)| {
            let file = &model.files[file_index];
            let langs = &languages[file_index];
            let expected_len = file.end_line - file.header_line + 1;
            let section_mode = if can_render {
                ViewMode::Rendered
            } else {
                ViewMode::Source
            };
            let key = retain_sections
                .then(|| section_cache_key(&text_lines, file, langs, section_mode));
            let reused = if lookup_cached_sections {
                key.as_ref()
                    .and_then(|k| cache.section(k))
                    .filter(|sec| {
                        sec.waiting_on.is_empty()
                            && !sec.deferred_off_budget
                            && sec.lines.len() == expected_len
                    })
            } else {
                None
            };
            let parses = if reused.is_some() {
                SectionParses::default()
            } else {
                section_parses(file, langs, ws)
            };
            TargetSectionPlan {
                file_index,
                can_render,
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
    let old_blobs = if needed_blob_objects.is_empty() {
        None
    } else {
        ws.read_blobs(&needed_blob_objects)
    };

    let parse_keys: Vec<String> = plans
        .iter()
        .flat_map(|p| {
            if p.reused.is_none() {
                let mut keys = Vec::with_capacity(2);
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
    let initial_recent: HashMap<String, LoadedFile> = cache
        .recent_parses()
        .into_iter()
        .filter(|(_, f)| !f.pending)
        .collect();
    let mut shared = SharedParses::new(&parse_keys, initial_recent);

    let mut used_rendered = HashMap::new();
    let mut built_rendered_sections = Vec::with_capacity(plans.len());
    for plan in plans {
        let file = &model.files[plan.file_index];
        if let Some(reused) = plan.reused {
            let placed =
                placed_section(&reused, file.header_line, diff_line_starts[file.header_line]);
            if retain_sections
                && plan.can_render
                && !any_unfinished_renderable
                && let Some(key) = plan.key
            {
                used_rendered.insert(key, placed.clone());
            }
            built_rendered_sections.push(CompletedDiffSection {
                file_index: plan.file_index,
                header_line: file.header_line,
                end_line: file.end_line,
                source_lines: placed.lines,
                rendered_lines: None,
                node: placed.node,
                definitions: placed.definitions,
                failure: None,
                unfinished_tracker: None,
            });
            continue;
        }

        let mut sec_lines = Vec::with_capacity(file.end_line - file.header_line + 1);
        for i in file.header_line..=file.end_line {
            let raw = raw_lines.line(i);
            let kind = model.lines.get(i).map_or(DiffLineKind::Other, |l| l.kind);
            sec_lines.push(plain_diff_line(raw, kind));
        }
        let mut recorded = HashMap::new();
        let section_mode = if plan.can_render {
            ViewMode::Rendered
        } else {
            ViewMode::Source
        };
        let built = {
            let mut section_lines = SectionLines {
                base: file.header_line,
                lines: &mut sec_lines,
            };
            build_section(
                file,
                plan.file_index,
                &languages[plan.file_index],
                &plan.parses,
                SectionBuildCtx {
                    text_lines: &text_lines,
                    model_lines: &model.lines,
                    lines: &mut section_lines,
                    ws,
                    cache,
                    view_mode: section_mode,
                    pending: None,
                    old_blobs: old_blobs.as_ref(),
                    shared: &mut shared,
                    recorded: &mut recorded,
                    off_budget: false,
                    retain_lines: retain_sections,
                },
            )
        };
        let (node, definitions) = if retain_sections {
            let node = built.node.clone();
            let definitions = built.definitions.clone();
            if let Some(key) = plan.key {
                if !plan.can_render {
                    cache.remember_section(ViewMode::Source, key, built);
                } else if any_unfinished_renderable {
                    cache.remember_section(ViewMode::Rendered, key, built);
                } else {
                    used_rendered.insert(key, built);
                }
            }
            (node, definitions)
        } else {
            (built.node, built.definitions)
        };
        built_rendered_sections.push(CompletedDiffSection {
            file_index: plan.file_index,
            header_line: file.header_line,
            end_line: file.end_line,
            source_lines: sec_lines,
            rendered_lines: None,
            node,
            definitions,
            failure: None,
            unfinished_tracker: None,
        });
    }

    if retain_sections && !any_unfinished_renderable {
        cache.remember_build(ViewMode::Rendered, used_rendered, None);
    }

    let mut rendered_doc = source.clone();
    let update_flat = !rendered_doc.flat_structure.is_empty();
    apply_completed_sections_with_options(&mut rendered_doc, built_rendered_sections, update_flat);
    Ok(rendered_doc)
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

struct SectionLines<'a> {
    base: usize,
    lines: &'a mut [Line],
}

impl std::ops::Index<usize> for SectionLines<'_> {
    type Output = Line;

    fn index(&self, index: usize) -> &Self::Output {
        &self.lines[index - self.base]
    }
}

impl std::ops::IndexMut<usize> for SectionLines<'_> {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.lines[index - self.base]
    }
}

struct SectionBuildCtx<'a, 'lines> {
    text_lines: &'a TextLines,
    model_lines: &'a [DiffLine],
    lines: &'a mut SectionLines<'lines>,
    ws: &'a dyn DiffWorkspace,
    cache: &'a WorkspaceCache,
    view_mode: ViewMode,
    pending: Option<&'a PendingParses>,
    old_blobs: Option<&'a HashMap<String, Arc<str>>>,
    shared: &'a mut SharedParses,
    recorded: &'a mut HashMap<String, LoadedFile>,
    off_budget: bool,
    retain_lines: bool,
}

impl SectionBuildCtx<'_, '_> {
    fn parse_recorded(&mut self, key: &str, f: impl FnOnce() -> LoadedFile) -> LoadedFile {
        let loaded = self.shared.get_or_parse(key, f);
        self.recorded.insert(key.to_owned(), loaded.clone());
        loaded
    }
}

fn read_workspace_file(ws: &dyn DiffWorkspace, abs_path: &str) -> WorkspaceFile {
    let file_text = ws.read(abs_path).map(Arc::from);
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
    ctx: &mut SectionBuildCtx<'_, '_>,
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
                file_line_starts: Arc::new(Vec::new()),
                has_utf8_bom,
                highlighted_lines: None,
                rendered_lines: None,
                pending: false,
                key: None,
            };
        };
        let file_doc = match pending {
            Some(pend) => pend.document_arc(key, language, &text, Some(abs_path)),
            None => Some(language.parse_document(&text, Some(abs_path), false)),
        };
        let is_pending = file_doc.is_none();
        let file_line_starts = Arc::new(compute_line_starts(&text));
        LoadedFile {
            file_text: Some(text),
            file_doc,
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
    text: &Arc<str>,
    file_name: Option<&str>,
    language: &Arc<dyn Language>,
    pending: Option<&PendingParses>,
) -> Option<Vec<Line>> {
    match pending {
        Some(pend) => pend.lines_arc(key, language, text, file_name),
        None => Some(language.highlight_lines(text, file_name, false)),
    }
}

fn highlighted_old_file(
    key: &str,
    file_text: Option<Arc<str>>,
    file_name: Option<&str>,
    language: &Arc<dyn Language>,
    has_utf8_bom: Option<bool>,
    pending: Option<&PendingParses>,
) -> LoadedFile {
    let highlighted_lines = file_text
        .as_ref()
        .and_then(|t| old_file_highlight(key, t, file_name, language, pending));
    let is_pending = file_text.is_some() && highlighted_lines.is_none();
    LoadedFile {
        file_text,
        file_doc: None,
        file_line_starts: Arc::new(Vec::new()),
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
    ctx: &mut SectionBuildCtx<'_, '_>,
) -> LoadedFile {
    if ctx.off_budget || file.hunks.is_empty() || language.read_only_reason().is_some() {
        return LoadedFile {
            file_text: None,
            file_doc: None,
            file_line_starts: Arc::new(Vec::new()),
            has_utf8_bom: None,
            highlighted_lines: None,
            rendered_lines: None,
            pending: false,
            key: None,
        };
    }
    let raw_lines = ctx.text_lines.as_slice();
    let file_name = file.old_path.as_deref().or(file.new_path.as_deref());
    let inferred_old_bom = file_side_has_utf8_bom(file, Side::Old, &raw_lines, ctx.model_lines)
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
                &raw_lines,
                ctx.model_lines,
                blob.has_utf8_bom,
            )
        {
            return blob;
        }
    }

    if let Some(existing) = ctx.shared.recent.get(reconstructed_key) {
        let loaded = existing.clone();
        ctx.recorded
            .insert(reconstructed_key.to_owned(), loaded.clone());
        return loaded;
    }

    let reconstructed_text = new_file
        .and_then(|nf| nf.file_text.as_deref())
        .and_then(|nt| {
            reconstruct_old_file(
                file,
                nt,
                &raw_lines,
                ctx.model_lines,
                new_file.and_then(|nf| nf.has_utf8_bom),
            )
        })
        .map(Arc::from);
    let loaded = highlighted_old_file(
        reconstructed_key,
        reconstructed_text,
        file_name,
        language,
        inferred_old_bom,
        ctx.pending,
    );
    ctx.recorded
        .insert(reconstructed_key.to_owned(), loaded.clone());
    loaded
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
    if mode == ViewMode::Source
        || !can_render_diff_lines(language)
        || file.file_text.is_none()
        || file.pending
    {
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
    mut ctx: SectionBuildCtx<'_, '_>,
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

    let new_file_pending = loaded.as_ref().is_some_and(|l| l.pending);
    let old_file_pending = old_file.pending;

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
        .map_or_else(|| Arc::new(Vec::new()), |l| Arc::clone(&l.file_line_starts));

    let mut mapping = match (abs_path.as_ref(), file_text.as_ref()) {
        (Some(abs), Some(ft)) => Some(FileMapping {
            abs_path: abs.clone(),
            language: Arc::clone(&langs.new_language),
            file_text: Arc::clone(ft),
            has_utf8_bom: loaded.as_ref().and_then(|l| l.has_utf8_bom),
            file_line_starts: Arc::clone(&file_line_starts),
            new_to_diff: HashMap::new(),
        }),
        _ => None,
    };

    for i in file.header_line..=file.end_line {
        if ctx.model_lines.get(i).map(|l| l.kind) != Some(DiffLineKind::Meta) {
            continue;
        }
        let t = ctx.text_lines.raw_line(i);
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

    for hunk in &file.hunks {
        hunk_nodes.push(build_hunk(
            hunk,
            HunkBuildCtx {
                text_lines: ctx.text_lines,
                model_lines: ctx.model_lines,
                lines: &mut *ctx.lines,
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
                new_file_pending,
                old_file_pending,
                defer_fragments: ctx.off_budget,
            },
        ));
    }

    let label = file
        .new_path
        .as_deref()
        .or(file.old_path.as_deref())
        .unwrap_or("(unknown file)");
    let mut waiting_on = Vec::new();
    if new_file_pending
        && let Some((ref k, _)) = parses.new_file
    {
        waiting_on.push(k.clone());
    }
    if old_file_pending
        && let Some(ref k) = old_file.key
    {
        waiting_on.push(k.clone());
    }
    let deferred_off_budget = ctx.off_budget
        && !file.hunks.is_empty()
        && (langs.old_language.id() != "plain-text" || langs.new_language.id() != "plain-text");

    let diff_line_starts = ctx.text_lines.line_starts.as_slice();
    let retained = if ctx.retain_lines {
        ctx.lines.lines.to_vec()
    } else {
        Vec::new()
    };

    BuiltSection {
        line: file.header_line,
        offset: diff_line_starts[file.header_line],
        abs_path,
        lines: retained,
        node: StructureNode {
            kind: StructureKind::Section,
            label: format!("▸ {label}"),
            name: file.new_path.clone(),
            name_offset: None,
            start_line: file.header_line,
            end_line: file.end_line,
            start_col: 0,
            end_col: cp_len(ctx.text_lines.raw_line(file.end_line)),
            start_offset: diff_line_starts[file.header_line],
            end_offset: line_end_offset(diff_line_starts, &ctx.text_lines.text, file.end_line),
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
        deferred_off_budget,
    }
}

struct FragmentLine {
    diff_line: usize,
    code: String,
    omits_utf8_bom: bool,
    render: bool,
}

struct HunkBuildCtx<'a, 'lines> {
    text_lines: &'a TextLines,
    model_lines: &'a [DiffLine],
    lines: &'a mut SectionLines<'lines>,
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
    new_file_pending: bool,
    old_file_pending: bool,
    defer_fragments: bool,
}

fn file_line_text<'a>(
    file_text: Option<&'a str>,
    file_line_starts: &[usize],
    n: usize,
) -> Option<&'a str> {
    slice_line(file_text?, file_line_starts, n)
}

fn plain_hunk_body_spans(line_text: &str) -> Vec<Span> {
    if line_text.is_empty() {
        return Vec::new();
    }
    let marker = marker_span(line_text);
    let body = strip_first_char(line_text);
    if body.is_empty() {
        vec![marker]
    } else {
        vec![marker, Span::simple(1, body, TokenClass::Plain)]
    }
}

fn shift_structure_nodes(nodes: &mut [StructureNode], line_delta: usize, offset_delta: usize) {
    if line_delta == 0 && offset_delta == 0 {
        return;
    }
    let mut stack: Vec<&mut StructureNode> = nodes.iter_mut().collect();
    while let Some(node) = stack.pop() {
        node.start_line += line_delta;
        node.end_line += line_delta;
        node.start_offset += offset_delta;
        node.end_offset += offset_delta;
        if let Some(ref mut name_off) = node.name_offset {
            *name_off += offset_delta;
        }
        for child in &mut node.children {
            stack.push(child);
        }
    }
}

struct HunkStructureSpec<'a> {
    doc: &'a Document,
    line_to_diff: &'a HashMap<usize, usize>,
    source_omits_utf8_bom: bool,
    source_line_starts: &'a [usize],
}

fn project_hunk_structure(
    hunk: &DiffHunk,
    text_lines: &TextLines,
    language: &dyn Language,
    spec: HunkStructureSpec<'_>,
    definitions: &mut HashMap<String, Vec<Definition>>,
) -> Vec<StructureNode> {
    if spec.line_to_diff.is_empty() {
        return Vec::new();
    }
    let base_line = hunk.header_line;
    let hunk_byte_start = text_lines.line_starts[base_line];
    let hunk_byte_end = line_end_offset(&text_lines.line_starts, &text_lines.text, hunk.end_line);
    let hunk_len = hunk.end_line - base_line + 1;

    let mut local_raw_lines = Vec::with_capacity(hunk_len);
    let mut local_diff_starts = Vec::with_capacity(hunk_len);
    for line_idx in base_line..=hunk.end_line {
        local_raw_lines.push(text_lines.raw_line(line_idx));
        local_diff_starts.push(text_lines.line_starts[line_idx] - hunk_byte_start);
    }
    let local_line_to_diff: HashMap<usize, usize> = spec
        .line_to_diff
        .iter()
        .map(|(&src, &dl)| (src, dl - base_line))
        .collect();
    let local_columns = CodePointColumns::new(
        &text_lines.text[hunk_byte_start..hunk_byte_end],
        local_diff_starts.clone(),
    );
    let mut local_defs: HashMap<String, Vec<Definition>> = HashMap::new();

    let mut nodes = language.hunk_structure(HunkStructureContext {
        doc: spec.doc,
        line_to_diff: &local_line_to_diff,
        source_omits_utf8_bom: spec.source_omits_utf8_bom,
        source_line_starts: spec.source_line_starts,
        hunk_end: hunk.end_line - base_line,
        diff_line_starts: &local_diff_starts,
        diff_columns: &local_columns,
        raw_lines: &local_raw_lines,
        definitions: &mut local_defs,
    });
    shift_structure_nodes(&mut nodes, base_line, hunk_byte_start);
    for (name, defs) in local_defs {
        let target = definitions.entry(name).or_default();
        for mut def in defs {
            def.start_line += base_line;
            def.end_line += base_line;
            def.start_offset += hunk_byte_start;
            def.end_offset += hunk_byte_start;
            target.push(def);
        }
    }
    nodes
}

fn build_hunk(hunk: &DiffHunk, mut ctx: HunkBuildCtx<'_, '_>) -> StructureNode {
    let raw_lines = ctx.text_lines.as_slice();
    let header_raw = raw_lines.line(hunk.header_line);
    ctx.lines[hunk.header_line].spans = vec![Span::simple(0, header_raw, TokenClass::DiffHunk)];

    let old_no_trailing_newline =
        no_trailing_newline(hunk, Side::Old, &raw_lines, ctx.model_lines);
    let new_no_trailing_newline =
        no_trailing_newline(hunk, Side::New, &raw_lines, ctx.model_lines);
    let diff_has_utf8_bom = hunk_side_has_utf8_bom(hunk, Side::New, &raw_lines, ctx.model_lines);

    let mut verified = ctx.file_text.is_some()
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
            &raw_lines,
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
        let t = raw_lines.line(i);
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

        if entry.kind == DiffLineKind::Ctx && !ctx.defer_fragments {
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
                } else if ctx.old_file_pending || ctx.defer_fragments {
                    ctx.lines[i].spans = plain_hunk_body_spans(&line_text);
                } else {
                    render_via_fragment = true;
                }
            } else if ctx.defer_fragments {
                ctx.lines[i].spans = plain_hunk_body_spans(t);
            } else {
                render_via_fragment = true;
            }
            if !ctx.defer_fragments {
                old_fragment.push(FragmentLine {
                    diff_line: i,
                    code: old_code.to_owned(),
                    omits_utf8_bom: old_code.len() != body.len(),
                    render: render_via_fragment,
                });
            }
            continue;
        }

        let Some(n) = entry.new_line else {
            continue;
        };
        if verified {
            new_to_diff.insert(n, i);
            if let Some(sl) = ctx.new_source_lines.and_then(|s| s.get(n)) {
                source_fallbacks.insert(i, sl.clone());
            }
            if let Some(ref mut m) = ctx.mapping {
                m.new_to_diff.entry(n).or_insert(i);
            }
        }
        let rendered = if verified
            && ctx.view_mode == ViewMode::Rendered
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
        let shown = if verified {
            ctx.new_file_lines
                .and_then(|s| s.get(n))
                .map(|l| l.spans.as_slice())
                .or_else(|| {
                    ctx.file_doc
                        .and_then(|doc| doc.lines.get(n))
                        .map(|l| l.spans.as_slice())
                })
                .and_then(|spans| complete_file_line(&ctx.lines[i], &line_text, spans))
        } else {
            None
        };
        if let Some(mut shown_line) = shown {
            if rendered.is_some_and(|r| r.rendered_source_hidden) {
                shown_line.rendered_source_hidden = true;
            }
            ctx.lines[i] = shown_line;
        } else if (verified && ctx.new_file_pending) || ctx.defer_fragments {
            ctx.lines[i].spans = plain_hunk_body_spans(&line_text);
        } else {
            new_fragment.push(FragmentLine {
                diff_line: i,
                code: new_code.to_owned(),
                omits_utf8_bom: new_code.len() != body.len(),
                render: true,
            });
        }
    }

    let new_parsed = if ctx.defer_fragments {
        None
    } else {
        apply_fragment_spans(
            &new_fragment,
            ctx.lines,
            ctx.text_lines,
            FragmentRenderSpec {
                language: ctx.new_language,
                file_name: ctx.new_file_name,
                view_mode: ctx.view_mode,
                mid_file: hunk.new_start > 1,
                complete_file: verified,
            },
        )
    };
    if let Some(ref parsed) = new_parsed {
        for (index, frag) in new_fragment.iter().enumerate() {
            if let Some(sl) = parsed.lines.get(index) {
                source_fallbacks.insert(frag.diff_line, sl.clone());
            }
        }
    }

    if !ctx.defer_fragments && old_fragment.iter().any(|f| f.render) {
        let old_parsed = apply_fragment_spans(
            &old_fragment,
            ctx.lines,
            ctx.text_lines,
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

    if ctx.view_mode == ViewMode::Rendered && !ctx.defer_fragments {
        restore_lossy_rendered_changes(hunk, &mut ctx, &source_fallbacks);
    }

    let mut children = Vec::new();
    if let Some(doc) = ctx.file_doc
        && !new_to_diff.is_empty()
    {
        children = project_hunk_structure(
            hunk,
            ctx.text_lines,
            ctx.new_language,
            HunkStructureSpec {
                doc,
                line_to_diff: &new_to_diff,
                source_omits_utf8_bom: ctx.new_file_has_utf8_bom == Some(true),
                source_line_starts: ctx.file_line_starts,
            },
            ctx.definitions,
        );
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
        children = project_hunk_structure(
            hunk,
            ctx.text_lines,
            ctx.new_language,
            HunkStructureSpec {
                doc: parsed,
                line_to_diff: &frag_to_diff,
                source_omits_utf8_bom: omits_bom,
                source_line_starts: &frag_starts,
            },
            ctx.definitions,
        );
    }

    let note = if ctx.file_text.is_none() {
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
    let end_raw = raw_lines.line(hunk.end_line);
    let diff_line_starts = ctx.text_lines.line_starts.as_slice();

    StructureNode {
        kind: StructureKind::Hunk,
        label: format!("{base_label}{note}"),
        name: None,
        name_offset: None,
        start_line: hunk.header_line,
        end_line: hunk.end_line,
        start_col: 0,
        end_col: cp_len(end_raw),
        start_offset: diff_line_starts[hunk.header_line],
        end_offset: diff_line_starts[hunk.end_line] + end_raw.len(),
        depth: 1,
        children,
        meta: None,
        ast_kinds: Vec::new(),
    }
}

fn restore_lossy_rendered_changes(
    hunk: &DiffHunk,
    ctx: &mut HunkBuildCtx<'_, '_>,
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
                if is_no_newline_marker(ctx.text_lines.raw_line_opt(line)) => {}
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
    ctx: &mut HunkBuildCtx<'_, '_>,
    source_fallbacks: &HashMap<usize, Line>,
) {
    let mut restore = HashSet::new();
    for &line in deletions.iter().chain(additions.iter()) {
        let raw_body = strip_first_char(ctx.text_lines.raw_line(line));
        let disp_body = strip_first_char(&ctx.lines[line].text);
        if ctx.lines[line].rendered_source_hidden || (!raw_body.is_empty() && disp_body.is_empty())
        {
            restore.insert(line);
        }
    }
    for &del in deletions {
        for &add in additions {
            if strip_first_char(ctx.text_lines.raw_line(del))
                != strip_first_char(ctx.text_lines.raw_line(add))
                && strip_first_char(&ctx.lines[del].text) == strip_first_char(&ctx.lines[add].text)
            {
                restore.insert(del);
                restore.insert(add);
            }
        }
    }
    for line in restore {
        let raw = ctx.text_lines.raw_line(line).to_owned();
        ctx.lines[line].text = raw.clone();
        ctx.lines[line].rendered_source_hidden = false;
        let shown = source_fallbacks
            .get(&line)
            .and_then(|src| complete_file_line(&ctx.lines[line], &raw, &src.spans));
        if let Some(s) = shown {
            ctx.lines[line] = s;
        } else {
            ctx.lines[line].spans = plain_hunk_body_spans(&raw);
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
    let mut line = Line::with_spans(line_text, shifted);
    line.bg = base.bg;
    line.rendered_source_hidden = base.rendered_source_hidden;
    Some(line)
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
    lines: &mut SectionLines<'_>,
    text_lines: &TextLines,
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
        let raw_line = text_lines.raw_line(diff_line);
        let decoded_bom = if frag.omits_utf8_bom { "\u{FEFF}" } else { "" };
        let disp_line = displayed.get(i);
        let line_text = if should_render {
            format!(
                "{}{}{}",
                first_char_str(raw_line),
                decoded_bom,
                disp_line.map_or("", |l| l.text.as_str())
            )
        } else {
            raw_line.to_owned()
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
                    file_text: Arc::clone(&sm.file_text),
                    has_utf8_bom: sm.has_utf8_bom,
                    file_line_starts: Arc::clone(&sm.file_line_starts),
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
    text_lines: TextLines,
    ordered_paths: &[String],
    mappings: &HashMap<String, FileMapping>,
) -> DiffMaps {
    let total_lines: usize = ordered_paths.iter().map(|p| mappings[p].new_to_diff.len()).sum();
    let mut by_diff_line = HashMap::with_capacity(total_lines);
    let mut root_files = Vec::with_capacity(ordered_paths.len());
    for path in ordered_paths {
        let m = &mappings[path];
        root_files.push((m.abs_path.clone(), Arc::clone(&m.language)));
        let path_arc: Arc<str> = Arc::from(m.abs_path.as_str());
        for (&new_line, &diff_line) in &m.new_to_diff {
            by_diff_line.insert(diff_line, (Arc::clone(&path_arc), new_line));
        }
    }
    DiffMaps {
        root_files,
        mappings: mappings.clone(),
        by_diff_line,
        text_lines,
    }
}

fn build_edit(
    text_lines: &TextLines,
    model: Arc<DiffModel>,
    ordered_paths: &[String],
    mappings: &HashMap<String, FileMapping>,
    hunks: Vec<DiffHunkInfo>,
    old_file_lines: Arc<dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync>,
    languages: Vec<DiffFileLanguages>,
) -> DiffEdit {
    let mut file_text = HashMap::with_capacity(ordered_paths.len());
    let mut file_boms = HashMap::new();
    let mut has_verified_lines = false;
    for path in ordered_paths {
        let m = &mappings[path];
        file_text.insert(m.abs_path.clone(), Arc::clone(&m.file_text));
        if let Some(has_bom) = m.has_utf8_bom {
            file_boms.insert(m.abs_path.clone(), has_bom);
        }
        if !m.new_to_diff.is_empty() {
            has_verified_lines = true;
        }
    }
    DiffEdit {
        source_text: Some(Arc::clone(&text_lines.text)),
        line_starts: Some(Arc::clone(&text_lines.line_starts)),
        model: Some(model),
        has_verified_lines,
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

fn section_cache_key(
    text_lines: &TextLines,
    file: &DiffFile,
    langs: &DiffFileLanguages,
    view_mode: ViewMode,
) -> SectionCacheKey {
    let starts = text_lines.line_starts.as_slice();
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
    SectionCacheKey {
        old_lang: langs.old_language.id().to_owned(),
        new_lang: langs.new_language.id().to_owned(),
        mode_tag,
        text: Arc::clone(&text_lines.text),
        start: starts[file.header_line],
        end: line_end_offset(starts, &text_lines.text, file.end_line),
    }
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "background section highlight panicked".to_owned()
    }
}

/// Completed syntax-highlighted diff section built on a background worker thread for in-place
/// patching into an active [`Document`].
pub struct CompletedDiffSection {
    pub file_index: usize,
    pub header_line: usize,
    pub end_line: usize,
    pub source_lines: Vec<Line>,
    pub rendered_lines: Option<Vec<Line>>,
    pub node: StructureNode,
    pub definitions: HashMap<String, Vec<Definition>>,
    pub failure: Option<String>,
    pub(crate) unfinished_tracker: Option<Arc<Mutex<HashSet<usize>>>>,
}

struct SectionBatchPermit {
    backpressure: Arc<(Mutex<usize>, Condvar)>,
    count: usize,
}

impl Drop for SectionBatchPermit {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.backpressure;
        let mut in_flight = lock.lock().expect("section backpressure mutex");
        *in_flight = in_flight.saturating_sub(self.count);
        cvar.notify_all();
    }
}

/// Batch of completed sections delivered by [`start_section_highlight_workers`].
pub struct SectionBatchMsg {
    pub sections: Vec<CompletedDiffSection>,
    pub completed_files: usize,
    pub total_files: usize,
    pub finished: bool,
    _permit: Option<SectionBatchPermit>,
}

/// Viewport-prioritized background section highlighter avoiding whole-document rebuilds.
pub struct DeferredSectionHighlighter {
    text_lines: TextLines,
    model: Arc<DiffModel>,
    languages: Arc<Vec<DiffFileLanguages>>,
    ws: Arc<dyn DiffWorkspace>,
    cache: WorkspaceCache,
    view_mode: ViewMode,
    pending_files: Vec<usize>,
    pending_header_lines: Vec<usize>,
    pending_bytes: Vec<usize>,
    settled: Arc<AtomicBool>,
    unfinished_files: Option<Arc<Mutex<HashSet<usize>>>>,
}

impl DeferredSectionHighlighter {
    pub fn new(
        text: Arc<str>,
        model: Arc<DiffModel>,
        languages: Vec<DiffFileLanguages>,
        ws: Arc<dyn DiffWorkspace>,
        cache: Option<WorkspaceCache>,
        view_mode: ViewMode,
        pending_files: Vec<usize>,
    ) -> Self {
        let cache = cache.unwrap_or_default();
        let text_lines = cache.lines_of_arc(&text);
        Self::from_plan_with_state(
            DeferredSectionPlan {
                text_lines,
                model,
                languages: Arc::new(languages),
                cache,
                view_mode,
                pending_files,
            },
            ws,
            Arc::new(AtomicBool::new(false)),
            None,
        )
    }

    fn from_plan_with_state(
        mut plan: DeferredSectionPlan,
        ws: Arc<dyn DiffWorkspace>,
        settled: Arc<AtomicBool>,
        unfinished_files: Option<Arc<Mutex<HashSet<usize>>>>,
    ) -> Self {
        plan.pending_files.sort_unstable();
        plan.pending_files.dedup();
        plan.pending_files.retain(|&idx| idx < plan.model.files.len());
        let starts = plan.text_lines.line_starts.as_slice();
        let text = plan.text_lines.text.as_ref();
        let mut pending_header_lines = Vec::with_capacity(plan.pending_files.len());
        let mut pending_bytes = Vec::with_capacity(plan.pending_files.len());
        for &file_index in &plan.pending_files {
            let file = &plan.model.files[file_index];
            pending_header_lines.push(file.header_line);
            let sec_start = starts[file.header_line];
            let sec_end = line_end_offset(starts, text, file.end_line);
            pending_bytes.push(sec_end.saturating_sub(sec_start));
        }
        Self {
            text_lines: plan.text_lines,
            model: plan.model,
            languages: plan.languages,
            ws,
            cache: plan.cache,
            view_mode: plan.view_mode,
            pending_files: plan.pending_files,
            pending_header_lines,
            pending_bytes,
            settled,
            unfinished_files,
        }
    }

    pub(crate) fn mark_settled(&self) {
        self.settled.store(true, Ordering::Release);
    }

    pub fn text(&self) -> &Arc<str> {
        &self.text_lines.text
    }

    pub fn model(&self) -> &Arc<DiffModel> {
        &self.model
    }

    pub fn languages(&self) -> &[DiffFileLanguages] {
        &self.languages
    }

    pub fn workspace(&self) -> &Arc<dyn DiffWorkspace> {
        &self.ws
    }

    pub fn view_mode(&self) -> ViewMode {
        self.view_mode
    }

    pub fn pending_files(&self) -> &[usize] {
        &self.pending_files
    }

    pub fn pending_file_count(&self) -> usize {
        self.pending_files.len()
    }

    pub fn highlight_section(
        &self,
        file_index: usize,
        prefetched_blobs: Option<&HashMap<String, Arc<str>>>,
    ) -> CompletedDiffSection {
        let file = &self.model.files[file_index];
        let langs = &self.languages[file_index];
        let _guard = crate::pager::suppress_terminal_panic_hook();
        let attempt = catch_unwind(AssertUnwindSafe(|| {
            self.build_single_section(file, file_index, langs, langs, prefetched_blobs, None)
        }));
        match attempt {
            Ok(section) => section,
            Err(payload) => {
                let msg = panic_payload_message(payload);
                let fallback = DiffFileLanguages {
                    old_language: plain_text_language(),
                    new_language: plain_text_language(),
                };
                self.build_single_section(file, file_index, &fallback, langs, None, Some(msg))
            }
        }
    }

    fn build_single_section(
        &self,
        file: &DiffFile,
        file_index: usize,
        langs: &DiffFileLanguages,
        cache_langs: &DiffFileLanguages,
        prefetched_blobs: Option<&HashMap<String, Arc<str>>>,
        failure: Option<String>,
    ) -> CompletedDiffSection {
        let retain_in_cache = self.model.files.len() <= MAX_CACHED_SECTION_FILES;
        let can_render = can_render_diff_lines(langs.old_language.as_ref())
            || can_render_diff_lines(langs.new_language.as_ref());
        let plain_lines = || -> Vec<Line> {
            let mut out = Vec::with_capacity(file.end_line - file.header_line + 1);
            for i in file.header_line..=file.end_line {
                let raw = self.text_lines.raw_line(i);
                let kind = self
                    .model
                    .lines
                    .get(i)
                    .map_or(DiffLineKind::Other, |l| l.kind);
                out.push(plain_diff_line(raw, kind));
            }
            out
        };

        let parses = section_parses(file, langs, self.ws.as_ref());
        let mut parse_keys = Vec::with_capacity(2);
        if let Some((ref k, _)) = parses.new_file {
            parse_keys.push(k.clone());
        }
        if let Some((ref k, _)) = parses.old_blob {
            parse_keys.push(k.clone());
        }

        let initial_recent: HashMap<String, LoadedFile> = self
            .cache
            .recent_parses()
            .into_iter()
            .filter(|(_, f)| !f.pending)
            .collect();
        let mut source_lines = plain_lines();
        let mut shared = SharedParses::new(&parse_keys, initial_recent);
        let mut recorded = HashMap::new();
        let source_built = {
            let mut section_lines = SectionLines {
                base: file.header_line,
                lines: &mut source_lines,
            };
            build_section(
                file,
                file_index,
                langs,
                &parses,
                SectionBuildCtx {
                    text_lines: &self.text_lines,
                    model_lines: &self.model.lines,
                    lines: &mut section_lines,
                    ws: self.ws.as_ref(),
                    cache: &self.cache,
                    view_mode: ViewMode::Source,
                    pending: None,
                    old_blobs: prefetched_blobs,
                    shared: &mut shared,
                    recorded: &mut recorded,
                    off_budget: false,
                    retain_lines: retain_in_cache,
                },
            )
        };

        let (rendered_lines, rendered_built) = if can_render {
            let mut r_lines = plain_lines();
            let mut r_shared = SharedParses::new(&parse_keys, recorded);
            let mut r_recorded = HashMap::new();
            let built = {
                let mut section_lines = SectionLines {
                    base: file.header_line,
                    lines: &mut r_lines,
                };
                build_section(
                    file,
                    file_index,
                    langs,
                    &parses,
                    SectionBuildCtx {
                        text_lines: &self.text_lines,
                        model_lines: &self.model.lines,
                        lines: &mut section_lines,
                        ws: self.ws.as_ref(),
                        cache: &self.cache,
                        view_mode: ViewMode::Rendered,
                        pending: None,
                        old_blobs: prefetched_blobs,
                        shared: &mut r_shared,
                        recorded: &mut r_recorded,
                        off_budget: false,
                        retain_lines: retain_in_cache,
                    },
                )
            };
            (Some(r_lines), Some(built))
        } else {
            (None, None)
        };

        let (node, definitions) = if retain_in_cache {
            let source_key =
                section_cache_key(&self.text_lines, file, cache_langs, ViewMode::Source);
            let node = source_built.node.clone();
            let definitions = source_built.definitions.clone();
            if let Some(r_built) = rendered_built {
                let rendered_key =
                    section_cache_key(&self.text_lines, file, cache_langs, ViewMode::Rendered);
                self.cache
                    .remember_section(ViewMode::Rendered, rendered_key, r_built);
            } else if can_render_diff_lines(cache_langs.old_language.as_ref())
                || can_render_diff_lines(cache_langs.new_language.as_ref())
            {
                let rendered_key =
                    section_cache_key(&self.text_lines, file, cache_langs, ViewMode::Rendered);
                self.cache.remember_section(
                    ViewMode::Rendered,
                    rendered_key,
                    source_built.clone(),
                );
            }
            self.cache
                .remember_section(ViewMode::Source, source_key, source_built);
            (node, definitions)
        } else {
            (source_built.node, source_built.definitions)
        };

        CompletedDiffSection {
            file_index,
            header_line: file.header_line,
            end_line: file.end_line,
            source_lines,
            rendered_lines,
            node,
            definitions,
            failure,
            unfinished_tracker: self.unfinished_files.as_ref().map(Arc::clone),
        }
    }
}

/// Patch completed background diff sections directly into `doc` in place without rebuilding
/// untouched sections.
pub fn apply_completed_sections(doc: &mut Document, sections: Vec<CompletedDiffSection>) {
    apply_completed_sections_with_options(doc, sections, true);
}

/// Patch completed background diff sections into `doc` in place, optionally deferring
/// `flat_structure` updates so large multi-file batches do not splice `flat_structure` repeatedly.
pub fn apply_completed_sections_with_options(
    doc: &mut Document,
    sections: Vec<CompletedDiffSection>,
    update_flat_structure: bool,
) {
    if sections.is_empty() {
        return;
    }
    let is_valid = |sec: &CompletedDiffSection, line_count: usize| {
        sec.header_line <= sec.end_line
            && sec.end_line < line_count
            && sec.source_lines.len() == sec.end_line - sec.header_line + 1
    };
    if update_flat_structure && doc.flat_structure.is_empty() && !doc.structure.is_empty() {
        doc.flat_structure = flatten_structure(&doc.structure);
    }
    if !doc.definitions.is_empty() {
        let line_count = doc.lines.len();
        let mut ranges: Vec<(usize, usize)> = sections
            .iter()
            .filter(|sec| is_valid(sec, line_count))
            .map(|sec| (sec.header_line, sec.end_line))
            .collect();
        if !ranges.is_empty() {
            ranges.sort_unstable_by_key(|&(start, _)| start);
            let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
            for (start, end) in ranges {
                if let Some(last) = merged.last_mut()
                    && start <= last.1.saturating_add(1)
                {
                    last.1 = last.1.max(end);
                } else {
                    merged.push((start, end));
                }
            }
            doc.definitions.retain(|_, list| {
                list.retain(|d| {
                    let idx = merged.partition_point(|&(start, _)| start <= d.start_line);
                    idx == 0 || d.start_line > merged[idx - 1].1
                });
                !list.is_empty()
            });
        }
    }
    for sec in sections {
        if !is_valid(&sec, doc.lines.len()) {
            continue;
        }
        if let Some(ref tracker) = sec.unfinished_tracker {
            tracker
                .lock()
                .expect("unfinished files mutex")
                .remove(&sec.file_index);
        }
        for (slot, line) in doc.lines[sec.header_line..=sec.end_line]
            .iter_mut()
            .zip(sec.source_lines)
        {
            *slot = line;
        }
        if update_flat_structure {
            let flat_start = doc
                .flat_structure
                .partition_point(|n| n.start_line < sec.header_line);
            let flat_end = doc
                .flat_structure
                .partition_point(|n| n.start_line <= sec.end_line);
            let new_flat = flatten_structure(std::slice::from_ref(&sec.node));
            doc.flat_structure.splice(flat_start..flat_end, new_flat);
        }
        if let Some(slot) = doc.structure.get_mut(sec.file_index) {
            *slot = sec.node;
        }
        for (name, defs) in sec.definitions {
            if defs.is_empty() {
                continue;
            }
            let entry = doc.definitions.entry(name).or_default();
            entry.retain(|d| d.start_line < sec.header_line || d.start_line > sec.end_line);
            let pos = entry.partition_point(|d| d.start_line < sec.header_line);
            entry.splice(pos..pos, defs);
        }
    }
}

/// Handle stopping viewport-prioritized section workers started by
/// [`start_section_highlight_workers`].
pub struct SectionHighlightHandle {
    cancelled: Arc<AtomicBool>,
    backpressure: Arc<(Mutex<usize>, Condvar)>,
    workers: Vec<JoinHandle<()>>,
}

impl SectionHighlightHandle {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let (lock, cvar) = &*self.backpressure;
        let _in_flight = lock.lock().expect("section backpressure mutex");
        cvar.notify_all();
    }

    pub fn join(mut self) {
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for SectionHighlightHandle {
    fn drop(&mut self) {
        self.cancel();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

struct SectionWorkerQueue {
    claimed: Vec<bool>,
    remaining: usize,
    claims_made: usize,
    prefetched_slots: Vec<bool>,
}

fn claim_viewport_slots(
    queue: &mut SectionWorkerQueue,
    highlighter: &DeferredSectionHighlighter,
    viewport_line: usize,
    worker_count: usize,
) -> (Vec<usize>, Vec<String>) {
    if queue.remaining == 0 {
        return (Vec::new(), Vec::new());
    }
    let total = highlighter.pending_files.len();
    let ins = highlighter
        .pending_header_lines
        .partition_point(|&hdr| hdr <= viewport_line);
    let anchor = ins.saturating_sub(1).min(total - 1);

    let max_files = if queue.claims_made < worker_count {
        1
    } else {
        SECTION_WORKER_MAX_CLAIM_FILES
    };
    queue.claims_made += 1;

    let mut chosen_slots = Vec::with_capacity(max_files);
    let mut claimed_bytes = 0usize;
    let mut delta = 0usize;
    while chosen_slots.len() < max_files && queue.remaining > 0 {
        let mut progressed = false;
        let candidates: [Option<usize>; 2] = if delta == 0 {
            [Some(anchor), None]
        } else {
            [
                (anchor + delta < total).then_some(anchor + delta),
                anchor.checked_sub(delta),
            ]
        };
        if candidates[0].is_some() || candidates[1].is_some() {
            progressed = true;
        }
        for slot in candidates.into_iter().flatten() {
            if queue.claimed[slot] {
                continue;
            }
            let sec_bytes = highlighter.pending_bytes[slot];
            if !chosen_slots.is_empty()
                && claimed_bytes.saturating_add(sec_bytes) > SECTION_WORKER_MAX_CLAIM_BYTES
            {
                return (
                    chosen_slots,
                    collect_prefetch_objects(queue, highlighter, anchor),
                );
            }
            queue.claimed[slot] = true;
            queue.prefetched_slots[slot] = true;
            queue.remaining -= 1;
            claimed_bytes = claimed_bytes.saturating_add(sec_bytes);
            chosen_slots.push(slot);
            if chosen_slots.len() >= max_files || queue.remaining == 0 {
                break;
            }
        }
        if !progressed {
            break;
        }
        delta += 1;
    }
    let prefetch = collect_prefetch_objects(queue, highlighter, anchor);
    (chosen_slots, prefetch)
}

fn collect_prefetch_objects(
    queue: &mut SectionWorkerQueue,
    highlighter: &DeferredSectionHighlighter,
    anchor: usize,
) -> Vec<String> {
    let total = highlighter.pending_files.len();
    let mut objects = Vec::new();
    let mut seen = HashSet::new();
    let mut inspected = 0usize;
    let mut delta = 0usize;
    while inspected < SECTION_BLOB_PREFETCH_WINDOW {
        let candidates: [Option<usize>; 2] = if delta == 0 {
            [Some(anchor), None]
        } else {
            [
                (anchor + delta < total).then_some(anchor + delta),
                anchor.checked_sub(delta),
            ]
        };
        if candidates[0].is_none() && candidates[1].is_none() {
            break;
        }
        for slot in candidates.into_iter().flatten() {
            inspected += 1;
            if queue.prefetched_slots[slot] {
                continue;
            }
            queue.prefetched_slots[slot] = true;
            let file_index = highlighter.pending_files[slot];
            let file = &highlighter.model.files[file_index];
            let langs = &highlighter.languages[file_index];
            if langs.old_language.read_only_reason().is_none()
                && let Some(obj) = shown_old_object(file)
                && seen.insert(obj.to_owned())
            {
                objects.push(obj.to_owned());
            }
            if inspected >= SECTION_BLOB_PREFETCH_WINDOW {
                break;
            }
        }
        delta += 1;
    }
    objects
}

struct SectionWorkerShared {
    highlighter: Arc<DeferredSectionHighlighter>,
    viewport_line: Arc<AtomicUsize>,
    cancelled: Arc<AtomicBool>,
    queue: Mutex<SectionWorkerQueue>,
    delivery: Mutex<usize>,
    backpressure: Arc<(Mutex<usize>, Condvar)>,
    on_batch: Box<dyn Fn(SectionBatchMsg) + Send + Sync>,
    total_files: usize,
    worker_count: usize,
}

fn run_section_worker(shared: Arc<SectionWorkerShared>, use_backpressure: bool) {
    loop {
        if shared.cancelled.load(Ordering::Relaxed) {
            break;
        }
        let vp = shared.viewport_line.load(Ordering::Relaxed);
        let (slots, prefetch_objs) = {
            let mut q = shared.queue.lock().expect("section queue mutex");
            claim_viewport_slots(&mut q, &shared.highlighter, vp, shared.worker_count)
        };
        if slots.is_empty() {
            break;
        }

        let mut combined_objs = Vec::new();
        let mut seen_objs = HashSet::new();
        for &slot in &slots {
            let fi = shared.highlighter.pending_files[slot];
            let langs = &shared.highlighter.languages[fi];
            if langs.old_language.read_only_reason().is_none()
                && let Some(obj) = shown_old_object(&shared.highlighter.model.files[fi])
                && seen_objs.insert(obj.to_owned())
            {
                combined_objs.push(obj.to_owned());
            }
        }
        for obj in prefetch_objs {
            if seen_objs.insert(obj.clone()) {
                combined_objs.push(obj);
            }
        }
        let fetched_blobs = if combined_objs.is_empty() {
            None
        } else {
            shared.highlighter.ws.read_blobs(&combined_objs)
        };

        let mut sections = Vec::with_capacity(slots.len());
        for slot in slots {
            if shared.cancelled.load(Ordering::Relaxed) {
                return;
            }
            let file_index = shared.highlighter.pending_files[slot];
            sections.push(
                shared
                    .highlighter
                    .highlight_section(file_index, fetched_blobs.as_ref()),
            );
        }

        let permit = if use_backpressure {
            let (lock, cvar) = &*shared.backpressure;
            let mut in_flight = lock.lock().expect("section backpressure mutex");
            while *in_flight >= MAX_IN_FLIGHT_SECTIONS
                && !shared.cancelled.load(Ordering::Relaxed)
            {
                in_flight = cvar.wait(in_flight).expect("section backpressure condvar");
            }
            if shared.cancelled.load(Ordering::Relaxed) {
                return;
            }
            *in_flight += sections.len();
            Some(SectionBatchPermit {
                backpressure: Arc::clone(&shared.backpressure),
                count: sections.len(),
            })
        } else {
            None
        };

        let mut delivered = shared.delivery.lock().expect("section delivery mutex");
        if shared.cancelled.load(Ordering::Relaxed) {
            return;
        }
        *delivered += sections.len();
        let completed_files = *delivered;
        let finished = completed_files >= shared.total_files;
        if finished {
            shared.highlighter.mark_settled();
        }
        (shared.on_batch)(SectionBatchMsg {
            sections,
            completed_files,
            total_files: shared.total_files,
            finished,
            _permit: permit,
        });
    }
}

/// Spawn native worker threads highlighting deferred sections outward from `viewport_line` and
/// delivering batches through `on_batch`.
pub fn start_section_highlight_workers(
    highlighter: Arc<DeferredSectionHighlighter>,
    viewport_line: Arc<AtomicUsize>,
    cancelled: Arc<AtomicBool>,
    on_batch: Box<dyn Fn(SectionBatchMsg) + Send + Sync>,
) -> SectionHighlightHandle {
    let backpressure = Arc::new((Mutex::new(0usize), Condvar::new()));
    let total_files = highlighter.pending_file_count();
    if total_files == 0 {
        highlighter.mark_settled();
        if !cancelled.load(Ordering::Relaxed) {
            on_batch(SectionBatchMsg {
                sections: Vec::new(),
                completed_files: 0,
                total_files: 0,
                finished: true,
                _permit: None,
            });
        }
        return SectionHighlightHandle {
            cancelled,
            backpressure,
            workers: Vec::new(),
        };
    }

    let parallelism = thread::available_parallelism().map_or(2, usize::from).max(1);
    let max_workers = (parallelism / 2).clamp(1, 4);
    let worker_count = total_files.min(max_workers);
    let shared = Arc::new(SectionWorkerShared {
        highlighter,
        viewport_line,
        cancelled: Arc::clone(&cancelled),
        queue: Mutex::new(SectionWorkerQueue {
            claimed: vec![false; total_files],
            remaining: total_files,
            claims_made: 0,
            prefetched_slots: vec![false; total_files],
        }),
        delivery: Mutex::new(0usize),
        backpressure: Arc::clone(&backpressure),
        on_batch,
        total_files,
        worker_count,
    });
    let mut workers = Vec::with_capacity(worker_count);

    for worker_idx in 0..worker_count {
        let shared_ref = Arc::clone(&shared);
        if let Ok(handle) = thread::Builder::new()
            .name(format!("hixide-sec-{worker_idx}"))
            .stack_size(16 * 1024 * 1024)
            .spawn(move || run_section_worker(shared_ref, true))
        {
            workers.push(handle);
        }
    }

    if workers.is_empty() {
        run_section_worker(shared, false);
    }

    SectionHighlightHandle {
        cancelled,
        backpressure,
        workers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse_diff;
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc;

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
    fn read_git_blobs_batches_within_limit_and_discards_partial_results_on_failure() {
        let count = (MAX_GIT_BATCH_REQUEST_BYTES / 41) + 50;
        let objects: Vec<String> = (1..=count).map(|i| format!("{i:040x}")).collect();

        let mut requests = Vec::new();
        let mut bom_states = HashMap::new();
        let blobs = read_git_blobs_with_runner(
            Path::new("/repo"),
            &objects,
            |_root, input| {
                requests.push(input.len());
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

        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|&req_len| req_len <= MAX_GIT_BATCH_REQUEST_BYTES)
        );
        assert_eq!(blobs.len(), objects.len());
        for obj in [objects.first().unwrap(), objects.last().unwrap()] {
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
    fn section_workers_build_rendered_lines_populate_workspace_cache_and_clean_stale_definitions() {
        let md_text = "# Heading\n\nSome **bold** text.\n";
        let rs_old = "pub fn compute() -> usize {\n    0\n}\n";
        let rs_text = "pub fn compute() -> usize {\n    42\n}\n";
        let rs_sha = format!("{:040x}", 777);
        let diff = format!(
            "\
diff --git a/doc.md b/doc.md
--- a/doc.md
+++ b/doc.md
@@ -1,3 +1,3 @@
 # Heading
 
-Some *old* text.
+Some **bold** text.
diff --git a/lib.rs b/lib.rs
index {rs_sha}..2222222 100644
--- a/lib.rs
+++ b/lib.rs
@@ -1,3 +1,3 @@
 pub fn compute() -> usize {{
-    0
+    42
 }}
"
        );
        struct CountingSimpleWs {
            reads: AtomicUsize,
            blob_reads: AtomicUsize,
            md: &'static str,
            rs_old: &'static str,
            rs: &'static str,
            rs_sha: String,
        }
        impl DiffWorkspace for CountingSimpleWs {
            fn resolve(&self, path: &str) -> Option<String> {
                Some(format!("/ws/{path}"))
            }
            fn read(&self, abs_path: &str) -> Option<String> {
                self.reads.fetch_add(1, Ordering::Relaxed);
                match abs_path {
                    "/ws/doc.md" => Some(self.md.to_owned()),
                    "/ws/lib.rs" => Some(self.rs.to_owned()),
                    _ => None,
                }
            }
            fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, Arc<str>>> {
                self.blob_reads.fetch_add(1, Ordering::Relaxed);
                let mut out = HashMap::new();
                for obj in objects {
                    if obj == &self.rs_sha {
                        out.insert(obj.clone(), Arc::from(self.rs_old));
                    }
                }
                Some(out)
            }
        }

        let ws = Arc::new(CountingSimpleWs {
            reads: AtomicUsize::new(0),
            blob_reads: AtomicUsize::new(0),
            md: md_text,
            rs_old,
            rs: rs_text,
            rs_sha,
        });
        let model = parse_diff(&diff).expect("parse diff");
        let sync_source = build_diff_document(&diff, &model, ws.as_ref());
        let sync_rendered = build_diff_document_with_options(
            &diff,
            &model,
            ws.as_ref(),
            None,
            ViewMode::Rendered,
            None,
            None,
        )
        .expect("sync rendered");
        ws.reads.store(0, Ordering::Relaxed);
        ws.blob_reads.store(0, Ordering::Relaxed);

        let cache = WorkspaceCache::new();
        let pending = PendingParses::new(0);
        let mut async_built = build_diff_document_with_options(
            &diff,
            &model,
            ws.as_ref(),
            Some(&cache),
            ViewMode::Source,
            None,
            Some(&pending),
        )
        .expect("initial deferred build");
        assert!(!pending.is_taken());
        assert!(pending.is_file_unfinished(0) && pending.is_file_unfinished(1));

        let highlighter = pending
            .take_section_highlighter(Arc::clone(&ws) as Arc<dyn DiffWorkspace>)
            .expect("section highlighter");
        assert!(pending.is_taken());
        assert!(
            pending
                .take_section_highlighter(Arc::clone(&ws) as Arc<dyn DiffWorkspace>)
                .is_none()
        );

        let collected: Arc<Mutex<Vec<CompletedDiffSection>>> = Arc::new(Mutex::new(Vec::new()));
        let collected_ref = Arc::clone(&collected);
        let handle = start_section_highlight_workers(
            highlighter,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            Box::new(move |msg| {
                collected_ref.lock().unwrap().extend(msg.sections);
            }),
        );
        handle.join();
        assert!(pending.is_settled());
        assert!(
            pending.is_file_unfinished(0) && pending.is_file_unfinished(1),
            "unfinished_files remains set until UI applies completed sections"
        );

        let mut sections = std::mem::take(&mut *collected.lock().unwrap());
        sections.sort_by_key(|s| s.file_index);
        assert_eq!(sections.len(), 2);
        assert!(sections[0].rendered_lines.is_some());
        assert!(sections[1].rendered_lines.is_none());
        assert_eq!(sections[0].failure, None);
        assert_eq!(sections[1].failure, None);

        // Seed a stale definition inside lib.rs's line range and empty flat_structure to verify
        // apply_completed_sections initializes flat_structure fully and purges stale definitions.
        async_built.doc.flat_structure.clear();
        async_built.doc.definitions.insert(
            "obsolete_fn".to_owned(),
            vec![Definition {
                name: "obsolete_fn".to_owned(),
                kind: StructureKind::Function,
                start_line: model.files[1].header_line + 1,
                end_line: model.files[1].end_line,
                start_offset: 0,
                end_offset: 1,
            }],
        );
        apply_completed_sections(&mut async_built.doc, sections);
        assert!(!pending.is_file_unfinished(0) && !pending.is_file_unfinished(1));
        assert!(!async_built.doc.definitions.contains_key("obsolete_fn"));
        assert!(async_built.doc.definitions.contains_key("compute"));
        assert_eq!(async_built.doc, sync_source.doc);

        // Subsequent Source and Rendered rebuilds hit WorkspaceCache with zero extra file or blob reads.
        let reads_before_reparse = ws.reads.load(Ordering::Relaxed);
        let blobs_before_reparse = ws.blob_reads.load(Ordering::Relaxed);
        let cached_source = build_diff_document_with_options(
            &diff,
            &model,
            ws.as_ref(),
            Some(&cache),
            ViewMode::Source,
            None,
            Some(&pending),
        )
        .expect("cached source build");
        let cached_rendered = build_diff_document_with_options(
            &diff,
            &model,
            ws.as_ref(),
            Some(&cache),
            ViewMode::Rendered,
            None,
            Some(&pending),
        )
        .expect("cached rendered build");
        assert_eq!(ws.reads.load(Ordering::Relaxed), reads_before_reparse);
        assert_eq!(ws.blob_reads.load(Ordering::Relaxed), blobs_before_reparse);
        assert_eq!(cached_source.doc, sync_source.doc);
        assert_eq!(cached_rendered.doc, sync_rendered.doc);
    }

    #[test]
    fn real_workspace_declared_tests_streams_large_stdin_and_caches_results() {
        let root = TempGuard(temp_dir("large-attrs"));
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root.0)
            .status()
            .expect("git init");
        assert!(status.success());

        fs::write(
            root.0.join(".gitattributes"),
            "pkg/nested/*.spec.ts test\npkg/nested/*.fixture.ts -test\n",
        )
        .expect("write gitattributes");

        let mut paths = Vec::with_capacity(3000);
        for i in 0..1000 {
            paths.push(format!("pkg/nested/module_number_{i:04}.spec.ts"));
            paths.push(format!("pkg/nested/module_number_{i:04}.fixture.ts"));
            paths.push(format!("pkg/nested/module_number_{i:04}.plain.ts"));
        }
        let total_stdin_bytes: usize = paths.iter().map(|p| p.len() + 1).sum();
        assert!(total_stdin_bytes > 100 * 1024);

        let ws = real_workspace(&root.0);
        let declared = ws.declared_tests(&paths).expect("declared_tests");
        assert_eq!(declared.len(), 2000);
        assert_eq!(
            declared.get("pkg/nested/module_number_0000.spec.ts"),
            Some(&true)
        );
        assert_eq!(
            declared.get("pkg/nested/module_number_0999.fixture.ts"),
            Some(&false)
        );
        assert!(!declared.contains_key("pkg/nested/module_number_0500.plain.ts"));

        // Overwrite .gitattributes to verify previously queried paths hit the cache while new
        // paths consult git check-attr.
        fs::write(root.0.join(".gitattributes"), "pkg/nested/*.plain.ts test\n")
            .expect("overwrite gitattributes");
        let second = ws
            .declared_tests(&[
                "pkg/nested/module_number_0500.plain.ts".to_owned(),
                "pkg/nested/uncached_new.plain.ts".to_owned(),
            ])
            .expect("cached + uncached declared_tests");
        assert!(!second.contains_key("pkg/nested/module_number_0500.plain.ts"));
        assert_eq!(
            second.get("pkg/nested/uncached_new.plain.ts"),
            Some(&true)
        );
    }

    #[test]
    fn viewport_prioritized_section_highlighter_defers_off_budget_and_matches_full_build() {
        use crate::languages::LanguageMetadata;

        struct TrackingWs {
            files: HashMap<String, String>,
            blobs: HashMap<String, String>,
            blob_batches: Mutex<Vec<Vec<String>>>,
        }

        impl DiffWorkspace for TrackingWs {
            fn resolve(&self, path: &str) -> Option<String> {
                Some(format!("/ws/{path}"))
            }

            fn read(&self, abs_path: &str) -> Option<String> {
                self.files.get(abs_path).cloned()
            }

            fn read_blob(&self, object: &str) -> Option<String> {
                self.blob_batches
                    .lock()
                    .unwrap()
                    .push(vec![object.to_owned()]);
                self.blobs.get(object).cloned()
            }

            fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, Arc<str>>> {
                self.blob_batches.lock().unwrap().push(objects.to_vec());
                let mut out = HashMap::new();
                for obj in objects {
                    if let Some(t) = self.blobs.get(obj) {
                        out.insert(obj.clone(), Arc::from(t.as_str()));
                    }
                }
                Some(out)
            }
        }

        let big_comment = format!("// {}\n", "x".repeat(65_536));
        let file0_old = format!("{big_comment}{big_comment}pub fn zero() -> i32 {{\n    0\n}}\n");
        let file0_new = format!("{big_comment}{big_comment}pub fn zero() -> i32 {{\n    10\n}}\n");

        let mut files_map = HashMap::new();
        let mut blobs_map = HashMap::new();
        let mut diff = String::new();

        let sha0 = format!("{:040x}", 100);
        files_map.insert("/ws/f0.rs".to_owned(), file0_new);
        blobs_map.insert(sha0.clone(), file0_old);
        diff.push_str(&format!(
            "diff --git a/f0.rs b/f0.rs\nindex {sha0}..2222222 100644\n--- a/f0.rs\n+++ b/f0.rs\n@@ -1,5 +1,5 @@\n {big_comment} {big_comment} pub fn zero() -> i32 {{\n-    0\n+    10\n }}\n"
        ));

        for idx in 1..=5 {
            let sha = format!("{:040x}", 100 + idx);
            let old_src = format!("pub fn item_{idx}() -> usize {{\n    {idx}\n}}\n");
            let new_src = format!("pub fn item_{idx}() -> usize {{\n    {}\n}}\n", idx * 10);
            blobs_map.insert(sha.clone(), old_src);
            if idx < 5 {
                files_map.insert(format!("/ws/f{idx}.rs"), new_src);
            } else {
                // File 5 differs on disk so it exercises fragment highlighting and structure.
                files_map.insert(
                    format!("/ws/f{idx}.rs"),
                    "pub fn unrelated() {}\n".to_owned(),
                );
            }
            diff.push_str(&format!(
                "diff --git a/f{idx}.rs b/f{idx}.rs\nindex {sha}..3333333 100644\n--- a/f{idx}.rs\n+++ b/f{idx}.rs\n@@ -1,3 +1,3 @@\n pub fn item_{idx}() -> usize {{\n-    {idx}\n+    {}\n }}\n",
                idx * 10
            ));
        }
        assert!(diff.len() > IN_PLACE_PARSE_BUDGET);

        let ws = Arc::new(TrackingWs {
            files: files_map,
            blobs: blobs_map,
            blob_batches: Mutex::new(Vec::new()),
        });
        let model = parse_diff(&diff).expect("parse diff");
        let sync_built = build_diff_document(&diff, &model, ws.as_ref());
        ws.blob_batches.lock().unwrap().clear();

        let cache = WorkspaceCache::new();
        let pending = PendingParses::new(0);
        pending.set_workspace(Arc::clone(&ws) as Arc<dyn DiffWorkspace>);
        let mut async_built = build_diff_document_with_options(
            &diff,
            &model,
            ws.as_ref(),
            Some(&cache),
            ViewMode::Source,
            None,
            Some(&pending),
        )
        .expect("async startup build");

        // Off-budget sections must not fetch old git blobs before Frame 1, yet verified mappings
        // and non-empty display spans must already be populated.
        assert!(
            ws.blob_batches.lock().unwrap().is_empty(),
            "first section alone exceeds IN_PLACE_PARSE_BUDGET so startup fetches zero blobs"
        );
        for (line_idx, entry) in model.lines.iter().enumerate() {
            if matches!(
                entry.kind,
                DiffLineKind::Ctx | DiffLineKind::Add | DiffLineKind::Del
            ) {
                assert!(
                    !async_built.doc.lines[line_idx].spans.is_empty(),
                    "line {line_idx} must have non-empty Frame-1 spans"
                );
            }
        }
        for idx in 0..5 {
            assert!(async_built.edit.hunks[idx].verified);
        }
        assert!(!async_built.edit.hunks[5].verified);
        assert_eq!(async_built.maps.root_files().len(), 6);

        let highlighter = pending
            .take_bound_section_highlighter()
            .expect("bound section highlighter");
        assert_eq!(highlighter.pending_files(), &[0, 1, 2, 3, 4, 5]);

        // Verify deterministic viewport-outward slot claiming around file 4.
        let mut test_queue = SectionWorkerQueue {
            claimed: vec![false; 6],
            remaining: 6,
            claims_made: 0,
            prefetched_slots: vec![false; 6],
        };
        let mut claim_order = Vec::new();
        let vp_target = model.files[4].header_line + 2;
        loop {
            let (slots, _) = claim_viewport_slots(&mut test_queue, &highlighter, vp_target, 6);
            if slots.is_empty() {
                break;
            }
            claim_order.extend(slots);
        }
        assert_eq!(claim_order, vec![4, 5, 3, 2, 1, 0]);

        let patched_batches: Arc<Mutex<Vec<SectionBatchMsg>>> = Arc::new(Mutex::new(Vec::new()));
        let batches_ref = Arc::clone(&patched_batches);
        let viewport = Arc::new(AtomicUsize::new(vp_target));
        let cancelled = Arc::new(AtomicBool::new(false));
        let handle = start_section_highlight_workers(
            Arc::clone(&highlighter),
            viewport,
            cancelled,
            Box::new(move |msg| {
                batches_ref.lock().unwrap().push(msg);
            }),
        );
        handle.join();

        let drained = std::mem::take(&mut *patched_batches.lock().unwrap());
        assert!(!drained.is_empty());
        assert!(drained.last().unwrap().finished);
        assert_eq!(drained.last().unwrap().completed_files, 6);
        assert!(
            drained
                .iter()
                .take(drained.len() - 1)
                .all(|b| !b.finished)
        );
        for batch in drained {
            apply_completed_sections(&mut async_built.doc, batch.sections);
        }
        assert_eq!(async_built.doc, sync_built.doc);

        // Negative test: a panicking language parser on one section falls back to plain-text
        // highlighting without failing sibling sections.
        struct PanickingLanguage;
        static PANIC_META: LanguageMetadata = LanguageMetadata {
            extensions: &[],
            filenames: &[],
            filename_patterns: &[],
            aliases: &[],
            interpreters: &[],
            signatures: &[],
            shared_extensions: &[],
        };
        impl Language for PanickingLanguage {
            fn id(&self) -> &str {
                "panicking-test"
            }
            fn metadata(&self) -> &LanguageMetadata {
                &PANIC_META
            }
            fn parse_document(&self, _: &str, _: Option<&str>, _: bool) -> Document {
                panic!("simulated parser panic");
            }
            fn highlight_lines(&self, _: &str, _: Option<&str>, _: bool) -> Vec<Line> {
                panic!("simulated highlight panic");
            }
            fn create_highlighter(
                &self,
                _: &str,
                _: Option<&str>,
            ) -> Box<dyn crate::languages::Highlighter> {
                panic!("simulated highlighter constructor panic");
            }
            fn hunk_structure(
                &self,
                _: crate::languages::HunkStructureContext<'_>,
            ) -> Vec<StructureNode> {
                Vec::new()
            }
        }

        let mut mixed_langs = highlighter.languages().to_vec();
        let panic_lang: Arc<dyn Language> = Arc::new(PanickingLanguage);
        mixed_langs[2] = DiffFileLanguages {
            old_language: Arc::clone(&panic_lang),
            new_language: panic_lang,
        };
        let panic_hl = Arc::new(DeferredSectionHighlighter::new(
            Arc::from(diff.as_str()),
            Arc::new(model.clone()),
            mixed_langs,
            Arc::clone(&ws) as Arc<dyn DiffWorkspace>,
            None,
            ViewMode::Source,
            vec![2, 3],
        ));
        let panic_results: Arc<Mutex<Vec<CompletedDiffSection>>> = Arc::new(Mutex::new(Vec::new()));
        let panic_results_ref = Arc::clone(&panic_results);
        let panic_handle = start_section_highlight_workers(
            panic_hl,
            Arc::new(AtomicUsize::new(model.files[2].header_line)),
            Arc::new(AtomicBool::new(false)),
            Box::new(move |msg| {
                panic_results_ref.lock().unwrap().extend(msg.sections);
            }),
        );
        panic_handle.join();
        let completed = panic_results.lock().unwrap();
        assert_eq!(completed.len(), 2);
        let recovered = completed
            .iter()
            .find(|s| s.file_index == 2)
            .expect("recovered section 2");
        assert!(recovered.source_lines.iter().all(|l| !l.spans.is_empty()));
        assert_eq!(recovered.failure.as_deref(), Some("simulated parser panic"));
        let sibling = completed
            .iter()
            .find(|s| s.file_index == 3)
            .expect("healthy section 3");
        assert_eq!(sibling.failure, None);
    }

    #[test]
    fn lazy_columns_bounded_caches_ephemeral_blobs_deferred_flat_structure_and_backpressure() {
        // Lazy TextLines::columns initializes once and shares its table across clones.
        let tl = TextLines::new("a\n漢字b\n");
        let tl_clone = tl.clone();
        assert_eq!(tl.columns().column_of(1, 2), 0);
        assert_eq!(tl.columns().column_of(1, 5), 1);
        assert_eq!(tl.columns().column_of(1, 8), 2);
        assert!(Arc::ptr_eq(tl.columns(), tl_clone.columns()));

        // Root WorkspaceCache caps file entries at MAX_CACHED_SECTION_FILES while updating
        // existing keys and allowing editing overlay caches to hold fresh paths.
        let cache = WorkspaceCache::new();
        for i in 0..(MAX_CACHED_SECTION_FILES + 8) {
            cache.remember_file(
                &format!("/ws/f{i}.rs"),
                WorkspaceFile {
                    file_text: Some(Arc::from("x")),
                    has_utf8_bom: Some(false),
                },
            );
        }
        assert!(cache.file("/ws/f0.rs").is_some());
        assert!(
            cache
                .file(&format!("/ws/f{}.rs", MAX_CACHED_SECTION_FILES - 1))
                .is_some()
        );
        assert!(
            cache
                .file(&format!("/ws/f{}.rs", MAX_CACHED_SECTION_FILES))
                .is_none()
        );
        cache.remember_file(
            "/ws/f0.rs",
            WorkspaceFile {
                file_text: Some(Arc::from("updated")),
                has_utf8_bom: Some(true),
            },
        );
        assert_eq!(
            cache.file("/ws/f0.rs").unwrap().file_text.as_deref(),
            Some("updated")
        );
        let child = cache.editing(["/ws/overlay.rs"]);
        child.remember_file(
            "/ws/overlay.rs",
            WorkspaceFile {
                file_text: Some(Arc::from("edited")),
                has_utf8_bom: Some(false),
            },
        );
        assert_eq!(
            child.file("/ws/overlay.rs").unwrap().file_text.as_deref(),
            Some("edited")
        );
        assert!(cache.file("/ws/overlay.rs").is_none());

        // RealWorkspace resolves in-repo symlinks, rejects directories, serializes concurrent
        // declared_tests lookups, and caps read_blobs cache retention at 256 blobs.
        let root = TempGuard(temp_dir("ephemeral"));
        let init_status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root.0)
            .status()
            .expect("git init");
        assert!(init_status.success());

        fs::write(
            root.0.join(".gitattributes"),
            "sub/a.txt test\nsub/b.txt -test\n",
        )
        .expect("write gitattributes");
        fs::create_dir_all(root.0.join("sub")).expect("mkdir sub");
        fs::write(root.0.join("sub/a.txt"), "alpha\n").expect("write a.txt");
        fs::write(root.0.join("sub/b.txt"), "beta\n").expect("write b.txt");
        std::os::unix::fs::symlink(root.0.join("sub/a.txt"), root.0.join("in_repo_link.txt"))
            .expect("in-repo symlink");

        let blob_count = MAX_BLOB_CACHE_ENTRIES + 10;
        fs::create_dir_all(root.0.join("blobs")).expect("mkdir blobs");
        let mut rel_paths = String::new();
        for i in 0..blob_count {
            let rel = format!("blobs/b{i:03}.txt");
            fs::write(root.0.join(&rel), format!("\u{FEFF}blob {i}\n")).expect("write blob file");
            rel_paths.push_str(&rel);
            rel_paths.push('\n');
        }
        let mut hash_cmd = Command::new("git")
            .args(["hash-object", "-w", "--stdin-paths"])
            .current_dir(&root.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn hash-object");
        hash_cmd
            .stdin
            .take()
            .unwrap()
            .write_all(rel_paths.as_bytes())
            .expect("write stdin paths");
        let hash_out = hash_cmd.wait_with_output().expect("wait hash-object");
        assert!(hash_out.status.success());
        let shas: Vec<String> = String::from_utf8_lossy(&hash_out.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(shas.len(), blob_count);

        let ws = real_workspace(&root.0);
        assert!(ws.resolve("sub").is_none());
        assert!(ws.resolve("sub/a.txt").is_some());
        assert!(ws.resolve("sub/b.txt").is_some());
        let link_abs = ws.resolve("in_repo_link.txt").expect("resolve in-repo symlink");
        assert_eq!(ws.read(&link_abs).as_deref(), Some("alpha\n"));

        thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..4 {
                let ws_ref = &ws;
                handles.push(scope.spawn(move || {
                    ws_ref
                        .declared_tests(&["sub/a.txt".to_owned(), "sub/b.txt".to_owned()])
                        .expect("concurrent declared_tests")
                }));
            }
            for h in handles {
                let attrs = h.join().expect("join declared_tests thread");
                assert_eq!(attrs.get("sub/a.txt"), Some(&true));
                assert_eq!(attrs.get("sub/b.txt"), Some(&false));
            }
        });

        let first_batch = &shas[..MAX_BLOB_CACHE_ENTRIES];
        let fetched = ws.read_blobs(first_batch).expect("read_blobs up to cap");
        assert_eq!(fetched.len(), MAX_BLOB_CACHE_ENTRIES);
        assert_eq!(
            ws.inner.state.lock().unwrap().blob_cache.len(),
            MAX_BLOB_CACHE_ENTRIES
        );
        let overflow_batch = &shas[MAX_BLOB_CACHE_ENTRIES..];
        let overflow_fetched = ws.read_blobs(overflow_batch).expect("read_blobs overflow");
        assert_eq!(overflow_fetched.len(), 10);
        assert_eq!(ws.inner.state.lock().unwrap().blob_cache.len(), 10);
        assert_eq!(ws.blob_has_utf8_bom(&shas[0]), Some(true));
        assert_eq!(ws.blob_has_utf8_bom(&shas[blob_count - 1]), Some(true));
        let refetched = ws
            .read_blobs(&[shas[0].clone(), shas[blob_count - 1].clone()])
            .expect("refetch uncached + cached");
        assert_eq!(refetched.get(&shas[0]).map(Arc::as_ref), Some("blob 0\n"));
        assert_eq!(
            refetched.get(&shas[blob_count - 1]).map(Arc::as_ref),
            Some(format!("blob {}\n", blob_count - 1).as_str())
        );
        assert_eq!(ws.inner.state.lock().unwrap().blob_cache.len(), 11);

        // Large deferred startup builds (> 256 files) defer flat_structure while recording
        // has_verified_lines across verified workspace mappings.
        struct MemWs {
            files: HashMap<String, String>,
            blobs: HashMap<String, String>,
        }
        impl DiffWorkspace for MemWs {
            fn resolve(&self, path: &str) -> Option<String> {
                Some(format!("/mem/{path}"))
            }
            fn read(&self, abs_path: &str) -> Option<String> {
                self.files.get(abs_path).cloned()
            }
            fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, Arc<str>>> {
                let mut out = HashMap::new();
                for obj in objects {
                    if let Some(t) = self.blobs.get(obj) {
                        out.insert(obj.clone(), Arc::from(t.as_str()));
                    }
                }
                Some(out)
            }
        }

        let file_total = MAX_EAGER_FLAT_STRUCTURE_FILES + 4;
        let mut mem_files = HashMap::with_capacity(file_total);
        let mut mem_blobs = HashMap::with_capacity(file_total);
        let mut large_diff = String::new();
        for i in 0..file_total {
            let sha = format!("{:040x}", 10_000 + i);
            mem_blobs.insert(sha.clone(), format!("pub fn old_{i}() {{}}\n"));
            mem_files.insert(format!("/mem/f{i:03}.rs"), format!("pub fn new_{i}() {{}}\n"));
            large_diff.push_str(&format!(
                "diff --git a/f{i:03}.rs b/f{i:03}.rs\nindex {sha}..4444444 100644\n--- a/f{i:03}.rs\n+++ b/f{i:03}.rs\n@@ -1 +1 @@\n-pub fn old_{i}() {{}}\n+pub fn new_{i}() {{}}\n"
            ));
        }
        let mem_ws = Arc::new(MemWs {
            files: mem_files,
            blobs: mem_blobs,
        });
        let large_model = parse_diff(&large_diff).expect("parse large diff");
        let sync_large = build_diff_document(&large_diff, &large_model, mem_ws.as_ref());
        assert!(!sync_large.doc.flat_structure.is_empty());
        assert!(sync_large.edit.has_verified_lines);

        let pending_large = PendingParses::new(0);
        let deferred_large = build_diff_document_with_options(
            &large_diff,
            &large_model,
            mem_ws.as_ref(),
            None,
            ViewMode::Source,
            None,
            Some(&pending_large),
        )
        .expect("deferred large build");
        assert_eq!(deferred_large.doc.structure.len(), file_total);
        assert!(deferred_large.doc.flat_structure.is_empty());
        assert!(deferred_large.edit.has_verified_lines);

        // RAII backpressure caps unapplied in-flight sections to MAX_IN_FLIGHT_SECTIONS and
        // releases workers when permits drop or when the handle is cancelled.
        let bp_files: Vec<usize> = (0..80).collect();
        let bp_hl = Arc::new(DeferredSectionHighlighter::new(
            Arc::from(large_diff.as_str()),
            Arc::new(large_model),
            sync_large.edit.languages.clone(),
            Arc::clone(&mem_ws) as Arc<dyn DiffWorkspace>,
            None,
            ViewMode::Source,
            bp_files,
        ));

        let (tx, rx) = mpsc::channel();
        let handle = start_section_highlight_workers(
            Arc::clone(&bp_hl),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            Box::new(move |msg| {
                let _ = tx.send(msg);
            }),
        );
        let mut held = Vec::new();
        let mut held_sections = 0usize;
        while held_sections < MAX_IN_FLIGHT_SECTIONS {
            let msg = rx.recv().expect("receive batch up to backpressure cap");
            held_sections += msg.sections.len();
            held.push(msg);
        }
        assert!(held_sections < 80);
        assert_eq!(*handle.backpressure.0.lock().unwrap(), held_sections);
        drop(held);

        let mut total_received = held_sections;
        while let Ok(msg) = rx.recv() {
            let done = msg.finished;
            total_received += msg.sections.len();
            drop(msg);
            if done {
                break;
            }
        }
        let backpressure = Arc::clone(&handle.backpressure);
        handle.join();
        assert_eq!(total_received, 80);
        assert_eq!(*backpressure.0.lock().unwrap(), 0);

        let (tx2, rx2) = mpsc::channel();
        let handle2 = start_section_highlight_workers(
            bp_hl,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            Box::new(move |msg| {
                let _ = tx2.send(msg);
            }),
        );
        let mut held2 = Vec::new();
        let mut held2_sections = 0usize;
        while held2_sections < MAX_IN_FLIGHT_SECTIONS {
            let msg = rx2.recv().expect("receive batch before cancel");
            held2_sections += msg.sections.len();
            held2.push(msg);
        }
        assert!(held2_sections < 80);
        handle2.cancel();
        handle2.join();
        drop(held2);
    }

    #[test]
    fn pending_parses_unfinished_tracking_partial_rendered_diff_and_concurrent_arc_blobs() {
        struct CountingRenderWs {
            files: HashMap<String, String>,
            blobs: HashMap<String, String>,
            file_reads: Mutex<Vec<String>>,
            blob_reads: Mutex<Vec<String>>,
        }

        impl DiffWorkspace for CountingRenderWs {
            fn resolve(&self, path: &str) -> Option<String> {
                Some(format!("/ws/{path}"))
            }

            fn read(&self, abs_path: &str) -> Option<String> {
                self.file_reads.lock().unwrap().push(abs_path.to_owned());
                self.files.get(abs_path).cloned()
            }

            fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, Arc<str>>> {
                self.blob_reads.lock().unwrap().extend_from_slice(objects);
                let mut out = HashMap::new();
                for obj in objects {
                    if let Some(t) = self.blobs.get(obj) {
                        out.insert(obj.clone(), Arc::from(t.as_str()));
                    }
                }
                Some(out)
            }
        }

        let rs_sha = format!("{:040x}", 901);
        let md_sha = format!("{:040x}", 902);
        let rs_old = "pub fn alpha() -> i32 {\n    1\n}\n";
        let rs_new = "pub fn alpha() -> i32 {\n    2\n}\n";
        let md_old = "# Guide\n\nOld *italic* line.\n";
        let md_new = "# Guide\n\nNew **bold** line.\n";
        let diff = format!(
            "\
diff --git a/alpha.rs b/alpha.rs
index {rs_sha}..2222222 100644
--- a/alpha.rs
+++ b/alpha.rs
@@ -1,3 +1,3 @@
 pub fn alpha() -> i32 {{
-    1
+    2
 }}
diff --git a/guide.md b/guide.md
index {md_sha}..3333333 100644
--- a/guide.md
+++ b/guide.md
@@ -1,3 +1,3 @@
 # Guide
 
-Old *italic* line.
+New **bold** line.
"
        );

        let mut files = HashMap::new();
        files.insert("/ws/alpha.rs".to_owned(), rs_new.to_owned());
        files.insert("/ws/guide.md".to_owned(), md_new.to_owned());
        let mut blobs = HashMap::new();
        blobs.insert(rs_sha.clone(), rs_old.to_owned());
        blobs.insert(md_sha.clone(), md_old.to_owned());
        let ws = Arc::new(CountingRenderWs {
            files,
            blobs,
            file_reads: Mutex::new(Vec::new()),
            blob_reads: Mutex::new(Vec::new()),
        });

        let model = parse_diff(&diff).expect("parse diff");
        let langs = diff_languages(&diff, &model, ws.as_ref());
        let full_rendered = build_diff_document_with_options(
            &diff,
            &model,
            ws.as_ref(),
            None,
            ViewMode::Rendered,
            Some(&langs),
            None,
        )
        .expect("full rendered");

        // Budget allows alpha.rs + its old blob synchronously while deferring guide.md.
        let rs_budget = rs_new.chars().count() + rs_old.chars().count();
        let pending = PendingParses::new(rs_budget);
        let mut built = build_diff_document_with_options(
            &diff,
            &model,
            ws.as_ref(),
            None,
            ViewMode::Source,
            Some(&langs),
            Some(&pending),
        )
        .expect("partial budget build");

        let rs_key = new_file_key("/ws/alpha.rs", langs[0].new_language.id());
        let md_key = new_file_key("/ws/guide.md", langs[1].new_language.id());
        assert!(!pending.waiting(&rs_key));
        assert!(pending.waiting(&md_key));
        assert!(!pending.is_file_unfinished(0));
        assert!(pending.is_file_unfinished(1));

        let hl = pending
            .take_section_highlighter(Arc::clone(&ws) as Arc<dyn DiffWorkspace>)
            .expect("highlighter for guide.md");
        assert_eq!(hl.pending_files(), &[1]);
        // waiting() and is_file_unfinished() remain exact after take_section_highlighter even
        // without a caller-supplied WorkspaceCache.
        assert!(!pending.waiting(&rs_key));
        assert!(pending.waiting(&md_key));
        assert!(!pending.is_file_unfinished(0));
        assert!(pending.is_file_unfinished(1));

        // While the only renderable file (guide.md) is still unfinished, rendering returns O(1)
        // clone of source with zero workspace reads, preserving alpha.rs's highlighting & defs.
        ws.file_reads.lock().unwrap().clear();
        ws.blob_reads.lock().unwrap().clear();
        let fast_while_pending = render_diff_document_from_source(
            &built.doc,
            &model,
            ws.as_ref(),
            None,
            &langs,
            Some(&pending),
        )
        .expect("render while md unfinished");
        assert_eq!(fast_while_pending, built.doc);
        assert!(ws.file_reads.lock().unwrap().is_empty());
        assert!(ws.blob_reads.lock().unwrap().is_empty());
        assert!(fast_while_pending.definitions.contains_key("alpha"));

        // Completing and applying guide.md clears its unfinished bit; subsequent uncached render
        // re-renders ONLY guide.md without re-reading alpha.rs or alpha.rs's old blob, and
        // matches a full ViewMode::Rendered build identically.
        let completed_md = hl.highlight_section(1, None);
        apply_completed_sections(&mut built.doc, vec![completed_md]);
        assert!(!pending.is_file_unfinished(1));

        ws.file_reads.lock().unwrap().clear();
        ws.blob_reads.lock().unwrap().clear();
        let rendered = render_diff_document_from_source(
            &built.doc,
            &model,
            ws.as_ref(),
            None,
            &langs,
            Some(&pending),
        )
        .expect("partial render after md completed");
        assert_eq!(*ws.file_reads.lock().unwrap(), vec!["/ws/guide.md".to_owned()]);
        assert_eq!(*ws.blob_reads.lock().unwrap(), vec![md_sha]);
        assert_eq!(rendered, full_rendered.doc);

        pending.settle();
        assert!(!pending.waiting(&md_key));
        assert!(!pending.is_file_unfinished(1));

        // Out-of-bounds or mismatched-length CompletedDiffSection entries are ignored cleanly
        // without corrupting structure, definitions, or unfinished_tracker.
        let untouched_before = built.doc.clone();
        let bad_tracker = Arc::new(Mutex::new([1usize].into_iter().collect::<HashSet<_>>()));
        apply_completed_sections(
            &mut built.doc,
            vec![
                CompletedDiffSection {
                    file_index: 1,
                    header_line: 5,
                    end_line: 3,
                    source_lines: vec![Line::plain("bad")],
                    rendered_lines: None,
                    node: StructureNode {
                        kind: StructureKind::Section,
                        label: "corrupt".to_owned(),
                        name: None,
                        name_offset: None,
                        start_line: 0,
                        end_line: 0,
                        start_col: 0,
                        end_col: 0,
                        start_offset: 0,
                        end_offset: 0,
                        depth: 0,
                        children: Vec::new(),
                        meta: None,
                        ast_kinds: Vec::new(),
                    },
                    definitions: HashMap::new(),
                    failure: None,
                    unfinished_tracker: Some(Arc::clone(&bad_tracker)),
                },
                CompletedDiffSection {
                    file_index: 1,
                    header_line: model.files[1].header_line,
                    end_line: model.files[1].end_line,
                    source_lines: vec![Line::plain("short")],
                    rendered_lines: None,
                    node: untouched_before.structure[1].clone(),
                    definitions: HashMap::new(),
                    failure: None,
                    unfinished_tracker: Some(Arc::clone(&bad_tracker)),
                },
            ],
        );
        assert_eq!(built.doc, untouched_before);
        assert!(bad_tracker.lock().unwrap().contains(&1));

        // ViewMode::Rendered cache entries in WorkspaceCache evict prior diff revisions instead
        // of accumulating unbounded SectionCacheKeys across edits.
        let bounded_cache = WorkspaceCache::new();
        let _ = render_diff_document_from_source(
            &built.doc,
            &model,
            ws.as_ref(),
            Some(&bounded_cache),
            &langs,
            None,
        )
        .expect("render rev 1");
        assert_eq!(bounded_cache.sections_for_mode(ViewMode::Rendered).len(), 1);
        let diff_rev2 = diff.replace("+New **bold** line.", "+Updated **bold** line.");
        let model_rev2 = parse_diff(&diff_rev2).expect("parse rev 2");
        let built_rev2 = build_diff_document_with_options(
            &diff_rev2,
            &model_rev2,
            ws.as_ref(),
            Some(&bounded_cache),
            ViewMode::Source,
            Some(&langs),
            None,
        )
        .expect("build rev 2");
        let _ = render_diff_document_from_source(
            &built_rev2.doc,
            &model_rev2,
            ws.as_ref(),
            Some(&bounded_cache),
            &langs,
            None,
        )
        .expect("render rev 2");
        assert_eq!(
            bounded_cache.sections_for_mode(ViewMode::Rendered).len(),
            1,
            "prior diff revision's ViewMode::Rendered SectionCacheKey must be evicted"
        );

        // Negative fallback: mismatched source document falls back to full build.
        let empty_source = Document {
            text: Arc::clone(&built.doc.text),
            lines: Vec::new(),
            structure: Vec::new(),
            flat_structure: Vec::new(),
            definitions: HashMap::new(),
        };
        let fallback_rendered = render_diff_document_from_source(
            &empty_source,
            &model,
            ws.as_ref(),
            None,
            &langs,
            None,
        )
        .expect("fallback render");
        assert_eq!(fallback_rendered, full_rendered.doc);

        // Concurrent RealWorkspace::read_blobs calls share Arc<str> allocations under blob_io_lock.
        let repo = TempGuard(temp_dir("concurrent-blobs"));
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo.0)
                .status()
                .expect("git init")
                .success()
        );
        fs::write(repo.0.join("x.txt"), "shared blob payload\n").expect("write x.txt");
        let sha_out = Command::new("git")
            .args(["hash-object", "-w", "x.txt"])
            .current_dir(&repo.0)
            .output()
            .expect("hash-object");
        assert!(sha_out.status.success());
        let valid_sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_owned();
        let missing_sha = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_owned();
        let real_ws = real_workspace(&repo.0);
        let results: Vec<HashMap<String, Arc<str>>> = thread::scope(|scope| {
            let mut threads = Vec::new();
            for _ in 0..4 {
                let ws_ref = &real_ws;
                let req = vec![valid_sha.clone(), missing_sha.clone()];
                threads.push(scope.spawn(move || ws_ref.read_blobs(&req).expect("read_blobs")));
            }
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let first_arc = results[0].get(&valid_sha).expect("loaded valid sha");
        assert_eq!(first_arc.as_ref(), "shared blob payload\n");
        for map in &results {
            assert!(!map.contains_key(&missing_sha));
            assert!(Arc::ptr_eq(first_arc, map.get(&valid_sha).unwrap()));
        }
    }
}
