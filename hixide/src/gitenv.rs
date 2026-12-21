use std::collections::{HashMap, HashSet};
use std::io;
use std::os::fd::RawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

const LOCAL_VARIABLES: [&str; 2] = ["rev-parse", "--local-env-vars"];
const REPOSITORY_LOCATIONS: [&str; 3] = ["rev-parse", "--absolute-git-dir", "--show-toplevel"];

const FALLBACK_LOCAL_GIT_ENV_VARS: [&str; 14] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_QUARANTINE_PATH",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

fn merge_local_git_env_vars(git_stdout: Option<&[u8]>) -> Vec<String> {
    let mut set: HashSet<String> = FALLBACK_LOCAL_GIT_ENV_VARS
        .into_iter()
        .map(str::to_owned)
        .collect();
    if let Some(bytes) = git_stdout {
        for line in String::from_utf8_lossy(bytes).split('\n') {
            let name = line.trim();
            if !name.is_empty() && !name.starts_with("GIT_CONFIG") {
                set.insert(name.to_owned());
            }
        }
    }
    let mut vars: Vec<String> = set.into_iter().collect();
    vars.sort();
    vars
}

fn local_git_env_vars() -> &'static [String] {
    static VARS: OnceLock<Vec<String>> = OnceLock::new();
    VARS.get_or_init(|| {
        let output = Command::new("git")
            .args(LOCAL_VARIABLES)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| out.stdout);
        merge_local_git_env_vars(output.as_deref())
    })
}

/// Snapshot of the current process environment as UTF-8 key-value pairs, skipping non-UTF-8
/// entries.
pub fn current_env_map() -> HashMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// Remove repository-pinning Git environment variables from `cmd` while preserving `GIT_CONFIG*`.
pub fn clear_local_git_env(cmd: &mut Command) {
    for var in local_git_env_vars() {
        cmd.env_remove(var);
    }
}

/// Set `FD_CLOEXEC` on `fd`.
pub fn set_cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

/// Enable or disable `O_NONBLOCK` on `fd`.
pub fn set_nonblock(fd: RawFd, nonblock: bool) -> io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let updated = if nonblock {
            flags | libc::O_NONBLOCK
        } else {
            flags & !libc::O_NONBLOCK
        };
        if libc::fcntl(fd, libc::F_SETFL, updated) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Create a non-blocking, close-on-exec POSIX pipe pair `(read_fd, write_fd)`.
pub fn open_nonblocking_pipe() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0 as RawFd; 2];
    #[cfg(target_os = "linux")]
    {
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        return Ok((fds[0], fds[1]));
    }
    #[cfg(not(target_os = "linux"))]
    {
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        set_cloexec(fds[0]);
        set_cloexec(fds[1]);
        if let Err(err) = set_nonblock(fds[0], true).and_then(|()| set_nonblock(fds[1], true)) {
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(err);
        }
        Ok((fds[0], fds[1]))
    }
}

/// Self-pipe wakeup channel for interrupting `libc::poll`.
pub struct WakePipe {
    read_fd: RawFd,
    write_fd: Arc<Mutex<Option<RawFd>>>,
}

impl WakePipe {
    pub fn new() -> io::Result<Self> {
        let (r, w) = open_nonblocking_pipe()?;
        Ok(Self {
            read_fd: r,
            write_fd: Arc::new(Mutex::new(Some(w))),
        })
    }

    pub fn read_fd(&self) -> RawFd {
        self.read_fd
    }

    pub fn wake(&self) {
        if let Ok(guard) = self.write_fd.lock()
            && let Some(fd) = *guard
        {
            let byte: u8 = 1;
            unsafe {
                let _ = libc::write(fd, (&raw const byte).cast::<libc::c_void>(), 1);
            }
        }
    }

    pub fn waker(&self) -> impl Fn() + Send + Sync + 'static {
        let write_fd = Arc::clone(&self.write_fd);
        move || {
            if let Ok(guard) = write_fd.lock()
                && let Some(fd) = *guard
            {
                let byte: u8 = 1;
                unsafe {
                    let _ = libc::write(fd, (&raw const byte).cast::<libc::c_void>(), 1);
                }
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.write_fd.lock()
            && let Some(wfd) = guard.take()
        {
            unsafe {
                libc::close(wfd);
            }
        }
        unsafe {
            libc::close(self.read_fd);
        }
    }
}

struct GitOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn git_command(
    args: &[&str],
    env: &HashMap<String, String>,
    cwd: Option<&Path>,
) -> Result<GitOutput, String> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let output = cmd.output().map_err(|e| e.to_string())?;
    Ok(GitOutput {
        success: output.status.success(),
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

fn without_local_variables(
    env: &HashMap<String, String>,
    listed: Result<GitOutput, String>,
) -> Result<HashMap<String, String>, String> {
    let listed =
        listed.map_err(|e| format!("git rev-parse --local-env-vars failed: {}", e.trim()))?;
    if !listed.success {
        return Err(format!(
            "git rev-parse --local-env-vars failed: {}",
            String::from_utf8_lossy(&listed.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&listed.stdout);
    let local: HashSet<&str> = stdout.split('\n').collect();
    Ok(env
        .iter()
        .filter(|(name, _)| !local.contains(name.as_str()) || name.starts_with("GIT_CONFIG"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect())
}

/// Remove the environment variables that bind `git` to a single repository,
/// as reported by `git rev-parse --local-env-vars`, while keeping `GIT_CONFIG*`
/// configuration variables intact.
pub fn repository_independent_env(
    env: &HashMap<String, String>,
) -> Result<HashMap<String, String>, String> {
    without_local_variables(env, git_command(&LOCAL_VARIABLES, env, None))
}

/// Build the environment for `git` commands targeting the repository containing `start`.
/// Leaves repository-pinning variables out when `git` resolves the same repository and
/// working tree from `start` on its own, and pins `GIT_DIR` and `GIT_WORK_TREE` to
/// absolute paths when `env` names a repository that `start` alone does not resolve to.
pub fn repository_env(
    env: &HashMap<String, String>,
    start: impl AsRef<Path>,
) -> Result<HashMap<String, String>, String> {
    let start_path = start.as_ref();
    let independent = without_local_variables(env, git_command(&LOCAL_VARIABLES, env, None))?;
    let (named, found) = thread::scope(|scope| {
        let named_handle =
            scope.spawn(|| git_command(&REPOSITORY_LOCATIONS, env, Some(start_path)));
        let found_handle =
            scope.spawn(|| git_command(&REPOSITORY_LOCATIONS, &independent, Some(start_path)));
        (
            named_handle.join().expect("git rev-parse named thread"),
            found_handle.join().expect("git rev-parse found thread"),
        )
    });
    let Ok(named) = named else {
        return Ok(independent);
    };
    if !named.success {
        return Ok(independent);
    }
    let repository = String::from_utf8_lossy(&named.stdout);
    if let Ok(found) = found
        && String::from_utf8_lossy(&found.stdout) == repository
    {
        return Ok(independent);
    }
    let mut parts = repository.split('\n');
    let git_dir = parts.next().unwrap_or("").to_owned();
    let work_tree = parts.next().unwrap_or("").to_owned();
    let mut out = independent;
    out.insert("GIT_DIR".to_owned(), git_dir);
    out.insert("GIT_WORK_TREE".to_owned(), work_tree);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("hixide-gitenv-{label}-{pid}-{n}"));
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

    fn broken_git(message: &str) -> TempGuard {
        let dir = temp_dir("broken-git");
        let git = dir.join("git");
        fs::write(&git, format!("#!/bin/sh\necho '{message}' >&2\nexit 1\n")).expect("write git");
        fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).expect("chmod git");
        TempGuard(dir)
    }

    #[test]
    fn strips_repository_pinning_variables_and_keeps_git_config() {
        let path = std::env::var("PATH").unwrap_or_default();
        let mut input = HashMap::new();
        input.insert("PATH".to_owned(), path.clone());
        input.insert("GIT_DIR".to_owned(), "/somewhere/.git".to_owned());
        input.insert("GIT_WORK_TREE".to_owned(), "/somewhere".to_owned());
        input.insert(
            "GIT_CONFIG_PARAMETERS".to_owned(),
            "'core.abbrev'='12'".to_owned(),
        );
        input.insert("GIT_AUTHOR_NAME".to_owned(), "Carol".to_owned());

        let actual = repository_independent_env(&input).expect("independent env");
        let mut expected = HashMap::new();
        expected.insert("PATH".to_owned(), path);
        expected.insert(
            "GIT_CONFIG_PARAMETERS".to_owned(),
            "'core.abbrev'='12'".to_owned(),
        );
        expected.insert("GIT_AUTHOR_NAME".to_owned(), "Carol".to_owned());
        assert_eq!(actual, expected);
    }

    #[test]
    fn reports_git_error_when_listing_local_variables_fails() {
        let guard = broken_git("git: broken");
        let mut env = HashMap::new();
        env.insert("PATH".to_owned(), guard.0.to_string_lossy().into_owned());

        let err = repository_independent_env(&env).expect_err("expected failure");
        assert!(err.contains("git: broken"), "unexpected error: {err}");

        let err2 = repository_env(&env, &guard.0).expect_err("expected failure");
        assert!(err2.contains("git: broken"), "unexpected error: {err2}");
    }

    #[test]
    fn pins_explicit_git_dir_and_work_tree_when_start_is_outside_repo() {
        let repo = TempGuard(temp_dir("repo"));
        let outside = TempGuard(temp_dir("outside"));
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo.0)
            .status()
            .expect("git init");
        assert!(status.success());

        let real_repo = fs::canonicalize(&repo.0).expect("canonical repo");
        let real_git_dir = real_repo.join(".git");
        let path = std::env::var("PATH").unwrap_or_default();

        // Inside the repository, independent env resolves the same repository without pinning.
        let mut inside_env = HashMap::new();
        inside_env.insert("PATH".to_owned(), path.clone());
        inside_env.insert(
            "GIT_DIR".to_owned(),
            real_git_dir.to_string_lossy().into_owned(),
        );
        let resolved_inside = repository_env(&inside_env, &real_repo).expect("inside env");
        assert!(!resolved_inside.contains_key("GIT_DIR"));
        assert!(!resolved_inside.contains_key("GIT_WORK_TREE"));

        // Starting from outside the repository with GIT_DIR and GIT_WORK_TREE set preserves them.
        let mut pinned_env = HashMap::new();
        pinned_env.insert("PATH".to_owned(), path);
        pinned_env.insert(
            "GIT_DIR".to_owned(),
            real_git_dir.to_string_lossy().into_owned(),
        );
        pinned_env.insert(
            "GIT_WORK_TREE".to_owned(),
            real_repo.to_string_lossy().into_owned(),
        );
        let resolved_outside = repository_env(&pinned_env, &outside.0).expect("outside env");
        assert_eq!(
            resolved_outside.get("GIT_DIR").map(String::as_str),
            Some(real_git_dir.to_string_lossy().as_ref())
        );
        assert_eq!(
            resolved_outside.get("GIT_WORK_TREE").map(String::as_str),
            Some(real_repo.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn clear_local_git_env_unifies_rev_parse_and_fallback_vars_while_preserving_git_config() {
        let fallback_only = merge_local_git_env_vars(None);
        for expected in [
            "GIT_DIR",
            "GIT_QUARANTINE_PATH",
            "GIT_REPLACE_REF_BASE",
            "GIT_SHALLOW_FILE",
            "GIT_WORK_TREE",
        ] {
            assert!(
                fallback_only.iter().any(|v| v == expected),
                "missing fallback variable {expected}"
            );
        }

        let merged = merge_local_git_env_vars(Some(
            b"GIT_DIR\nGIT_FUTURE_LOCAL_VAR\nGIT_CONFIG\nGIT_CONFIG_PARAMETERS\nGIT_CONFIG_COUNT\n",
        ));
        assert!(merged.iter().any(|v| v == "GIT_FUTURE_LOCAL_VAR"));
        assert!(merged.iter().any(|v| v == "GIT_SHALLOW_FILE"));
        assert!(!merged.iter().any(|v| v.starts_with("GIT_CONFIG")));

        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf '%s|%s|%s|%s|%s' \"${GIT_DIR:-}\" \"${GIT_REPLACE_REF_BASE:-}\" \"${GIT_SHALLOW_FILE:-}\" \"${GIT_QUARANTINE_PATH:-}\" \"${GIT_CONFIG_PARAMETERS:-}\"",
        ])
        .env("GIT_DIR", "/bad/.git")
        .env("GIT_REPLACE_REF_BASE", "refs/replace/")
        .env("GIT_SHALLOW_FILE", "/bad/shallow")
        .env("GIT_QUARANTINE_PATH", "/bad/quarantine")
        .env("GIT_CONFIG_PARAMETERS", "'core.abbrev'='12'");
        clear_local_git_env(&mut cmd);

        let out = cmd.output().expect("run sh");
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "||||'core.abbrev'='12'"
        );
    }
}
