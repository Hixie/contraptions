use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use regex::Regex;

pub use crate::model::{
    BLAME_WIDTH, BlameLine, BlameRequest, BlameTarget, FileBlameRequest, blame_key,
};

struct CancelState {
    cancelled: bool,
    pids: Vec<u32>,
}

/// Push-based cancellation token that terminates active `git` child processes immediately.
#[derive(Clone)]
pub struct BlameCancel {
    state: Arc<Mutex<CancelState>>,
}

impl Default for BlameCancel {
    fn default() -> Self {
        Self::new()
    }
}

impl BlameCancel {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(CancelState {
                cancelled: false,
                pids: Vec::new(),
            })),
        }
    }

    pub fn never() -> Self {
        Self::new()
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.lock().map_or(false, |s| s.cancelled)
    }

    pub fn cancel(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.cancelled = true;
            for &pid in &s.pids {
                if let Ok(raw_pid) = i32::try_from(pid) {
                    unsafe {
                        libc::kill(raw_pid, libc::SIGTERM);
                    }
                }
            }
        }
    }

    fn register_pid(&self, pid: u32) -> bool {
        let Ok(mut s) = self.state.lock() else {
            return false;
        };
        if s.cancelled {
            if let Ok(raw_pid) = i32::try_from(pid) {
                unsafe {
                    libc::kill(raw_pid, libc::SIGTERM);
                }
            }
            return false;
        }
        s.pids.push(pid);
        true
    }

    fn unregister_pid(&self, pid: u32) {
        if let Ok(mut s) = self.state.lock() {
            s.pids.retain(|&p| p != pid);
        }
    }
}

/// Snapshot of the current process environment as UTF-8 key-value pairs.
pub fn current_env_map() -> HashMap<String, String> {
    std::env::vars().collect()
}

/// Strip repository-pinning git environment variables except `GIT_CONFIG*`.
pub fn repository_independent_env(
    env: &HashMap<String, String>,
) -> Result<HashMap<String, String>, String> {
    let cancel = BlameCancel::never();
    let listed = run_git(
        &["rev-parse", "--local-env-vars"],
        None,
        env,
        None,
        true,
        &cancel,
    )?;
    without_local_variables(env, &listed)
}

/// Build the git environment for repository queries originating from `start`.
pub fn repository_env(
    env: &HashMap<String, String>,
    start: &str,
) -> Result<HashMap<String, String>, String> {
    let cancel = BlameCancel::never();
    let listed = run_git(
        &["rev-parse", "--local-env-vars"],
        None,
        env,
        None,
        true,
        &cancel,
    )?;
    let mut independent = without_local_variables(env, &listed)?;
    let probe_args = ["rev-parse", "--absolute-git-dir", "--show-toplevel"];
    let named = run_git(&probe_args, Some(start), env, None, false, &cancel)?;
    let found = run_git(&probe_args, Some(start), &independent, None, false, &cancel)?;
    if !named.success || found.stdout == named.stdout {
        return Ok(independent);
    }
    let mut lines = named.stdout.split('\n');
    let git_dir = lines.next().unwrap_or("").to_owned();
    let work_tree = lines.next().unwrap_or("").to_owned();
    independent.insert("GIT_DIR".to_owned(), git_dir);
    independent.insert("GIT_WORK_TREE".to_owned(), work_tree);
    Ok(independent)
}

fn without_local_variables(
    env: &HashMap<String, String>,
    listed: &GitRunOutput,
) -> Result<HashMap<String, String>, String> {
    if !listed.success {
        return Err(format!(
            "git rev-parse --local-env-vars failed: {}",
            listed.stderr.trim()
        ));
    }
    let local: HashSet<&str> = listed.stdout.split('\n').collect();
    Ok(env
        .iter()
        .filter(|(name, _)| !local.contains(name.as_str()) || name.starts_with("GIT_CONFIG"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect())
}

/// Runner contract for resolving file or commit blame requests.
pub trait BlameRunner: Send + Sync {
    fn run_cancellable(
        &self,
        request: &BlameRequest,
        cancel: &BlameCancel,
    ) -> Result<Vec<BlameLine>, String>;

    fn run(&self, request: &BlameRequest) -> Result<Vec<BlameLine>, String> {
        self.run_cancellable(request, &BlameCancel::never())
    }
}

impl<F> BlameRunner for F
where
    F: Fn(&BlameRequest, &BlameCancel) -> Result<Vec<BlameLine>, String> + Send + Sync,
{
    fn run_cancellable(
        &self,
        request: &BlameRequest,
        cancel: &BlameCancel,
    ) -> Result<Vec<BlameLine>, String> {
        (self)(request, cancel)
    }
}

/// Git-backed blame runner that resolves each directory's GitHub repository page once.
pub struct GitBlameRunner {
    initial_env: HashMap<String, String>,
    start: String,
    repo_env: Mutex<Option<HashMap<String, String>>>,
    pages: Mutex<HashMap<String, Option<String>>>,
}

impl GitBlameRunner {
    pub fn run(&self, request: &BlameRequest) -> Result<Vec<BlameLine>, String> {
        BlameRunner::run(self, request)
    }

    pub fn run_cancellable(
        &self,
        request: &BlameRequest,
        cancel: &BlameCancel,
    ) -> Result<Vec<BlameLine>, String> {
        BlameRunner::run_cancellable(self, request, cancel)
    }

    fn resolved_env(&self) -> Result<HashMap<String, String>, String> {
        if let Ok(guard) = self.repo_env.lock()
            && let Some(ref existing) = *guard
        {
            return Ok(existing.clone());
        }
        let computed = repository_env(&self.initial_env, &self.start)?;
        if let Ok(mut guard) = self.repo_env.lock() {
            *guard = Some(computed.clone());
        }
        Ok(computed)
    }

    fn page_for(
        &self,
        cwd: &str,
        env: &HashMap<String, String>,
        cancel: &BlameCancel,
    ) -> Result<Option<String>, String> {
        if let Ok(guard) = self.pages.lock()
            && let Some(cached) = guard.get(cwd)
        {
            return Ok(cached.clone());
        }
        let page = github_page(cwd, env, cancel)?;
        if !cancel.is_cancelled()
            && let Ok(mut guard) = self.pages.lock()
        {
            guard.insert(cwd.to_owned(), page.clone());
        }
        Ok(page)
    }
}

impl BlameRunner for GitBlameRunner {
    fn run_cancellable(
        &self,
        request: &BlameRequest,
        cancel: &BlameCancel,
    ) -> Result<Vec<BlameLine>, String> {
        if cancel.is_cancelled() {
            return Err("Blame cancelled".to_owned());
        }
        let env = self.resolved_env()?;
        let cwd = match request {
            BlameRequest::File(f) => f.cwd.as_str(),
            BlameRequest::Commit { cwd, .. } => cwd.as_str(),
        };
        let mut lines = run_blame_git(request, &env, cancel)?;
        let url = self.page_for(cwd, &env, cancel)?;
        if let Some(base_url) = url {
            for line in &mut lines {
                if !is_uncommitted(line) {
                    line.url = Some(format!("{base_url}/commit/{}", line.commit));
                }
            }
        }
        Ok(lines)
    }
}

/// Construct a `GitBlameRunner` inheriting the current environment and working directory.
pub fn blame_runner() -> GitBlameRunner {
    let start = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned());
    blame_runner_with_env(current_env_map(), start)
}

/// Construct a `GitBlameRunner` from an explicit starting environment and directory.
pub fn blame_runner_with_env(
    env: HashMap<String, String>,
    start: impl Into<String>,
) -> GitBlameRunner {
    GitBlameRunner {
        initial_env: env,
        start: start.into(),
        repo_env: Mutex::new(None),
        pages: Mutex::new(HashMap::new()),
    }
}

fn run_blame_git(
    request: &BlameRequest,
    env: &HashMap<String, String>,
    cancel: &BlameCancel,
) -> Result<Vec<BlameLine>, String> {
    match request {
        BlameRequest::Commit { cwd, rev } => {
            let rev_spec = format!("{rev}^{{commit}}");
            let args = [
                "show",
                "--no-patch",
                "--no-show-signature",
                "--format=%H%n%at%n%aN",
                rev_spec.as_str(),
                "--",
            ];
            let out = run_git(&args, Some(cwd), env, None, true, cancel)?;
            if !out.success {
                let msg = out.stderr.trim().lines().next().unwrap_or("");
                return Err(if msg.is_empty() {
                    "git show failed".to_owned()
                } else {
                    msg.to_owned()
                });
            }
            Ok(vec![parse_commit_line(&out.stdout)?])
        }
        BlameRequest::File(f) => {
            if let Some(ref obj) = f.object {
                let Some(ref rev) = f.rev else {
                    return Err("No revision to find an object at".to_owned());
                };
                let spec = format!("{rev}:./{}", f.path);
                let found = git_output(
                    &f.cwd,
                    &["rev-parse", "--verify", "--quiet", &spec],
                    env,
                    cancel,
                )?;
                if !found.starts_with(obj) {
                    return Ok(Vec::new());
                }
            }
            let mut args: Vec<&str> = vec!["blame", "--porcelain"];
            if f.contents.is_some() {
                args.push("--contents");
                args.push("-");
            }
            if let Some(ref rev) = f.rev {
                args.push(rev);
            }
            args.push("--");
            args.push(&f.path);

            let out = run_git(
                &args,
                Some(&f.cwd),
                env,
                f.contents.as_deref(),
                true,
                cancel,
            )?;
            if !out.success {
                let msg = out.stderr.trim().lines().next().unwrap_or("");
                return Err(if msg.is_empty() {
                    "git blame failed".to_owned()
                } else {
                    msg.to_owned()
                });
            }
            parse_blame_porcelain(&out.stdout)
        }
    }
}

struct GitRunOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

fn run_git(
    args: &[&str],
    cwd: Option<&str>,
    env: &HashMap<String, String>,
    input: Option<&[u8]>,
    capture_stderr: bool,
    cancel: &BlameCancel,
) -> Result<GitRunOutput, String> {
    if cancel.is_cancelled() {
        return Err("Blame cancelled".to_owned());
    }
    let mut cmd = Command::new("git");
    cmd.args(args)
        .env_clear()
        .envs(env)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(if capture_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    let mut child = cmd.spawn().map_err(|e| format!("Failed to spawn git: {e}"))?;
    let pid = child.id();
    if !cancel.register_pid(pid) {
        let _ = child.wait();
        return Err("Blame cancelled".to_owned());
    }

    let mut stdin_pipe = child.stdin.take();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let (stdout_bytes, stderr_bytes) = std::thread::scope(|s| {
        let writer = s.spawn(move || {
            if let (Some(mut pipe), Some(bytes)) = (stdin_pipe.take(), input) {
                let mut offset = 0usize;
                while offset < bytes.len() {
                    match pipe.write(&bytes[offset..]) {
                        Ok(0) => break,
                        Ok(n) => offset += n,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == ErrorKind::BrokenPipe => break,
                        Err(_) => break,
                    }
                }
            }
        });
        let err_reader = s.spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stderr_pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });
        let mut out_buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut out_buf);
        }
        let _ = writer.join();
        let err_buf = err_reader.join().unwrap_or_default();
        (out_buf, err_buf)
    });

    cancel.unregister_pid(pid);
    let status = child.wait().map_err(|e| e.to_string())?;
    if cancel.is_cancelled() {
        return Err("Blame cancelled".to_owned());
    }
    Ok(GitRunOutput {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}

fn git_output(
    cwd: &str,
    args: &[&str],
    env: &HashMap<String, String>,
    cancel: &BlameCancel,
) -> Result<String, String> {
    let out = run_git(args, Some(cwd), env, None, false, cancel)?;
    Ok(if out.success { out.stdout } else { String::new() })
}

fn remote_config_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\Aremote\.(.+)\.url ([^\n]*)\z").expect("remote config regex"))
}

fn github_page(
    cwd: &str,
    env: &HashMap<String, String>,
    cancel: &BlameCancel,
) -> Result<Option<String>, String> {
    let fetched = git_output(cwd, &["ls-remote", "--get-url"], env, cancel)?;
    let configured = git_output(
        cwd,
        &["config", "--get-regexp", r"^remote\..*\.url$"],
        env,
        cancel,
    )?;

    let mut origin = Vec::new();
    let mut others = Vec::new();
    for line in configured.split('\n') {
        if let Some(caps) = remote_config_re().captures(line) {
            let name = &caps[1];
            let url = caps[2].to_owned();
            if name == "origin" {
                origin.push(url);
            } else {
                others.push(url);
            }
        }
    }

    if let Some(page) = github_repository_page(fetched.trim()) {
        return Ok(Some(page));
    }
    for url in origin.into_iter().chain(others) {
        if let Some(page) = github_repository_page(&url) {
            return Ok(Some(page));
        }
    }
    Ok(None)
}

fn commit_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A([0-9a-f]{40}|[0-9a-f]{64})\n(\d+)\n([^\n]*)\n\z")
            .expect("commit line regex")
    })
}

/// Parse `git show --no-patch --format=%H%n%at%n%aN` output into a single `BlameLine`.
pub fn parse_commit_line(output: &str) -> Result<BlameLine, String> {
    let Some(caps) = commit_line_re().captures(output) else {
        return Err(format!("Unexpected git show output: {output}"));
    };
    let time = caps[2]
        .parse::<i64>()
        .map_err(|_| format!("Unexpected git show output: {output}"))?;
    Ok(BlameLine {
        commit: caps[1].to_owned(),
        author: caps[3].to_owned(),
        time,
        text: String::new(),
        url: None,
    })
}

fn github_remote_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\A(?:(?:https?|ssh|git)://(?:[^@/]+@)?github\.com(?::[0-9]+)?/|[^@/:]+@github\.com:)([0-9A-Za-z._-]+)/([0-9A-Za-z._-]+?)(?:\.git)?/?\z",
        )
        .expect("github remote regex")
    })
}

/// Derive the canonical `https://github.com/owner/repo` URL for a GitHub remote URL.
pub fn github_repository_page(remote: &str) -> Option<String> {
    let caps = github_remote_re().captures(remote)?;
    Some(format!("https://github.com/{}/{}", &caps[1], &caps[2]))
}

fn porcelain_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A([0-9a-f]{40,64}) \d+ (\d+)").expect("porcelain header"))
}

/// Parse `git blame --porcelain` output into one `BlameLine` per line of the file.
pub fn parse_blame_porcelain(output: &str) -> Result<Vec<BlameLine>, String> {
    let mut commits: HashMap<String, (String, i64)> = HashMap::new();
    let mut slots: Vec<Option<BlameLine>> = Vec::new();
    let rows: Vec<&str> = output.split('\n').collect();
    let mut i = 0usize;
    while i < rows.len() && !rows[i].is_empty() {
        let Some(caps) = porcelain_header_re().captures(rows[i]) else {
            return Err(format!("Unexpected git blame line: {}", rows[i]));
        };
        let commit = caps[1].to_owned();
        let line_1based = caps[2]
            .parse::<usize>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| format!("Unexpected git blame line: {}", rows[i]))?;
        let final_line = line_1based - 1;
        let (mut author, mut time) = commits
            .get(&commit)
            .cloned()
            .unwrap_or_else(|| (String::new(), 0));
        i += 1;
        while i < rows.len() && !rows[i].starts_with('\t') {
            let (key, value) = match rows[i].find(' ') {
                Some(space) => (&rows[i][..space], &rows[i][space + 1..]),
                None => (rows[i], ""),
            };
            if key == "author" {
                author = value.to_owned();
            } else if key == "author-time" {
                time = value.parse::<i64>().unwrap_or(0);
            }
            i += 1;
        }
        if i >= rows.len() {
            return Err("Truncated git blame output".to_owned());
        }
        commits.insert(commit.clone(), (author.clone(), time));
        let text = rows[i][1..].to_owned();
        if final_line >= slots.len() {
            slots.resize(final_line + 1, None);
        }
        slots[final_line] = Some(BlameLine {
            commit,
            author,
            time,
            text,
            url: None,
        });
        i += 1;
    }

    let mut out = Vec::with_capacity(slots.len());
    for slot in slots {
        out.push(slot.ok_or_else(|| "Incomplete git blame line table".to_owned())?);
    }
    Ok(out)
}

const AGE_UNITS: &[(&str, f64)] = &[
    ("s", 1.0),
    ("m", 60.0),
    ("h", 60.0 * 60.0),
    ("d", 24.0 * 60.0 * 60.0),
    ("y", 365.0 * 24.0 * 60.0 * 60.0),
];

/// Compact relative age of `time_secs` (seconds since epoch) before `now_ms` (milliseconds).
pub fn blame_age(time_secs: i64, now_ms: i64) -> String {
    let age = (now_ms as f64 / 1000.0 - time_secs as f64).max(0.0);
    let mut unit = AGE_UNITS[0];
    let mut count = age.round();
    for &next in &AGE_UNITS[1..] {
        if count < next.1 / unit.1 {
            break;
        }
        unit = next;
        count = (age / unit.1).round();
    }
    format!("{}{}", count as i64, unit.0)
}

/// Blame-column label for `line` at `now_ms` (milliseconds since epoch).
pub fn blame_label(line: &BlameLine, now_ms: i64) -> String {
    if is_uncommitted(line) {
        return "uncommitted".to_owned();
    }
    format!("{:>4} {}", blame_age(line.time, now_ms), line.author)
}

fn is_uncommitted(line: &BlameLine) -> bool {
    !line.commit.is_empty() && line.commit.bytes().all(|b| b == b'0')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    const NOW_MS: i64 = 1_792_576_800_000;

    struct TempRepo {
        root: String,
    }

    impl TempRepo {
        fn init(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let raw = std::env::temp_dir().join(format!(
                "hixide-blame-test-{tag}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&raw).unwrap();
            let canonical = fs::canonicalize(&raw).unwrap();
            let root = canonical.to_string_lossy().into_owned();
            let repo = Self { root };
            repo.git(&["init", "-q"], &[]);
            fs::write(
                format!("{}/f.ts", repo.root),
                "const a = 1;\nconst b = 2;\nconst c = 3;\n",
            )
            .unwrap();
            repo.commit("Alice", "2025-03-04T10:00:00+00:00");
            fs::write(
                format!("{}/f.ts", repo.root),
                "const a = 1;\nconst b = 20;\nconst c = 3;\n",
            )
            .unwrap();
            repo.commit("Bob", "2026-05-06T10:00:00+00:00");
            repo
        }

        fn git(&self, args: &[&str], extra_env: &[(&str, &str)]) -> String {
            let mut cmd = Command::new("git");
            cmd.current_dir(&self.root)
                .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1");
            for &(k, v) in extra_env {
                cmd.env(k, v);
            }
            let out = cmd.output().expect("git test command");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        }

        fn commit(&self, author: &str, date: &str) {
            let email = format!("{}@example.com", author.to_ascii_lowercase());
            self.git(&["add", "f.ts"], &[]);
            self.git(
                &["commit", "-q", "-m", &format!("by {author}")],
                &[
                    ("GIT_AUTHOR_NAME", author),
                    ("GIT_AUTHOR_EMAIL", &email),
                    ("GIT_AUTHOR_DATE", date),
                    ("GIT_COMMITTER_NAME", author),
                    ("GIT_COMMITTER_EMAIL", &email),
                    ("GIT_COMMITTER_DATE", date),
                ],
            );
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn porcelain_commit_line_age_label_and_github_urls() {
        let alice = "a".repeat(40);
        let bob = "b".repeat(40);
        let porcelain = format!(
            "{alice} 1 1 1\nauthor Alice Example\nauthor-time 1767312000\nfilename f.ts\n\tone\n\
             {bob} 2 2 1\nauthor Bob\nauthor-time 1767312000\nfilename f.ts\n\ttwo\n\
             {alice} 3 3\n\tthree\n"
        );
        let parsed = parse_blame_porcelain(&porcelain).expect("parse porcelain");
        assert_eq!(parsed.len(), 3);
        assert_eq!(
            (parsed[0].author.as_str(), parsed[0].text.as_str()),
            ("Alice Example", "one")
        );
        assert_eq!(
            (parsed[1].author.as_str(), parsed[1].text.as_str()),
            ("Bob", "two")
        );
        assert_eq!(
            (parsed[2].author.as_str(), parsed[2].text.as_str(), parsed[2].time),
            ("Alice Example", "three", 1_767_312_000)
        );
        assert!(parse_blame_porcelain("fatal: no such path\n").is_err());
        assert!(parse_blame_porcelain(&format!("{alice} 1 1 1\nauthor A")).is_err());

        let commit = parse_commit_line(&format!("{bob}\n1767312000\nBob Example\n")).unwrap();
        assert_eq!(commit.author, "Bob Example");
        assert_eq!(commit.time, 1_767_312_000);
        assert!(parse_commit_line(&format!("{bob}\nBob\n1767312000\n")).is_err());

        let ago = |ms: i64| blame_age(NOW_MS / 1000, NOW_MS + ms);
        assert_eq!(ago(0), "0s");
        assert_eq!(ago(30_000), "30s");
        assert_eq!(ago(59_600), "1m");
        assert_eq!(ago(90_000), "2m");
        assert_eq!(ago(3 * 86_400_000), "3d");
        assert_eq!(ago(596 * 86_400_000), "2y");
        assert_eq!(blame_age(NOW_MS / 1000 + 100, NOW_MS), "0s");

        let sample = BlameLine {
            commit: alice,
            author: "Alice".to_owned(),
            time: NOW_MS / 1000 - 3 * 86_400,
            text: String::new(),
            url: None,
        };
        assert_eq!(blame_label(&sample, NOW_MS), "  3d Alice");
        let uncom = BlameLine {
            commit: "0".repeat(40),
            ..sample
        };
        assert_eq!(blame_label(&uncom, NOW_MS), "uncommitted");

        for remote in [
            "git@github.com:owner/repo.git",
            "git@github.com:owner/repo",
            "https://github.com/owner/repo.git",
            "https://github.com/owner/repo",
            "ssh://git@github.com/owner/repo.git",
            "ssh://git@github.com:22/owner/repo.git",
            "https://user@github.com/owner/repo.git",
            "git://github.com/owner/repo.git",
            "git@GitHub.com:owner/repo.git",
        ] {
            assert_eq!(
                github_repository_page(remote).as_deref(),
                Some("https://github.com/owner/repo"),
                "{remote}"
            );
        }
        for non_gh in [
            "git@gitlab.com:owner/repo.git",
            "https://example.com/github.com/owner/repo",
            "https://github.com.example.com/owner/repo",
            "git@github.com:owner/repo/extra",
            "/srv/git/repo.git",
            "origin",
        ] {
            assert_eq!(github_repository_page(non_gh), None, "{non_gh}");
        }
    }

    #[test]
    fn real_git_blame_runner_commits_contents_objects_urls_and_large_pipe() {
        let repo = TempRepo::init("run");
        repo.git(
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
            &[],
        );
        let runner = blame_runner();

        let lines = runner
            .run(&BlameRequest::File(FileBlameRequest {
                cwd: repo.root.clone(),
                path: "f.ts".to_owned(),
                rev: None,
                contents: None,
                object: None,
            }))
            .expect("blame file");
        assert_eq!(
            lines.iter().map(|l| l.author.as_str()).collect::<Vec<_>>(),
            vec!["Alice", "Bob", "Alice"]
        );
        assert!(
            lines[0]
                .url
                .as_deref()
                .unwrap()
                .starts_with("https://github.com/owner/repo/commit/")
        );

        let edited = runner
            .run(&BlameRequest::File(FileBlameRequest {
                cwd: repo.root.clone(),
                path: "f.ts".to_owned(),
                rev: None,
                contents: Some(b"const a = 1;\nconst b = 20;\nconst z = 9;\n".to_vec()),
                object: None,
            }))
            .expect("blame contents");
        assert_eq!(blame_label(&edited[2], NOW_MS), "uncommitted");
        assert_eq!(edited[2].url, None);

        let head_commit = runner
            .run(&BlameRequest::Commit {
                cwd: repo.root.clone(),
                rev: "HEAD".to_owned(),
            })
            .expect("blame commit");
        assert_eq!(head_commit.len(), 1);
        assert_eq!(head_commit[0].author, "Bob");

        let old_obj = repo.git(&["rev-parse", "HEAD~:f.ts"], &[]).trim()[..7].to_owned();
        let mismatch = runner
            .run(&BlameRequest::File(FileBlameRequest {
                cwd: repo.root.clone(),
                path: "f.ts".to_owned(),
                rev: Some("HEAD".to_owned()),
                contents: None,
                object: Some(old_obj.clone()),
            }))
            .expect("object mismatch");
        assert!(mismatch.is_empty());

        let missing_rev = runner.run(&BlameRequest::File(FileBlameRequest {
            cwd: repo.root.clone(),
            path: "f.ts".to_owned(),
            rev: None,
            contents: None,
            object: Some(old_obj),
        }));
        assert!(missing_rev
            .unwrap_err()
            .contains("No revision to find an object at"));

        fs::write(format!("{}/new.ts", repo.root), "x\n").unwrap();
        let big = "x\n".repeat(1 << 19).into_bytes();
        let untracked = runner.run(&BlameRequest::File(FileBlameRequest {
            cwd: repo.root.clone(),
            path: "new.ts".to_owned(),
            rev: None,
            contents: Some(big),
            object: None,
        }));
        assert!(untracked.unwrap_err().contains("no such path"));
    }

    #[test]
    fn linked_worktree_env_isolation() {
        let repo_a = TempRepo::init("env-a");
        let repo_b = TempRepo::init("env-b");
        repo_a.git(&["remote", "add", "origin", "git@github.com:own/a"], &[]);
        repo_b.git(&["remote", "add", "origin", "git@github.com:other/b"], &[]);

        let mut env = current_env_map();
        env.insert("GIT_DIR".to_owned(), format!("{}/.git", repo_a.root));
        let runner = blame_runner_with_env(env, &repo_a.root);

        let lines_b = runner
            .run(&BlameRequest::File(FileBlameRequest {
                cwd: repo_b.root.clone(),
                path: "f.ts".to_owned(),
                rev: None,
                contents: None,
                object: None,
            }))
            .expect("blame other repo");
        assert!(
            lines_b[0]
                .url
                .as_deref()
                .unwrap()
                .starts_with("https://github.com/other/b/commit/")
        );
    }
}
