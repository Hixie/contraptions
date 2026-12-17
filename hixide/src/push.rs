use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use regex::Regex;

use crate::github_relay::CancelToken;
use crate::tasklog::{EndStep, StepKind, TaskPart, TaskText, link, name, say, words};

/// Platform browser opener command: `open` on macOS, `xdg-open` on Linux and other Unix systems.
pub const DEFAULT_OPENER: &str = if cfg!(target_os = "macos") {
    "open"
} else {
    "xdg-open"
};

/// Commit divergence counts between `origin/<branch>` and `HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitCounts {
    pub added: usize,
    pub removed: usize,
}

/// How the same-named branch on `origin`, as last fetched or pushed, stands against `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushedBranch {
    pub commit: String,
    pub counts: Option<CommitCounts>,
}

/// Exit outcome and combined output of a `git` command run with live output streaming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRunResult {
    pub success: bool,
    pub output: String,
}

/// Result of `push_branch_with`: either a finished summary message or the confirmation prompt
/// value returned when `origin` already holds the branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome<Asked = std::convert::Infallible> {
    Summary(TaskText),
    Asked(Asked),
}

/// Git, browser, and task-output operations used while pushing a branch.
pub trait PushIo: Send + Sync {
    fn query(&self, args: &[&str]) -> Option<String>;
    fn query_async(&self, args: &[&str]) -> Option<String>;
    fn run(&self, args: &[&str]) -> Result<GitRunResult, String>;
    fn write(&self, text: &str);
    fn step(&self, text: TaskText, kind: StepKind) -> EndStep;
    fn paged_git_dir(&self) -> Option<String>;
    fn open(&self, url: &str) -> bool;

    fn step_work(&self, text: TaskText) -> EndStep {
        self.step(text, StepKind::Work)
    }
}

/// Force-push the checked-out branch to `origin` with `--force-with-lease --force-if-includes`,
/// opening any pull-request creation page offered by the remote server.
pub fn push_branch(io: &dyn PushIo, cancel: Option<&CancelToken>) -> Result<TaskText, String> {
    type NoPrepare<'a> = fn(
        &str,
        &PushedBranch,
    ) -> Result<
        Box<dyn FnOnce(&str) -> std::convert::Infallible + Send + 'a>,
        String,
    >;
    let outcome = push_branch_with::<std::convert::Infallible, _, _, NoPrepare<'_>, _>(
        io,
        cancel,
        None::<fn(&str, Option<&str>, &str) -> Result<TaskText, String>>,
        None::<fn(&str, Option<&str>)>,
        None,
        None,
    )?;
    match outcome {
        PushOutcome::Summary(text) => Ok(text),
        PushOutcome::Asked(never) => match never {},
    }
}

/// Full branch-push state machine supporting post-push hooks, failure hooks, pre-push
/// overwrite confirmation when `origin` already has the branch, and a pre-known default branch.
pub fn push_branch_with<'a, Asked, OnPushed, OnFailed, PrepareAsk, AskFn>(
    io: &'a dyn PushIo,
    cancel: Option<&'a CancelToken>,
    on_pushed: Option<OnPushed>,
    on_failed: Option<OnFailed>,
    prepare_ask: Option<PrepareAsk>,
    main: Option<&str>,
) -> Result<PushOutcome<Asked>, String>
where
    OnPushed: FnOnce(&str, Option<&str>, &str) -> Result<TaskText, String>,
    OnFailed: FnOnce(&str, Option<&str>),
    PrepareAsk: FnOnce(&str, &PushedBranch) -> Result<AskFn, String> + Send + 'a,
    AskFn: FnOnce(&str) -> Asked + Send + 'a,
{
    let git_dir = io
        .query(&["rev-parse", "--absolute-git-dir"])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let Some(git_dir) = git_dir else {
        return Ok(PushOutcome::Summary(words("This is not a git repository.")));
    };

    if let Some(paged) = io.paged_git_dir()
        && paged != git_dir
    {
        return Ok(PushOutcome::Summary(say([
            TaskPart::Words("Not pushing: git is paging output for ".into()),
            TaskPart::Name(paged),
            TaskPart::Words(", but the viewer is running in ".into()),
            TaskPart::Name(git_dir),
            TaskPart::Words(".".into()),
        ])));
    }

    let head = io
        .query(&["symbolic-ref", "--quiet", "HEAD"])
        .map(|s| s.trim().to_owned());
    let branch = head
        .as_deref()
        .and_then(|h| h.strip_prefix("refs/heads/"))
        .filter(|b| !b.is_empty())
        .map(str::to_owned);
    let Some(branch) = branch else {
        return Ok(PushOutcome::Summary(words(
            "This checkout is not on a branch. Check out or create a branch first.",
        )));
    };

    let remote_state = if prepare_ask.is_some() && main != Some(branch.as_str()) {
        pushed_branch(|args| io.query(args), &branch)?
    } else {
        None
    };

    let branch_ref = branch.as_str();
    let remote_ref = remote_state.as_ref();
    let (named, ask_cb) = settle_both(
        move || -> Result<Option<String>, String> {
            match main {
                Some(known) => Ok(Some(known.to_owned())),
                None => Ok(ask_default_branch(io, "origin", cancel)),
            }
        },
        move || -> Result<Option<AskFn>, String> {
            match (prepare_ask, remote_ref) {
                (Some(prep), Some(rem)) => prep(branch_ref, rem).map(Some),
                _ => Ok(None),
            }
        },
    )?;

    let is_aborted = || cancel.is_some_and(CancelToken::is_cancelled);

    let Some(named) = named else {
        if let Some(failed) = on_failed {
            failed("", None);
        }
        return Ok(PushOutcome::Summary(if is_aborted() {
            words("Push aborted.")
        } else {
            say([
                TaskPart::Words("Not pushing: ".into()),
                TaskPart::Name("origin".into()),
                TaskPart::Words("'s default branch is unknown.".into()),
            ])
        }));
    };

    if branch == named {
        return Ok(PushOutcome::Summary(say([
            TaskPart::Words("Rename the branch first. You were about to push your ".into()),
            TaskPart::Name(named),
            TaskPart::Words(" branch.".into()),
        ])));
    }

    if let Some(ask_fn) = ask_cb {
        return Ok(PushOutcome::Asked(ask_fn(&named)));
    }

    let pushing = io.step_work(say([
        TaskPart::Words("Pushing ".into()),
        TaskPart::Name(branch.clone()),
        TaskPart::Words(" to ".into()),
        TaskPart::Name("origin".into()),
    ]));

    let refspec = format!("HEAD:refs/heads/{branch}");
    let push = io.run(&[
        "push",
        "--force-with-lease",
        "--force-if-includes",
        "--progress",
        "origin",
        &refspec,
    ])?;

    if !push.success {
        if let Some(failed) = on_failed {
            failed(&push.output, Some(&named));
        }
        return Ok(PushOutcome::Summary(if is_aborted() {
            words("Push aborted.")
        } else {
            say([
                TaskPart::Words("Pushing ".into()),
                TaskPart::Name(branch),
                TaskPart::Words(" to ".into()),
                TaskPart::Name("origin".into()),
                TaskPart::Words(" failed.".into()),
            ])
        }));
    }

    pushing();

    let offered = offered_pull_request_url(&push.output);
    let then = match on_pushed {
        Some(cb) => cb(&branch, offered.as_deref(), &named)?,
        None => match offered.as_deref() {
            Some(url) => open_page(io, url),
            None => Vec::new(),
        },
    };

    let mut summary_parts = vec![
        TaskPart::Words("Pushed ".into()),
        TaskPart::Name(branch),
        TaskPart::Words(" to ".into()),
        TaskPart::Name("origin".into()),
        TaskPart::Words(".".into()),
    ];
    if !then.is_empty() {
        summary_parts.push(TaskPart::Words(" ".into()));
        summary_parts.extend(then);
    }
    Ok(PushOutcome::Summary(say(summary_parts)))
}

fn ask_default_branch(
    io: &dyn PushIo,
    remote: &str,
    cancel: Option<&CancelToken>,
) -> Option<String> {
    let asking = io.step_work(say([
        TaskPart::Words("Asking ".into()),
        TaskPart::Name(remote.to_owned()),
        TaskPart::Words(" which branch is its default".into()),
    ]));
    let named = default_branch(|args| io.query_async(args), remote)?;
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return None;
    }
    asking();
    Some(named)
}

/// Run `first` and `second` concurrently, returning both values once both settle, or the
/// earlier-ordered `Err` only after both threads have finished executing.
pub fn settle_both<'a, A, B, E, F1, F2>(first: F1, second: F2) -> Result<(A, B), E>
where
    A: Send,
    B: Send,
    E: Send,
    F1: FnOnce() -> Result<A, E> + Send + 'a,
    F2: FnOnce() -> Result<B, E> + Send + 'a,
{
    let (res_a, res_b) = std::thread::scope(|scope| {
        let t1 = scope.spawn(first);
        let t2 = scope.spawn(second);
        let a = t1.join().expect("first branch panicked");
        let b = t2.join().expect("second branch panicked");
        (a, b)
    });
    let a = res_a?;
    let b = res_b?;
    Ok((a, b))
}

fn symref_head_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)^ref: refs/heads/([^\t\r\n]+)\tHEAD$").expect("symref head regex")
    })
}

/// Query `remote`'s server via `git ls-remote --symref <remote> HEAD` for its current default
/// branch.
pub fn default_branch(
    mut query: impl FnMut(&[&str]) -> Option<String>,
    remote: &str,
) -> Option<String> {
    let listed = query(&["ls-remote", "--symref", remote, "HEAD"])?;
    symref_head_regex()
        .captures(&listed)
        .map(|caps| caps[1].to_owned())
}

fn rev_list_counts_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d+)\s+(\d+)$").expect("rev-list counts regex"))
}

/// Compare `refs/remotes/origin/<branch>` against `HEAD`, returning `Ok(None)` when git has
/// no remote-tracking branch for `branch` on `origin`.
pub fn pushed_branch(
    mut git: impl FnMut(&[&str]) -> Option<String>,
    branch: &str,
) -> Result<Option<PushedBranch>, String> {
    let tracking = format!("refs/remotes/origin/{branch}");
    let commit = git(&["rev-parse", "--verify", "--quiet", &tracking])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let Some(commit) = commit else {
        return Ok(None);
    };

    if git(&["rev-parse", "--is-shallow-repository"])
        .is_some_and(|s| s.trim() == "true")
    {
        return Ok(Some(PushedBranch {
            commit,
            counts: None,
        }));
    }

    let range = format!("{tracking}...HEAD");
    let raw_counts = git(&["rev-list", "--left-right", "--count", &range])
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let Some(caps) = rev_list_counts_regex().captures(&raw_counts) else {
        return Err(format!("git could not compare {branch} with origin's"));
    };
    let removed = caps[1]
        .parse::<usize>()
        .map_err(|_| format!("git could not compare {branch} with origin's"))?;
    let added = caps[2]
        .parse::<usize>()
        .map_err(|_| format!("git could not compare {branch} with origin's"))?;

    Ok(Some(PushedBranch {
        commit,
        counts: Some(CommitCounts { added, removed }),
    }))
}

/// Describe what force-pushing `branch` would do to `origin`'s existing branch `pushed`.
pub fn describe_push(branch: &str, pushed: &PushedBranch) -> TaskText {
    let commits_phrase = |count: usize| -> Vec<TaskPart> {
        let noun = if count == 1 { " commit" } else { " commits" };
        vec![
            TaskPart::Name(count.to_string()),
            TaskPart::Words(noun.to_owned()),
        ]
    };

    let effect: Vec<TaskPart> = match pushed.counts {
        None => vec![TaskPart::Words(
            "This checkout's history is shallow, so the commits pushing would add or remove cannot be counted."
                .into(),
        )],
        Some(counts) if counts.removed > 0 => {
            let mut parts = vec![TaskPart::Words("Pushing would replace it, removing ".into())];
            parts.extend(commits_phrase(counts.removed));
            parts.push(TaskPart::Words(
                " that this checkout does not have".into(),
            ));
            if counts.added > 0 {
                parts.push(TaskPart::Words(" and adding ".into()));
                parts.extend(commits_phrase(counts.added));
            }
            parts.push(TaskPart::Words(".".into()));
            parts
        }
        Some(counts) if counts.added > 0 => {
            let mut parts = vec![TaskPart::Words("Pushing would add ".into())];
            parts.extend(commits_phrase(counts.added));
            parts.push(TaskPart::Words(" to it.".into()));
            parts
        }
        Some(_) => vec![TaskPart::Words("Pushing would leave it as it is.".into())],
    };

    let short_commit: String = pushed.commit.chars().take(12).collect();
    let mut parts = Vec::new();
    parts.extend(name("origin"));
    parts.push(TaskPart::Words(" already has ".into()));
    parts.push(TaskPart::Name(branch.to_owned()));
    parts.push(TaskPart::Words(", at ".into()));
    parts.push(TaskPart::Name(short_commit));
    parts.push(TaskPart::Words(" when last fetched or pushed. ".into()));
    parts.extend(effect);
    say(parts)
}

/// Open `url` through `io.open`, returning a sentence reporting that it opened or giving `url`
/// to visit by hand when opening could not start.
pub fn open_page(io: &dyn PushIo, url: &str) -> TaskText {
    open_page_with(|u| io.open(u), url)
}

/// Open `url` with `opener_fn`, returning the corresponding `TaskText`.
pub fn open_page_with(opener_fn: impl FnOnce(&str) -> bool, url: &str) -> TaskText {
    let mut parts = if opener_fn(url) {
        vec![TaskPart::Words("Opened ".into())]
    } else {
        vec![TaskPart::Words("Create a pull request at ".into())]
    };
    parts.extend(link(url));
    say(parts)
}

fn push_refused_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?m)^\s*! \[(remote )?rejected\]|^(remote: |ERROR: )Permission to \S+ denied to ",
        )
        .expect("push refused regex")
    })
}

/// Whether `git push` output indicates a permanent rejection or permission denial from the
/// remote rather than a transient connection or transport failure.
pub fn push_refused(output: &str) -> bool {
    push_refused_regex().is_match(output)
}

fn pr_offer_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)create (a )?(pull|merge) request").expect("pr offer regex")
    })
}

fn printable_url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"https?://[!-~]+").expect("printable url regex"))
}

/// Extract the pull-request or merge-request creation URL offered on `remote:` lines of
/// `git push` output, bounded to printable ASCII.
pub fn offered_pull_request_url(output: &str) -> Option<String> {
    let mut lines_left = 0usize;
    for line in split_any_newline(output) {
        let Some(message) = line.strip_prefix("remote:") else {
            continue;
        };
        if pr_offer_regex().is_match(message) {
            lines_left = 2;
        }
        if lines_left == 0 {
            continue;
        }
        lines_left -= 1;
        if let Some(m) = printable_url_regex().find(message) {
            return Some(m.as_str().to_owned());
        }
    }
    None
}

fn split_any_newline(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            lines.push(&s[start..i]);
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
        } else if bytes[i] == b'\n' {
            lines.push(&s[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    lines.push(&s[start..]);
    lines
}

/// Incrementally decode UTF-8 from `reader`, passing each decoded text chunk to `write` as it
/// arrives. Stops cleanly without error if `cancel` triggers.
pub fn relay_text(
    mut reader: impl Read,
    mut write: impl FnMut(&str),
    cancel: Option<&CancelToken>,
) -> io::Result<()> {
    let mut scratch = [0u8; 4096];
    let mut pending = Vec::with_capacity(8);
    loop {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Ok(());
        }
        let n = match reader.read(&mut scratch) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                if cancel.is_some_and(CancelToken::is_cancelled) {
                    return Ok(());
                }
                return Err(err);
            }
        };
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Ok(());
        }
        pending.extend_from_slice(&scratch[..n]);
        loop {
            match std::str::from_utf8(&pending) {
                Ok(valid) => {
                    if !valid.is_empty() {
                        write(valid);
                    }
                    pending.clear();
                    break;
                }
                Err(err) => {
                    let up_to = err.valid_up_to();
                    if up_to > 0 {
                        let valid = std::str::from_utf8(&pending[..up_to]).expect("valid prefix");
                        write(valid);
                    }
                    match err.error_len() {
                        None => {
                            pending.drain(..up_to);
                            break;
                        }
                        Some(bad_len) => {
                            write("\u{FFFD}");
                            pending.drain(..up_to + bad_len);
                        }
                    }
                }
            }
        }
    }
    if !pending.is_empty() && !cancel.is_some_and(CancelToken::is_cancelled) {
        write(&String::from_utf8_lossy(&pending));
    }
    Ok(())
}

/// Strip repository-pinning environment variables reported by `git rev-parse --local-env-vars`,
/// keeping `GIT_CONFIG*` overrides intact.
pub fn repository_independent_env(
    env: &HashMap<String, String>,
) -> Result<HashMap<String, String>, String> {
    let output = Command::new("git")
        .args(["rev-parse", "--local-env-vars"])
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("git rev-parse --local-env-vars failed: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git rev-parse --local-env-vars failed: {}",
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let local_vars: HashSet<&str> = stdout.split('\n').filter(|s| !s.is_empty()).collect();

    Ok(env
        .iter()
        .filter(|(k, _)| !local_vars.contains(k.as_str()) || k.starts_with("GIT_CONFIG"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect())
}

fn resolve_executable_sync(command: &str, path_env: &str, cwd: &Path) -> io::Result<Option<PathBuf>> {
    if command.is_empty() {
        return Ok(None);
    }
    let check_file = |candidate: &Path| -> io::Result<Option<PathBuf>> {
        let meta = match fs::metadata(candidate) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("permission denied: '{}'", candidate.display()),
            ));
        }
        if (meta.permissions().mode() & 0o111) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("permission denied: '{}'", candidate.display()),
            ));
        }
        Ok(Some(candidate.to_path_buf()))
    };

    if command.contains('/') {
        let p = Path::new(command);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        };
        return check_file(&candidate);
    }

    let mut deferred_err: Option<io::Error> = None;
    for raw_dir in std::env::split_paths(path_env) {
        let base = if raw_dir.as_os_str().is_empty() {
            cwd.to_path_buf()
        } else {
            raw_dir
        };
        let candidate = base.join(command);
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if (meta.permissions().mode() & 0o111) != 0 {
            return Ok(Some(candidate));
        }
        if deferred_err.is_none() {
            deferred_err = Some(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("permission denied: '{}'", candidate.display()),
            ));
        }
    }
    if let Some(err) = deferred_err {
        return Err(err);
    }
    Ok(None)
}

/// Spawn `opener` detached in the background to open `url`, returning `false` if `opener`
/// does not exist.
pub fn spawn_browser_opener(
    opener: &str,
    url: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
) -> io::Result<bool> {
    let path_env = env
        .get("PATH")
        .map(String::as_str)
        .unwrap_or("/usr/bin:/bin");
    let Some(executable) = resolve_executable_sync(opener, path_env, cwd)? else {
        return Ok(false);
    };
    let child = Command::new(executable)
        .arg(url)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(mut c) => {
            std::thread::spawn(move || {
                let _ = c.wait();
            });
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Open `url` in the system browser (`open` on macOS, `xdg-open` on Linux).
pub fn open_in_browser(url: &str) -> bool {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let env: HashMap<String, String> = std::env::vars().collect();
    spawn_browser_opener(DEFAULT_OPENER, url, &cwd, &env).unwrap_or(false)
}

/// Configuration for `RealPushIo`.
pub struct RealPushIoOptions {
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
    pub opener: String,
    pub write: Arc<dyn Fn(&str) + Send + Sync>,
    pub step: Arc<dyn Fn(TaskText, StepKind) -> EndStep + Send + Sync>,
    pub cancel: Option<CancelToken>,
}

impl RealPushIoOptions {
    pub fn new(
        write: Arc<dyn Fn(&str) + Send + Sync>,
        step: Arc<dyn Fn(TaskText, StepKind) -> EndStep + Send + Sync>,
    ) -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            env: std::env::vars().collect(),
            opener: DEFAULT_OPENER.to_owned(),
            write,
            step,
            cancel: None,
        }
    }
}

/// Real git and browser `PushIo` implementation against a local repository working directory.
pub struct RealPushIo {
    cwd: PathBuf,
    orig_env: HashMap<String, String>,
    repo_env: HashMap<String, String>,
    opener: String,
    write_fn: Arc<dyn Fn(&str) + Send + Sync>,
    step_fn: Arc<dyn Fn(TaskText, StepKind) -> EndStep + Send + Sync>,
    cancel: Option<CancelToken>,
}

impl RealPushIo {
    pub fn new(options: RealPushIoOptions) -> Result<Self, String> {
        let mut repo_env = repository_independent_env(&options.env)?;
        repo_env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
        let askpass = options
            .env
            .get("SSH_ASKPASS")
            .cloned()
            .unwrap_or_else(|| "false".into());
        repo_env.insert("SSH_ASKPASS".into(), askpass);
        repo_env.insert("SSH_ASKPASS_REQUIRE".into(), "force".into());

        Ok(Self {
            cwd: options.cwd,
            orig_env: options.env,
            repo_env,
            opener: options.opener,
            write_fn: options.write,
            step_fn: options.step,
            cancel: options.cancel,
        })
    }

    fn capture(&self, args: &[&str], command_env: &HashMap<String, String>) -> Option<String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(&self.cwd)
            .env_clear()
            .envs(command_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn spawn_git(
        &self,
        args: &[&str],
        on_out: &(dyn Fn(&str) + Send + Sync),
        on_err: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<bool, String> {
        if self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Ok(false);
        }

        let mut child = match Command::new("git")
            .args(args)
            .current_dir(&self.cwd)
            .env_clear()
            .envs(&self.repo_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(err) => {
                if self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                    return Ok(false);
                }
                return Err(err.to_string());
            }
        };

        let pid = child.id() as libc::pid_t;
        let pid_slot = Arc::new(Mutex::new(Some(pid)));
        let pid_for_cancel = Arc::clone(&pid_slot);
        let _kill_guard = self.cancel.as_ref().map(|c| {
            c.on_cancel(move || {
                if let Ok(guard) = pid_for_cancel.lock()
                    && let Some(active_pid) = *guard
                {
                    unsafe {
                        let _ = libc::kill(active_pid, libc::SIGTERM);
                    }
                }
            })
        });

        let stdout_pipe = child.stdout.take().expect("piped stdout");
        let stderr_pipe = child.stderr.take().expect("piped stderr");
        let cancel_ref = self.cancel.as_ref();

        let (out_res, err_res) = std::thread::scope(|scope| {
            let t_out = scope.spawn(|| relay_text(stdout_pipe, on_out, cancel_ref));
            let t_err = scope.spawn(|| relay_text(stderr_pipe, on_err, cancel_ref));
            (t_out.join().unwrap(), t_err.join().unwrap())
        });

        unsafe {
            let mut siginfo: libc::siginfo_t = std::mem::zeroed();
            loop {
                let rc = libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &raw mut siginfo,
                    libc::WEXITED | libc::WNOWAIT,
                );
                if rc == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    break;
                }
            }
        }
        if let Ok(mut guard) = pid_slot.lock() {
            *guard = None;
        }

        let status = match child.wait() {
            Ok(s) => s,
            Err(err) => {
                if self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                    return Ok(false);
                }
                return Err(err.to_string());
            }
        };
        out_res.map_err(|e| e.to_string())?;
        err_res.map_err(|e| e.to_string())?;

        Ok(status.success())
    }
}

impl PushIo for RealPushIo {
    fn query(&self, args: &[&str]) -> Option<String> {
        self.capture(args, &self.repo_env)
    }

    fn query_async(&self, args: &[&str]) -> Option<String> {
        let output = Mutex::new(String::new());
        let errors = Mutex::new(String::new());
        let ok = self
            .spawn_git(
                args,
                &|text| output.lock().unwrap().push_str(text),
                &|text| errors.lock().unwrap().push_str(text),
            )
            .unwrap_or(false);
        if ok {
            Some(output.into_inner().unwrap())
        } else {
            let err_text = errors.into_inner().unwrap();
            if !err_text.is_empty() {
                (self.write_fn)(&err_text);
            }
            None
        }
    }

    fn run(&self, args: &[&str]) -> Result<GitRunResult, String> {
        let combined = Mutex::new(String::new());
        let write_cb = &self.write_fn;
        let record_and_show = |text: &str| {
            write_cb(text);
            combined.lock().unwrap().push_str(text);
        };
        let success = self.spawn_git(args, &record_and_show, &record_and_show)?;
        Ok(GitRunResult {
            success,
            output: combined.into_inner().unwrap(),
        })
    }

    fn write(&self, text: &str) {
        (self.write_fn)(text);
    }

    fn step(&self, text: TaskText, kind: StepKind) -> EndStep {
        (self.step_fn)(text, kind)
    }

    fn paged_git_dir(&self) -> Option<String> {
        let raw = self.orig_env.get("GIT_DIR")?;
        Some(
            self.capture(&["rev-parse", "--absolute-git-dir"], &self.orig_env)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| raw.clone()),
        )
    }

    fn open(&self, url: &str) -> bool {
        spawn_browser_opener(&self.opener, url, &self.cwd, &self.repo_env).unwrap_or(false)
    }
}

/// Construct a `RealPushIo` from `options`.
pub fn real_push_io(options: RealPushIoOptions) -> Result<RealPushIo, String> {
    RealPushIo::new(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasklog::plain_text;

    const ASK_ORIGIN_DEFAULT: &str = "ls-remote --symref origin HEAD";
    const PUSH_FEATURE: &str =
        "push --force-with-lease --force-if-includes --progress origin HEAD:refs/heads/feature";
    const GITHUB_OFFER: &str = concat!(
        "Enumerating objects: 5, done.\n",
        "remote: \n",
        "remote: Create a pull request for 'feature' on GitHub by visiting:\n",
        "remote:      https://github.com/fork/repo/pull/new/feature\n",
        "remote: \n",
        "To github.com:fork/repo.git\n",
        " * [new branch]      HEAD -> feature"
    );

    struct FakePushIo {
        answers: HashMap<String, Option<String>>,
        push_succeeds: bool,
        push_output: String,
        paged: Option<String>,
        opens: bool,
        ran: Mutex<Vec<String>>,
        opened: Mutex<Vec<String>>,
        shown: Mutex<Vec<String>>,
        done: Arc<Mutex<Vec<String>>>,
        cancel_on_run: Option<CancelToken>,
    }

    impl FakePushIo {
        fn new() -> Self {
            let mut answers = HashMap::new();
            answers.insert(
                "rev-parse --absolute-git-dir".into(),
                Some("/work/.git\n".into()),
            );
            answers.insert(
                "symbolic-ref --quiet HEAD".into(),
                Some("refs/heads/feature\n".into()),
            );
            answers.insert(
                ASK_ORIGIN_DEFAULT.into(),
                Some("ref: refs/heads/main\tHEAD\n0123456789abcdef\tHEAD\n".into()),
            );
            Self {
                answers,
                push_succeeds: true,
                push_output: String::new(),
                paged: None,
                opens: true,
                ran: Mutex::new(Vec::new()),
                opened: Mutex::new(Vec::new()),
                shown: Mutex::new(Vec::new()),
                done: Arc::new(Mutex::new(Vec::new())),
                cancel_on_run: None,
            }
        }
    }

    impl PushIo for FakePushIo {
        fn query(&self, args: &[&str]) -> Option<String> {
            self.answers.get(&args.join(" ")).cloned().flatten()
        }

        fn query_async(&self, args: &[&str]) -> Option<String> {
            let ans = self.answers.get(&args.join(" ")).cloned().flatten();
            if ans.is_none() {
                self.shown
                    .lock()
                    .unwrap()
                    .push(format!("fatal: no answer to git {}\n", args[0]));
            }
            ans
        }

        fn run(&self, args: &[&str]) -> Result<GitRunResult, String> {
            if let Some(tok) = &self.cancel_on_run {
                tok.cancel();
            }
            self.ran.lock().unwrap().push(args.join(" "));
            Ok(GitRunResult {
                success: self.push_succeeds,
                output: self.push_output.clone(),
            })
        }

        fn write(&self, text: &str) {
            self.shown.lock().unwrap().push(text.to_owned());
        }

        fn step(&self, text: TaskText, _kind: StepKind) -> EndStep {
            let line = plain_text(&text);
            self.shown.lock().unwrap().push(format!("{line}..."));
            let done_ref = Arc::clone(&self.done);
            Box::new(move || {
                done_ref.lock().unwrap().push(line);
            })
        }

        fn paged_git_dir(&self) -> Option<String> {
            self.paged.clone()
        }

        fn open(&self, url: &str) -> bool {
            self.opened.lock().unwrap().push(url.to_owned());
            self.opens
        }
    }

    #[test]
    fn push_branch_checks_guards_default_branch_offers_and_aborts() {
        let mut ok_io = FakePushIo::new();
        ok_io.push_output = GITHUB_OFFER.into();
        let res = push_branch(&ok_io, None).unwrap();
        assert_eq!(
            plain_text(&res),
            "Pushed feature to origin. Opened https://github.com/fork/repo/pull/new/feature"
        );
        assert_eq!(*ok_io.ran.lock().unwrap(), vec![PUSH_FEATURE]);
        assert_eq!(
            *ok_io.opened.lock().unwrap(),
            vec!["https://github.com/fork/repo/pull/new/feature"]
        );

        let mut no_open_io = FakePushIo::new();
        no_open_io.push_output = GITHUB_OFFER.into();
        no_open_io.opens = false;
        assert_eq!(
            plain_text(&push_branch(&no_open_io, None).unwrap()),
            "Pushed feature to origin. Create a pull request at https://github.com/fork/repo/pull/new/feature"
        );

        let mut not_repo = FakePushIo::new();
        not_repo.answers.insert("rev-parse --absolute-git-dir".into(), None);
        assert_eq!(
            plain_text(&push_branch(&not_repo, None).unwrap()),
            "This is not a git repository."
        );

        let mut wrong_pager = FakePushIo::new();
        wrong_pager.paged = Some("/elsewhere/.git".into());
        assert_eq!(
            plain_text(&push_branch(&wrong_pager, None).unwrap()),
            "Not pushing: git is paging output for /elsewhere/.git, but the viewer is running in /work/.git."
        );

        let mut detached = FakePushIo::new();
        detached.answers.insert("symbolic-ref --quiet HEAD".into(), None);
        assert_eq!(
            plain_text(&push_branch(&detached, None).unwrap()),
            "This checkout is not on a branch. Check out or create a branch first."
        );

        let mut on_default = FakePushIo::new();
        on_default.answers.insert(
            "symbolic-ref --quiet HEAD".into(),
            Some("refs/heads/trunk\n".into()),
        );
        on_default.answers.insert(
            ASK_ORIGIN_DEFAULT.into(),
            Some("ref: refs/heads/trunk\tHEAD\n0123\tHEAD\n".into()),
        );
        assert_eq!(
            plain_text(&push_branch(&on_default, None).unwrap()),
            "Rename the branch first. You were about to push your trunk branch."
        );

        let tok = CancelToken::new();
        let mut aborted_io = FakePushIo::new();
        aborted_io.push_succeeds = false;
        aborted_io.cancel_on_run = Some(tok.clone());
        assert_eq!(
            plain_text(&push_branch(&aborted_io, Some(&tok)).unwrap()),
            "Push aborted."
        );
    }

    #[test]
    fn push_branch_with_runs_prepare_ask_when_origin_already_has_branch() {
        let mut io = FakePushIo::new();
        io.answers.insert(
            "rev-parse --verify --quiet refs/remotes/origin/feature".into(),
            Some("0123456789abcdef\n".into()),
        );
        io.answers.insert(
            "rev-list --left-right --count refs/remotes/origin/feature...HEAD".into(),
            Some("1\t2\n".into()),
        );
        io.answers.insert(
            ASK_ORIGIN_DEFAULT.into(),
            Some("ref: refs/heads/trunk\tHEAD\n0123\tHEAD\n".into()),
        );

        let outcome = push_branch_with(
            &io,
            None,
            None::<fn(&str, Option<&str>, &str) -> Result<TaskText, String>>,
            None::<fn(&str, Option<&str>)>,
            Some(|branch: &str, pushed: &PushedBranch| {
                let b = branch.to_owned();
                let p = pushed.clone();
                Ok(move |main_branch: &str| (b, p, main_branch.to_owned()))
            }),
            None,
        )
        .unwrap();

        assert_eq!(
            outcome,
            PushOutcome::Asked((
                "feature".into(),
                PushedBranch {
                    commit: "0123456789abcdef".into(),
                    counts: Some(CommitCounts {
                        removed: 1,
                        added: 2
                    }),
                },
                "trunk".into(),
            ))
        );
        assert!(io.ran.lock().unwrap().is_empty());
    }

    #[test]
    fn describe_push_marks_names_and_handles_all_divergence_shapes() {
        let text = describe_push(
            "feature",
            &PushedBranch {
                commit: "0123456789abcdef".into(),
                counts: Some(CommitCounts {
                    removed: 1,
                    added: 2,
                }),
            },
        );
        assert_eq!(
            plain_text(&text),
            "origin already has feature, at 0123456789ab when last fetched or pushed. \
             Pushing would replace it, removing 1 commit that this checkout does not have and adding 2 commits."
        );
        let names: Vec<&str> = text
            .iter()
            .filter_map(|p| match p {
                TaskPart::Name(n) => Some(n.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["origin", "feature", "0123456789ab", "1", "2"]);

        assert_eq!(
            plain_text(&describe_push(
                "feature",
                &PushedBranch {
                    commit: "c0ffee".into(),
                    counts: Some(CommitCounts {
                        removed: 0,
                        added: 0
                    }),
                }
            )),
            "origin already has feature, at c0ffee when last fetched or pushed. Pushing would leave it as it is."
        );

        assert_eq!(
            plain_text(&describe_push(
                "feature",
                &PushedBranch {
                    commit: "c0ffee".into(),
                    counts: None,
                }
            )),
            "origin already has feature, at c0ffee when last fetched or pushed. \
             This checkout's history is shallow, so the commits pushing would add or remove cannot be counted."
        );
    }

    #[test]
    fn offered_pull_request_url_and_push_refused_match_hosting_outputs() {
        assert_eq!(
            offered_pull_request_url(GITHUB_OFFER).as_deref(),
            Some("https://github.com/fork/repo/pull/new/feature")
        );
        assert_eq!(
            offered_pull_request_url(
                "remote: To create a merge request for feature, visit: https://gitlab.example.test/repo/-/merge_requests/new\r\n"
            )
            .as_deref(),
            Some("https://gitlab.example.test/repo/-/merge_requests/new")
        );
        assert_eq!(
            offered_pull_request_url(
                "remote: Create a pull request by visiting:\nremote:   https://example.test/pull/new/b\x1b]0;owned\x07\u{202e}\n"
            )
            .as_deref(),
            Some("https://example.test/pull/new/b")
        );
        assert_eq!(
            offered_pull_request_url(
                "remote: Create a pull request by visiting:\nremote:\nremote: See https://example.test/docs\n"
            ),
            None
        );

        assert!(push_refused(
            " ! [rejected]        HEAD -> feature (stale info)\n"
        ));
        assert!(push_refused(
            " ! [remote rejected] HEAD -> feature (pre-receive hook declined)\n"
        ));
        assert!(push_refused(
            "remote: Permission to octo/repo.git denied to someone.\n"
        ));
        assert!(push_refused(
            "ERROR: Permission to octo/repo.git denied to someone.\n"
        ));
        assert!(!push_refused("remote: Permission to push is checked here.\n"));
        assert!(!push_refused(
            "fatal: the remote end hung up unexpectedly\n"
        ));
    }

    #[test]
    fn real_push_io_pushes_to_bare_origin_and_invokes_custom_opener() {
        let raw_root = std::env::temp_dir().join(format!(
            "hixide-realpush-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&raw_root).unwrap();
        let root = fs::canonicalize(&raw_root).unwrap();
        let global_cfg = root.join("gitconfig");
        fs::write(&global_cfg, "").unwrap();

        let mut env = HashMap::new();
        env.insert("PATH".into(), std::env::var("PATH").unwrap_or_default());
        env.insert("HOME".into(), root.to_string_lossy().into_owned());
        env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
        env.insert(
            "GIT_CONFIG_GLOBAL".into(),
            global_cfg.to_string_lossy().into_owned(),
        );
        env.insert("GIT_AUTHOR_NAME".into(), "Author".into());
        env.insert("GIT_AUTHOR_EMAIL".into(), "author@example.test".into());
        env.insert("GIT_COMMITTER_NAME".into(), "Author".into());
        env.insert("GIT_COMMITTER_EMAIL".into(), "author@example.test".into());

        let run_git = |cwd: &Path, args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env_clear()
                .envs(&env)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };

        let origin = root.join("origin.git");
        let seed = root.join("seed");
        let work = root.join("work");

        run_git(&root, &["init", "--quiet", "--bare", "-b", "main", &origin.to_string_lossy()]);
        let hook = origin.join("hooks/post-receive");
        fs::write(
            &hook,
            "#!/bin/sh\necho \"Create a pull request for 'feature' by visiting:\"\necho '     https://example.test/pull/new/feature'\n",
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

        run_git(&root, &["init", "--quiet", "-b", "main", &seed.to_string_lossy()]);
        fs::write(seed.join("first.txt"), "first\n").unwrap();
        run_git(&seed, &["add", "first.txt"]);
        run_git(&seed, &["commit", "--quiet", "-m", "first"]);
        run_git(&seed, &["push", "--quiet", &origin.to_string_lossy(), "main"]);

        run_git(&root, &["clone", "--quiet", &origin.to_string_lossy(), &work.to_string_lossy()]);
        run_git(&work, &["switch", "--quiet", "-c", "feature"]);
        fs::write(work.join("feature.txt"), "feature\n").unwrap();
        run_git(&work, &["add", "feature.txt"]);
        run_git(&work, &["commit", "--quiet", "-m", "feature"]);
        run_git(&work, &["tag", "feature"]);

        let fifo = root.join("opened_fifo");
        let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let opener = root.join("opener");
        fs::write(
            &opener,
            format!("#!/bin/sh\nprintf '%s' \"$1\" > '{}'\n", fifo.display()),
        )
        .unwrap();
        fs::set_permissions(&opener, fs::Permissions::from_mode(0o755)).unwrap();

        let written = Arc::new(Mutex::new(String::new()));
        let written_ref = Arc::clone(&written);
        let steps = Arc::new(Mutex::new(Vec::new()));
        let steps_ref = Arc::clone(&steps);

        let io = real_push_io(RealPushIoOptions {
            cwd: work.clone(),
            env: env.clone(),
            opener: opener.to_string_lossy().into_owned(),
            write: Arc::new(move |t| written_ref.lock().unwrap().push_str(t)),
            step: Arc::new(move |t, _k| {
                let s = plain_text(&t);
                steps_ref.lock().unwrap().push(format!("{s}..."));
                let done_ref = Arc::clone(&steps_ref);
                Box::new(move || done_ref.lock().unwrap().push(format!("{s} ✓")))
            }),
            cancel: None,
        })
        .unwrap();

        let fifo_reader = std::thread::spawn(move || fs::read_to_string(fifo).unwrap());
        let summary = push_branch(&io, None).unwrap();
        let opened_url = fifo_reader.join().unwrap();

        assert_eq!(
            plain_text(&summary),
            "Pushed feature to origin. Opened https://example.test/pull/new/feature"
        );
        assert_eq!(opened_url, "https://example.test/pull/new/feature");
        assert_eq!(
            *steps.lock().unwrap(),
            vec![
                "Asking origin which branch is its default...",
                "Asking origin which branch is its default ✓",
                "Pushing feature to origin...",
                "Pushing feature to origin ✓",
            ]
        );
        assert_eq!(
            run_git(&origin, &["rev-parse", "refs/heads/feature"]),
            run_git(&work, &["rev-parse", "HEAD"])
        );

        let _ = fs::remove_dir_all(&root);
    }
}
