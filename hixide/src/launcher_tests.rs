//! Tests of the `hixide` launcher script and the `build.pl` helper it runs,
//! against a fake checkout whose `cargo` is a shell script.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const FAKE_CARGO: &str = r#"#!/bin/sh
printf 'TARGET=%s\nARGS=%s\n' "${CARGO_TARGET_DIR:-}" "$*" >> "$(dirname "$0")/cargo.log"
printf 'NOISY CARGO STDOUT\n'
if [ -n "${FAKE_CARGO_TOUCH:-}" ]; then
  touch "${FAKE_CARGO_TOUCH}"
fi
if [ -n "${FAKE_CARGO_FIFO:-}" ]; then
  printf '    Blocking waiting for file lock on build directory\n' >&2
  read line < "${FAKE_CARGO_FIFO}-1"
  printf '%s\n' '{"reason":"compiler-artifact","package_id":"registry+https://github.com/rust-lang/crates.io-index#ring@0.17.14","target":{"kind":["lib"],"name":"ring"},"fresh":true}'
  printf '   Compiling hixide v0.1.0 (/hixide)\n' >&2
  read line < "${FAKE_CARGO_FIFO}-2"
fi
if [ -n "${FAKE_CARGO_FAIL:-}" ]; then
  printf 'error: boom\n' >&2
  exit 101
fi
"#;

/// A checkout holding the launcher, `build.pl`, a stub `target/release/hixide`
/// that prints its arguments, and a build stamp newer than every source file.
/// Its path is not ASCII, as a checkout's path may not be.
struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    path_env: String,
}

impl Fixture {
    fn new() -> Self {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "hixide-launcher-tést-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let repo = root.join("repo");
        let fake_bin = root.join("fake-bin");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("target/release")).unwrap();
        std::fs::create_dir_all(&fake_bin).unwrap();

        for name in ["hixide", "build.pl"] {
            std::fs::copy(
                concat!(env!("CARGO_MANIFEST_DIR"), "/").to_owned() + name,
                repo.join(name),
            )
            .unwrap();
        }
        write_executable(&repo.join("hixide"), None);
        std::fs::write(repo.join("Cargo.toml"), "[package]\nname = \"hixide\"\n").unwrap();
        std::fs::write(repo.join("Cargo.lock"), "# lock\n").unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn run() {}\n").unwrap();
        std::fs::write(repo.join("src/tests.rs"), "#[test] fn smoke() {}\n").unwrap();
        write_executable(
            &repo.join("target/release/hixide"),
            Some("#!/bin/sh\nprintf 'stub:%s\\n' \"$*\"\n"),
        );
        write_executable(&fake_bin.join("cargo"), Some(FAKE_CARGO));
        std::fs::write(repo.join("target/release/.hixide.stamp"), "").unwrap();

        set_mtime(
            "202001010000",
            &[
                &repo.join("Cargo.toml"),
                &repo.join("Cargo.lock"),
                &repo.join("src/lib.rs"),
            ],
        );
        set_mtime(
            "202001010001",
            &[&repo.join("target/release/.hixide.stamp")],
        );

        let inherited_path = std::env::var("PATH").unwrap_or_default();
        let path_env = format!("{}:{inherited_path}", fake_bin.display());
        Fixture {
            root,
            repo,
            path_env,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.repo.join(relative)
    }

    fn launcher(&self, args: &[&str]) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .arg(self.path("hixide"))
            .args(args)
            .env("PATH", &self.path_env);
        for name in [
            "FAKE_CARGO_TOUCH",
            "FAKE_CARGO_FIFO",
            "FAKE_CARGO_FAIL",
            "NO_COLOR",
        ] {
            command.env_remove(name);
        }
        command
    }

    fn run(&self, command: &mut Command) -> (bool, String, String) {
        let out = command.stdin(Stdio::null()).output().expect("run launcher");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn cargo_log(&self) -> String {
        std::fs::read_to_string(self.root.join("fake-bin/cargo.log")).unwrap_or_default()
    }

    fn cargo_runs(&self) -> usize {
        self.cargo_log().matches("ARGS=").count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn write_executable(path: &Path, contents: Option<&str>) {
    if let Some(contents) = contents {
        std::fs::write(path, contents).unwrap();
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn set_mtime(timestamp: &str, paths: &[&Path]) {
    let status = Command::new("touch")
        .arg("-t")
        .arg(timestamp)
        .args(paths)
        .status()
        .expect("run touch -t");
    assert!(status.success(), "touch -t {timestamp} failed");
}

fn touch_now(path: &Path) {
    assert!(Command::new("touch").arg(path).status().unwrap().success());
}

/// Makes the named pipes that the fake cargo reads a line from, one at each
/// of its two steps, when `FAKE_CARGO_FIFO` names PATH. Each step has a pipe
/// of its own, so a step cannot let the fake cargo past the step after it.
fn make_fifos(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    for n in 1..=2 {
        let c_path = std::ffi::CString::new(step_path(path, n).as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    }
}

fn step_path(path: &Path, n: u32) -> std::ffi::OsString {
    let mut step_path = path.as_os_str().to_owned();
    step_path.push(format!("-{n}"));
    step_path
}

/// Lets the fake cargo past step N.
fn step(path: &Path, n: u32) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(step_path(path, n))
        .unwrap()
        .write_all(b"\n")
        .unwrap();
}

/// Opens a pseudo-terminal COLUMNS wide, returning the side this test reads
/// and the side the launcher writes its standard error to.
fn open_pty(columns: u16) -> (std::fs::File, OwnedFd) {
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    assert_eq!(
        unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        },
        0,
        "openpty failed"
    );
    // Processes that tests running alongside start must not hold the
    // terminal open.
    for fd in [master, slave] {
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            -1
        );
    }
    unsafe {
        (
            std::fs::File::from(OwnedFd::from_raw_fd(master)),
            OwnedFd::from_raw_fd(slave),
        )
    }
}

/// Appends what the terminal shows to SCREEN until the part of it from byte
/// FROM on contains NEEDLE.
fn read_until(master: &mut std::fs::File, screen: &mut Vec<u8>, from: usize, needle: &str) {
    let mut chunk = [0u8; 4096];
    while !String::from_utf8_lossy(&screen[from..]).contains(needle) {
        let n = master.read(&mut chunk).unwrap();
        assert!(
            n > 0,
            "terminal closed before {needle:?}: {:?}",
            String::from_utf8_lossy(screen)
        );
        screen.extend_from_slice(&chunk[..n]);
    }
}

/// Appends what the terminal shows to SCREEN until every writer has closed it.
fn read_to_close(master: &mut std::fs::File, screen: &mut Vec<u8>) {
    let mut chunk = [0u8; 4096];
    loop {
        match master.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => screen.extend_from_slice(&chunk[..n]),
        }
    }
}

/// Splits what the terminal showed into frames, without escape sequences.
fn frames(screen: &str) -> Vec<String> {
    let ansi = regex::Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").unwrap();
    screen
        .split('\r')
        .map(|frame| ansi.replace_all(frame, "").into_owned())
        .filter(|frame| !frame.is_empty())
        .collect()
}

#[test]
fn launcher_skips_test_mtimes_and_isolates_cargo_stdout_and_target_dir() {
    let fixture = Fixture::new();
    let poison_target = fixture.root.join("poison-target");

    // Test files and the src/ directory itself are newer than the stamp, but
    // none of them is a reason to build. HIXIDE_LIST_CHANGES in the caller's
    // environment does not stop hixide from running.
    set_mtime(
        "202001010002",
        &[&fixture.path("src/tests.rs"), &fixture.path("src")],
    );
    let (ok, stdout, stderr) = fixture.run(
        fixture
            .launcher(&["--plain", "alpha"])
            .env("CARGO_TARGET_DIR", &poison_target)
            .env("HIXIDE_LIST_CHANGES", "1"),
    );
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, "stub:--plain alpha\n");
    assert_eq!(stderr, "");
    assert_eq!(fixture.cargo_runs(), 0, "test files must not invoke cargo");

    // A newer src/lib.rs builds, with cargo's output kept off standard output
    // and the target directory pinned to the checkout's.
    set_mtime("202001010003", &[&fixture.path("src/lib.rs")]);
    let (ok, stdout, stderr) = fixture.run(
        fixture
            .launcher(&["--plain", "beta"])
            .env("CARGO_TARGET_DIR", &poison_target),
    );
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, "stub:--plain beta\n");
    assert_eq!(stderr, "hixide: compiling because src/lib.rs changed\n");

    let expected_target = std::fs::canonicalize(&fixture.repo).unwrap().join("target");
    let logged = fixture.cargo_log();
    assert!(
        !logged.contains(&*poison_target.to_string_lossy()),
        "caller CARGO_TARGET_DIR leaked into cargo invocation: {logged}"
    );
    assert!(
        logged.contains(&format!("TARGET={}\n", expected_target.display())),
        "{logged}"
    );
    assert!(
        logged.contains(&format!("--target-dir {}", expected_target.display())),
        "{logged}"
    );

    // The next build's notice says how long this one took.
    touch_now(&fixture.path("Cargo.toml"));
    let (ok, _, stderr) = fixture.run(&mut fixture.launcher(&[]));
    assert!(ok, "stderr: {stderr}");
    assert_eq!(
        stderr,
        "hixide: compiling because Cargo.toml changed (the last build took 0:00)\n"
    );

    // A dash-prefixed symbolic link to the launcher in a checkout without
    // Cargo.lock resolves cleanly and preserves arguments.
    std::fs::remove_file(fixture.path("Cargo.lock")).unwrap();
    let dash_link = fixture.root.join("-hixide");
    std::os::unix::fs::symlink(fixture.path("hixide"), &dash_link).unwrap();
    let (ok, stdout, stderr) = fixture.run(
        Command::new("/bin/sh")
            .current_dir(&fixture.root)
            .args(["--", "-hixide", "--plain", "gamma"])
            .env("PATH", &fixture.path_env),
    );
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, "stub:--plain gamma\n");
}

#[test]
fn launcher_reports_failed_builds_and_rebuilds_files_saved_during_a_build() {
    let fixture = Fixture::new();
    touch_now(&fixture.path("src/lib.rs"));

    // A failed build prints everything cargo printed, and does not run hixide.
    let (ok, stdout, stderr) = fixture.run(fixture.launcher(&["x"]).env("FAKE_CARGO_FAIL", "1"));
    assert!(!ok);
    assert_eq!(stdout, "");
    assert!(
        stderr.starts_with("hixide: compiling because src/lib.rs changed\n"),
        "{stderr}"
    );
    assert!(stderr.contains("\nerror: boom\n"), "{stderr}");
    assert!(stderr.contains("\nNOISY CARGO STDOUT\n"), "{stderr}");
    assert!(
        stderr.ends_with("\nhixide: cargo build failed with exit status 101\n"),
        "{stderr}"
    );
    assert_eq!(fixture.cargo_runs(), 1);

    // The failure left the stamp alone, so the next launch builds again. A
    // file saved while that build runs makes the launch after it build too.
    let (ok, stdout, stderr) = fixture.run(
        fixture
            .launcher(&["y"])
            .env("FAKE_CARGO_TOUCH", fixture.path("src/display.rs")),
    );
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, "stub:y\n");
    assert_eq!(fixture.cargo_runs(), 2);

    let (ok, _, stderr) = fixture.run(&mut fixture.launcher(&[]));
    assert!(ok, "stderr: {stderr}");
    assert_eq!(
        stderr,
        "hixide: compiling because src/display.rs changed (the last build took 0:00)\n"
    );
    assert_eq!(fixture.cargo_runs(), 3);

    let (ok, _, stderr) = fixture.run(&mut fixture.launcher(&[]));
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stderr, "");
    assert_eq!(fixture.cargo_runs(), 3);

    // Vendored crates are sources too.
    std::fs::create_dir_all(fixture.path("vendor/grammar/src")).unwrap();
    std::fs::write(fixture.path("vendor/grammar/src/scanner.c"), "int x;\n").unwrap();
    let (ok, _, stderr) = fixture.run(&mut fixture.launcher(&[]));
    assert!(ok, "stderr: {stderr}");
    assert!(
        stderr.starts_with("hixide: compiling because vendor/grammar/src/scanner.c changed"),
        "{stderr}"
    );
    assert_eq!(fixture.cargo_runs(), 4);

    touch_now(&fixture.path("src/café.rs"));
    let (ok, _, stderr) = fixture.run(&mut fixture.launcher(&[]));
    assert!(ok, "stderr: {stderr}");
    assert!(
        stderr.starts_with("hixide: compiling because src/café.rs changed"),
        "{stderr}"
    );
}

#[test]
fn launcher_blocked_on_the_build_lock_names_the_build_it_waits_for() {
    let fixture = Fixture::new();
    touch_now(&fixture.path("src/lib.rs"));
    let fifo = fixture.root.join("cargo-steps");
    make_fifos(&fifo);

    let spawn = |command: &mut Command| {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut builder = spawn(fixture.launcher(&["a"]).env("FAKE_CARGO_FIFO", &fifo));
    let mut builder_stderr = BufReader::new(builder.stderr.take().unwrap());
    let mut line = String::new();
    builder_stderr.read_line(&mut line).unwrap();
    assert_eq!(line, "hixide: compiling because src/lib.rs changed\n");

    // A second launcher waits for the first one's lock, and after a second
    // says which process it waits for and what that process is doing.
    let mut waiter = spawn(&mut fixture.launcher(&["b"]));
    let mut waiter_stderr = BufReader::new(waiter.stderr.take().unwrap());
    line.clear();
    waiter_stderr.read_line(&mut line).unwrap();
    let notice = regex::Regex::new(
        r"^hixide: waiting for process (\d+) to finish building hixide \(another cargo holds the build directory, 0:0\d, src/lib\.rs changed\)\n$",
    )
    .unwrap();
    let pid: u32 = notice.captures(&line).unwrap_or_else(|| panic!("{line:?}"))[1]
        .parse()
        .unwrap();
    let status = std::fs::read_to_string(fixture.path("target/.hixide-build.status")).unwrap();
    let lines: Vec<&str> = status.lines().collect();
    assert_eq!(lines[0], pid.to_string());
    assert!(
        lines[2].starts_with("\x1b[1manother cargo holds the build directory\x1b[0m"),
        "a launcher off a terminal still publishes colors for waiters on one: {status:?}"
    );
    assert_ne!(
        pid,
        builder.id(),
        "the process named holds the lock, not its shell"
    );
    assert_eq!(fixture.cargo_runs(), 1);

    // Once the first launcher's build finishes, the second finds nothing left
    // to build.
    step(&fifo, 1);
    step(&fifo, 2);
    let read_all = |child: &mut std::process::Child,
                    stderr: &mut BufReader<std::process::ChildStderr>| {
        let (mut out, mut err) = (String::new(), String::new());
        stderr.read_to_string(&mut err).unwrap();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert!(child.wait().unwrap().success());
        (out, err)
    };
    assert_eq!(
        read_all(&mut builder, &mut builder_stderr),
        ("stub:a\n".into(), String::new())
    );
    assert_eq!(
        read_all(&mut waiter, &mut waiter_stderr),
        ("stub:b\n".into(), String::new())
    );
    assert_eq!(fixture.cargo_runs(), 1);
    assert!(!fixture.path("target/.hixide-build.status").exists());
}

#[test]
fn launcher_that_waited_for_the_lock_holds_it_while_it_builds() {
    let fixture = Fixture::new();
    touch_now(&fixture.path("src/lib.rs"));
    let fifo = fixture.root.join("cargo-steps");
    make_fifos(&fifo);
    let lock_path = fixture.path("target/.hixide-build.lock");
    let flock = |file: &std::fs::File, operation| unsafe {
        libc::flock(std::os::fd::AsRawFd::as_raw_fd(file), operation)
    };
    let lock = std::fs::File::create(&lock_path).unwrap();
    assert_eq!(flock(&lock, libc::LOCK_EX), 0);

    let mut child = fixture
        .launcher(&["c"])
        .env("FAKE_CARGO_FIFO", &fifo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "hixide: waiting for another launcher to finish building hixide\n"
    );

    drop(lock);
    line.clear();
    stderr.read_line(&mut line).unwrap();
    assert_eq!(line, "hixide: compiling because src/lib.rs changed\n");
    let probe = std::fs::OpenOptions::new()
        .append(true)
        .open(&lock_path)
        .unwrap();
    assert_eq!(
        flock(&probe, libc::LOCK_EX | libc::LOCK_NB),
        -1,
        "the building launcher holds the lock"
    );

    step(&fifo, 1);
    step(&fifo, 2);
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "");
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(stdout, "stub:c\n");
    assert_eq!(fixture.cargo_runs(), 1);
    assert_eq!(flock(&probe, libc::LOCK_EX | libc::LOCK_NB), 0);
}

#[test]
fn launcher_draws_one_animated_status_line_on_a_terminal() {
    let fixture = Fixture::new();
    touch_now(&fixture.path("src/lib.rs"));
    std::fs::write(
        fixture.path("target/.hixide-build.stats"),
        "hixide_seconds=600\nlast_seconds=610\nunits=1\n",
    )
    .unwrap();
    let fifo = fixture.root.join("cargo-steps");
    make_fifos(&fifo);
    let (mut master, slave) = open_pty(80);

    let mut command = fixture.launcher(&["w"]);
    command
        .env("FAKE_CARGO_FIFO", &fifo)
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(slave));
    let mut child = command.spawn().unwrap();
    drop(command);

    let mut screen = Vec::new();
    read_until(&mut master, &mut screen, 0, "holds the build directory");

    step(&fifo, 1);
    read_until(&mut master, &mut screen, 0, " of ~");
    step(&fifo, 2);
    read_to_close(&mut master, &mut screen);
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(stdout, "stub:w\n");

    let screen = String::from_utf8(screen).unwrap();
    assert!(
        screen.starts_with("\x1b[?25l\r"),
        "cursor hidden first: {screen:?}"
    );
    assert!(
        screen.ends_with("\r\x1b[K\x1b[?25h"),
        "line cleared and cursor shown last: {screen:?}"
    );
    assert!(
        !screen.contains('\n'),
        "status stays on one line: {screen:?}"
    );
    assert!(
        screen.contains("\x1b[38;5;"),
        "status is colored: {screen:?}"
    );
    let frames = frames(&screen);
    assert!(
        frames.iter().all(|frame| frame.chars().count() <= 79),
        "{frames:#?}"
    );
    assert!(
        frames[0].starts_with(|c| "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".contains(c)),
        "{frames:#?}"
    );
    assert!(
        frames.iter().any(|frame| frame.ends_with(
            " hixide  another cargo holds the build directory  0:00  src/lib.rs changed"
        )),
        "{frames:#?}"
    );
    let hixide_frame = frames
        .iter()
        .find(|frame| frame.contains(" of ~"))
        .expect("a frame estimating the hixide crate's compile");
    assert!(
        hixide_frame.contains(" hixide  compiling hixide  ━"),
        "{hixide_frame}"
    );
    assert!(
        regex::Regex::new(r"  0%  0:0\d of ~10:0\d  src/…$")
            .unwrap()
            .is_match(hixide_frame),
        "{hixide_frame}"
    );

    let stats = std::fs::read_to_string(fixture.path("target/.hixide-build.stats")).unwrap();
    assert!(stats.contains("units=1\n"), "{stats}");
    assert!(!stats.contains("hixide_seconds=600\n"), "{stats}");
}

#[test]
fn helper_stopped_on_a_terminal_shows_the_cursor_until_it_continues() {
    let fixture = Fixture::new();
    touch_now(&fixture.path("src/lib.rs"));
    let fifo = fixture.root.join("cargo-steps");
    make_fifos(&fifo);
    let (mut master, slave) = open_pty(80);

    // The helper runs as this test's own child, so that the test can wait
    // for it to stop.
    let repo = std::fs::canonicalize(&fixture.repo).unwrap();
    let mut command = Command::new("perl");
    command
        .arg(repo.join("build.pl"))
        .arg(&repo)
        .arg(repo.join("hixide"))
        .arg(fixture.root.join("fake-bin/cargo"))
        .env("PATH", &fixture.path_env)
        .env("FAKE_CARGO_FIFO", &fifo)
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(slave));
    let mut child = command.spawn().unwrap();
    drop(command);
    let pid = libc::pid_t::try_from(child.id()).unwrap();

    let mut screen = Vec::new();
    read_until(&mut master, &mut screen, 0, "holds the build directory");
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTSTP) }, 0);
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(pid, &raw mut status, libc::WUNTRACED) },
        pid
    );
    assert!(libc::WIFSTOPPED(status), "stopped: {status:#x}");
    read_until(&mut master, &mut screen, 0, "\r\x1b[K\x1b[?25h");
    let stopped_at = screen.len();

    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    read_until(&mut master, &mut screen, stopped_at, "\x1b[?25l\r");
    step(&fifo, 1);
    step(&fifo, 2);
    read_to_close(&mut master, &mut screen);
    assert!(child.wait().unwrap().success());
    assert_eq!(fixture.cargo_runs(), 1);
}

#[test]
fn launcher_interrupted_while_waiting_on_a_terminal_restores_the_cursor() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};

    let fixture = Fixture::new();
    touch_now(&fixture.path("src/lib.rs"));
    let lock = std::fs::File::create(fixture.path("target/.hixide-build.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) },
        0
    );
    let (mut master, slave) = open_pty(40);

    let mut command = fixture.launcher(&["v"]);
    command
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(slave));
    // The terminal becomes the launcher's controlling terminal, so that a
    // typed Ctrl-C interrupts it.
    unsafe {
        command.pre_exec(|| {
            let steal: libc::c_int = 0;
            if libc::setsid() < 0 || libc::ioctl(2, libc::TIOCSCTTY.into(), steal) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(command);

    let mut screen = Vec::new();
    read_until(&mut master, &mut screen, 0, "waiting 0:01");
    master.write_all(b"\x03").unwrap();
    read_to_close(&mut master, &mut screen);
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGINT));
    assert_eq!(fixture.cargo_runs(), 0);

    let screen = String::from_utf8_lossy(&screen);
    let hidden = screen
        .rfind("\x1b[?25l")
        .expect("cursor hidden while waiting");
    let shown = screen.rfind("\x1b[?25h").expect("cursor shown again");
    assert!(shown > hidden, "{screen:?}");
    assert!(
        frames(&screen)
            .iter()
            .any(|frame| frame.contains(" hixide  waiting 0:01  for another la…")),
        "{screen:?}"
    );
    let escapes = regex::Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").unwrap();
    assert!(
        escapes
            .find_iter(&screen)
            .all(|escape| ["\x1b[?25l", "\x1b[?25h", "\x1b[K"].contains(&escape.as_str())),
        "NO_COLOR leaves only cursor and line control: {screen:?}"
    );
    drop(lock);
}
