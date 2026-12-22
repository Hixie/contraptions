use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::marker::PhantomData;
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::ansi::{CSI, Rgb, term};
use crate::blame::{BlameCancel, BlameLine, BlameRunner, blame_runner};
use crate::diffdoc::{
    CompletedDiffSection, DeferredSectionHighlighter, SectionBatchMsg,
    start_section_highlight_workers,
};
use crate::editsource::EditableSource;
use crate::errors::ViewError;
use crate::filegateway::{FileGateway, real_file_gateway};
use crate::github::{
    CreateRequest, GitHubApi, MergeRequest, PullRequest, PullRequestService, PullRequestTarget,
    ServiceError, github_api, github_token, listed_pull_request, pull_request_target,
    pull_request_text, pull_request_url, read_pull_request_list,
};
use crate::github_relay::{CancelToken, GitHubDelivery, RelayConnect, relay_address};
use crate::keys::decode_keys;
use crate::languages::{DefTarget, Semantics};
use crate::model::{Document, Line};
use crate::pullrequest::{
    is_pull_request_url, merged_pull_request, opened_pull_request, pushed_head,
    watch_for_pull_request,
};
use crate::push::{
    PushIo, PushOutcome, PushedBranch, RealPushIo, RealPushIoOptions, describe_push,
    open_in_browser, open_page, push_branch_with, push_refused, real_push_io, settle_both,
};
use crate::render::{ViewState, cursor_screen_pos, render_frame};
use crate::session::{BlameLoad, PushedFrame, Session, SessionOptions};
use crate::settings::{PullRequestTool, ViewSettings, read_settings, save_settings};
use crate::tasklog::{
    EndStep, StepKind, TaskOutput, TaskPart, TaskText, link, name, pull_request, quote, say, words,
};
use crate::theme::ui;
use crate::touchgate::{TouchGateIo, touch_gate};

/// Idle gap after the last keystroke before the deferred structure re-parse runs.
pub const REPARSE_DEBOUNCE_MS: u64 = 150;

/// Gap between frames while the lines a Ctrl-L revealed land, one per frame.
pub const REVEAL_FRAME_MS: u64 = 16;

/// How long a prompt button stays drawn pushed after activation before its result shows.
pub const PUSH_FRAME_MS: u64 = 90;

/// How long a self-expiring status message stands before disappearing.
pub const MESSAGE_LINGER_MS: u64 = 2000;

/// Gap between frames of a running step's spinner in the task dialog or status bar.
pub const SPINNER_FRAME_MS: u64 = 150;

const SYNC_START: &str = "\x1b[?2026h";
const SYNC_END: &str = "\x1b[?2026l";

const RETRY_CREATE: &str = "Create PR";
const RETRY_MERGE: &str = "Merge PR";
const RETRY_PUSH: &str = "Retry push";
const MAX_DECODE_LEFTOVER_BYTES: usize = crate::keys::MAX_PENDING_PASTE_BYTES + 1024;

/// Options configuring an interactive pager session and any deferred background highlighting.
#[derive(Default)]
pub struct PagerOptions {
    pub session: SessionOptions,
    pub section_highlighter: Option<Arc<DeferredSectionHighlighter>>,
    pub parses_ended: Option<Box<dyn FnOnce() + Send>>,
}

/// Process signals handled by the interactive pager.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PagerSignal {
    SigInt,
    SigTerm,
    SigWinch,
}

impl PagerSignal {
    fn raw_signum(self) -> libc::c_int {
        match self {
            Self::SigInt => libc::SIGINT,
            Self::SigTerm => libc::SIGTERM,
            Self::SigWinch => libc::SIGWINCH,
        }
    }

    fn from_signum(sig: u8) -> Option<Self> {
        let code = libc::c_int::from(sig);
        if code == libc::SIGINT {
            Some(Self::SigInt)
        } else if code == libc::SIGTERM {
            Some(Self::SigTerm)
        } else if code == libc::SIGWINCH {
            Some(Self::SigWinch)
        } else {
            None
        }
    }
}

/// Named UI timer slots managed by the pager's event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TimerSlot {
    Reparse,
    Reveal,
    Push,
    Expiry,
    Spinner,
    Key,
    Quit,
}

const ALL_TIMERS: [TimerSlot; 7] = [
    TimerSlot::Reparse,
    TimerSlot::Reveal,
    TimerSlot::Push,
    TimerSlot::Expiry,
    TimerSlot::Spinner,
    TimerSlot::Key,
    TimerSlot::Quit,
];

/// Next multiplexed event delivered to the pager driver loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PagerPollEvent {
    TtyBytes(Vec<u8>),
    TtyEof,
    TtyError(String),
    Signal(PagerSignal),
    TimerFired(TimerSlot),
    Woken,
}

/// Controlling terminal and event-multiplexing handle read by the pager loop.
pub trait PagerTty: Send {
    fn set_raw(&mut self, mode: bool) -> Result<(), String>;
    fn close(&mut self) -> Result<(), String>;
    fn waker(&self) -> Arc<dyn Fn() + Send + Sync>;
    fn set_timer(&mut self, slot: TimerSlot, delay_ms: u64);
    fn cancel_timer(&mut self, slot: TimerSlot);
    fn has_timer(&self, slot: TimerSlot) -> bool;
    fn delay(&mut self, ms: u64);
    fn next_event(&mut self) -> PagerPollEvent;
}

/// Injectable terminal, git, GitHub, touch-gate, relay, and filesystem operations.
pub trait PagerDeps: Send + Sync {
    fn open_tty(&self) -> Result<Box<dyn PagerTty>, String>;
    fn write(&self, text: &str) -> Result<(), String>;
    fn console_size(&self) -> Result<(usize, usize), String>;
    fn env(&self, key: &str) -> Option<String>;
    fn add_signal_listener(&self, signal: PagerSignal) -> Result<(), String>;
    fn remove_signal_listener(&self, signal: PagerSignal) -> Result<(), String>;
    fn exit(&self, code: i32) -> ViewError;
    fn on_grammar_load(
        &self,
        listener: Box<dyn Fn(Option<String>) + Send + Sync>,
    ) -> Box<dyn FnOnce() + Send>;
    fn push_io(
        &self,
        output: Arc<dyn TaskOutput>,
        cancel: CancelToken,
    ) -> Result<Box<dyn PushIo>, String>;
    fn git(&self, args: &[&str]) -> Option<String>;
    fn open(&self, url: &str) -> bool;
    fn github(&self) -> Arc<dyn GitHubApi>;
    fn touch_gate(&self, token: &str) -> Box<dyn PullRequestService>;
    fn pull_request_list(&self, cancel: &CancelToken) -> Result<Option<String>, String>;
    fn relay(&self, address: &str) -> Option<RelayConnect>;
    fn blame(&self) -> Arc<dyn BlameRunner>;
    fn files(&self) -> Box<dyn FileGateway>;
    fn highlight_sections(
        &self,
        highlighter: Arc<DeferredSectionHighlighter>,
        viewport_line: Arc<AtomicUsize>,
        on_batch: Box<dyn Fn(SectionBatchMsg) + Send + Sync>,
    ) -> Box<dyn FnOnce() + Send> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let handle = start_section_highlight_workers(
            highlighter,
            viewport_line,
            cancelled,
            on_batch,
        );
        Box::new(move || {
            handle.cancel();
            handle.join();
        })
    }
}

// ============================================================================
// POSIX Self-Pipe Signal Handling & Real `/dev/tty` Raw-Mode Driver
// ============================================================================

static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);
static SIGNAL_READ_FD: AtomicI32 = AtomicI32::new(-1);
static TERM_SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);
static TERM_SIGNAL_READ_FD: AtomicI32 = AtomicI32::new(-1);
static TERMINATION_SIGNAL_PENDING: AtomicBool = AtomicBool::new(false);
static REPORTING_ALL_KEYS_ACTIVE: AtomicBool = AtomicBool::new(false);
static SIGNAL_INSTALL_MUTEX: Mutex<()> = Mutex::new(());
static ACTIVE_TTY_RESTORE: Mutex<Option<(RawFd, libc::termios)>> = Mutex::new(None);
static PANIC_HOOK_INSTALLED: std::sync::Once = std::sync::Once::new();

thread_local! {
    static SUPPRESS_TERMINAL_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
}

struct PanicHookSuppressionGuard {
    prev: bool,
    _not_send: PhantomData<*const ()>,
}

impl Drop for PanicHookSuppressionGuard {
    fn drop(&mut self) {
        let _ = SUPPRESS_TERMINAL_PANIC_HOOK.try_with(|flag| flag.set(self.prev));
    }
}

/// Suppress terminal restoration in the panic hook on the calling thread while running
/// a `catch_unwind` boundary.
pub(crate) fn suppress_terminal_panic_hook() -> impl Drop {
    let prev = SUPPRESS_TERMINAL_PANIC_HOOK
        .try_with(|flag| flag.replace(true))
        .unwrap_or(false);
    PanicHookSuppressionGuard {
        prev,
        _not_send: PhantomData,
    }
}

const PANIC_RESET_WITH_POP_KEYS: &[u8] =
    b"\x1b[<u\x1b[?2004l\x1b[?1006l\x1b[?1000l\x1b[?7h\x1b[?25h\x1b]111\x07\x1b[?1049l";
const PANIC_RESET_WITHOUT_POP_KEYS: &[u8] =
    b"\x1b[?2004l\x1b[?1006l\x1b[?1000l\x1b[?7h\x1b[?25h\x1b]111\x07\x1b[?1049l";

fn restore_terminal_on_panic() {
    if SUPPRESS_TERMINAL_PANIC_HOOK
        .try_with(Cell::get)
        .unwrap_or(false)
    {
        return;
    }
    let mut guard = ACTIVE_TTY_RESTORE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((fd, termios)) = guard.take() {
        unsafe {
            let _ = libc::tcsetattr(fd, libc::TCSANOW, &raw const termios);
        }
        let reset = if REPORTING_ALL_KEYS_ACTIVE.swap(false, Ordering::AcqRel) {
            PANIC_RESET_WITH_POP_KEYS
        } else {
            PANIC_RESET_WITHOUT_POP_KEYS
        };
        let written = unsafe {
            libc::write(fd, reset.as_ptr().cast::<libc::c_void>(), reset.len())
        };
        if written < 0 && fd != libc::STDOUT_FILENO {
            unsafe {
                let _ = libc::write(
                    libc::STDOUT_FILENO,
                    reset.as_ptr().cast::<libc::c_void>(),
                    reset.len(),
                );
            }
        }
    }
}

fn install_terminal_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if SUPPRESS_TERMINAL_PANIC_HOOK.with(Cell::get) {
                return;
            }
            restore_terminal_on_panic();
            prev(info);
        }));
    });
}

/// Read end of the active POSIX signal pipe while the interactive pager is running.
pub fn signal_pipe_read_fd() -> Option<RawFd> {
    let fd = SIGNAL_READ_FD.load(Ordering::Acquire);
    (fd >= 0).then_some(fd)
}

/// Read end of the dedicated termination-signal pipe (`SIGINT` and `SIGTERM` only) while the
/// interactive pager is running.
pub fn termination_signal_pipe_read_fd() -> Option<RawFd> {
    let fd = TERM_SIGNAL_READ_FD.load(Ordering::Acquire);
    (fd >= 0).then_some(fd)
}

/// Report whether `SIGINT` or `SIGTERM` is pending without making system calls or reading the signal pipe.
pub fn has_pending_termination_signal() -> bool {
    TERMINATION_SIGNAL_PENDING.load(Ordering::Acquire)
}

extern "C" fn posix_signal_handler(sig: libc::c_int) {
    let saved_errno = unsafe { *errno_ptr() };
    let is_term = sig == libc::SIGINT || sig == libc::SIGTERM;
    if is_term {
        TERMINATION_SIGNAL_PENDING.store(true, Ordering::Release);
    }
    if (0..=255).contains(&sig) {
        let byte = sig as u8;
        let fd = SIGNAL_WRITE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            unsafe {
                let _ = libc::write(fd, (&raw const byte).cast::<libc::c_void>(), 1);
            }
        }
        if is_term {
            let term_fd = TERM_SIGNAL_WRITE_FD.load(Ordering::Relaxed);
            if term_fd >= 0 {
                unsafe {
                    let _ = libc::write(term_fd, (&raw const byte).cast::<libc::c_void>(), 1);
                }
            }
        }
    }
    unsafe {
        *errno_ptr() = saved_errno;
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly"
))]
unsafe fn errno_ptr() -> *mut libc::c_int {
    unsafe { libc::__error() }
}

#[cfg(target_os = "linux")]
unsafe fn errno_ptr() -> *mut libc::c_int {
    unsafe { libc::__errno_location() }
}

#[cfg(any(target_os = "openbsd", target_os = "netbsd", target_os = "android"))]
unsafe fn errno_ptr() -> *mut libc::c_int {
    unsafe { libc::__errno() }
}

use crate::gitenv::{WakePipe, open_nonblocking_pipe, set_cloexec as set_fd_cloexec, set_nonblock};

fn set_fd_nonblock(fd: RawFd) -> io::Result<()> {
    set_nonblock(fd, true)
}

fn drain_pipe(fd: RawFd, mut on_byte: impl FnMut(u8)) {
    if fd < 0 {
        return;
    }
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n > 0 {
            for &b in &buf[..n as usize] {
                on_byte(b);
            }
        } else if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        } else {
            break;
        }
    }
}

struct SignalHubInner {
    read_fd: RawFd,
    write_fd: RawFd,
    term_read_fd: RawFd,
    term_write_fd: RawFd,
    saved: HashMap<PagerSignal, libc::sigaction>,
}

impl SignalHubInner {
    fn new() -> io::Result<Self> {
        let (read_fd, write_fd) = open_nonblocking_pipe()?;
        let (term_read_fd, term_write_fd) = match open_nonblocking_pipe() {
            Ok(pair) => pair,
            Err(err) => {
                unsafe {
                    libc::close(read_fd);
                    libc::close(write_fd);
                }
                return Err(err);
            }
        };
        TERMINATION_SIGNAL_PENDING.store(false, Ordering::Release);
        Ok(Self {
            read_fd,
            write_fd,
            term_read_fd,
            term_write_fd,
            saved: HashMap::new(),
        })
    }

    fn install(&mut self, signal: PagerSignal) -> Result<(), String> {
        let _guard = SIGNAL_INSTALL_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.write_fd < 0 || self.term_write_fd < 0 {
            return Err("signal pipe is closed".to_owned());
        }
        SIGNAL_WRITE_FD.store(self.write_fd, Ordering::Release);
        SIGNAL_READ_FD.store(self.read_fd, Ordering::Release);
        TERM_SIGNAL_WRITE_FD.store(self.term_write_fd, Ordering::Release);
        TERM_SIGNAL_READ_FD.store(self.term_read_fd, Ordering::Release);

        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = posix_signal_handler as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        unsafe {
            libc::sigemptyset(&raw mut action.sa_mask);
        }

        let mut prev: libc::sigaction = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::sigaction(signal.raw_signum(), &raw const action, &raw mut prev) };
        if rc != 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        self.saved.entry(signal).or_insert(prev);
        Ok(())
    }

    fn restore(&mut self, signal: PagerSignal) -> Result<(), String> {
        let _guard = SIGNAL_INSTALL_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = self.saved.remove(&signal) {
            let rc = unsafe {
                libc::sigaction(signal.raw_signum(), &raw const prev, std::ptr::null_mut())
            };
            if rc != 0 {
                return Err(io::Error::last_os_error().to_string());
            }
        }
        if self.saved.is_empty() {
            if SIGNAL_WRITE_FD.load(Ordering::Acquire) == self.write_fd {
                SIGNAL_WRITE_FD.store(-1, Ordering::Release);
                SIGNAL_READ_FD.store(-1, Ordering::Release);
            }
            if TERM_SIGNAL_WRITE_FD.load(Ordering::Acquire) == self.term_write_fd {
                TERM_SIGNAL_WRITE_FD.store(-1, Ordering::Release);
                TERM_SIGNAL_READ_FD.store(-1, Ordering::Release);
            }
        }
        Ok(())
    }

    fn restore_all(&mut self) {
        let signals: Vec<PagerSignal> = self.saved.keys().copied().collect();
        for sig in signals {
            let _ = self.restore(sig);
        }
    }

    fn close_fds(&mut self) {
        self.restore_all();
        {
            let _guard = SIGNAL_INSTALL_MUTEX
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if SIGNAL_WRITE_FD.load(Ordering::Acquire) == self.write_fd {
                SIGNAL_WRITE_FD.store(-1, Ordering::Release);
                SIGNAL_READ_FD.store(-1, Ordering::Release);
            }
            if TERM_SIGNAL_WRITE_FD.load(Ordering::Acquire) == self.term_write_fd {
                TERM_SIGNAL_WRITE_FD.store(-1, Ordering::Release);
                TERM_SIGNAL_READ_FD.store(-1, Ordering::Release);
            }
        }
        TERMINATION_SIGNAL_PENDING.store(false, Ordering::Release);
        for fd_slot in [
            &mut self.write_fd,
            &mut self.read_fd,
            &mut self.term_write_fd,
            &mut self.term_read_fd,
        ] {
            if *fd_slot >= 0 {
                unsafe {
                    libc::close(*fd_slot);
                }
                *fd_slot = -1;
            }
        }
    }
}

impl Drop for SignalHubInner {
    fn drop(&mut self) {
        self.close_fds();
    }
}

struct RealTty {
    tty_fd: RawFd,
    shared_tty_fd: Arc<AtomicI32>,
    orig_termios: libc::termios,
    in_raw_mode: bool,
    closed: bool,
    wake_pipe: Option<WakePipe>,
    signals: Arc<Mutex<Option<SignalHubInner>>>,
    sig_read_fd: RawFd,
    pending_signals: VecDeque<PagerSignal>,
    timers: HashMap<TimerSlot, Instant>,
}

fn open_tty_cstr(path: *const libc::c_char) -> RawFd {
    let fd = unsafe { libc::open(path, libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if fd >= 0 {
        return fd;
    }
    unsafe { libc::open(path, libc::O_RDONLY | libc::O_NOCTTY | libc::O_CLOEXEC) }
}

/// Open the concrete terminal device attached to standard output, standard error, or standard
/// input, falling back to `/dev/tty` when all three standard streams are redirected.
fn open_controlling_tty_fd() -> Result<RawFd, io::Error> {
    for candidate_fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO, libc::STDIN_FILENO] {
        if unsafe { libc::isatty(candidate_fd) } != 1 {
            continue;
        }
        let mut name_buf = [0 as libc::c_char; 256];
        let rc = unsafe { libc::ttyname_r(candidate_fd, name_buf.as_mut_ptr(), name_buf.len()) };
        if rc != 0 || name_buf[0] == 0 {
            continue;
        }
        let cstr = unsafe { std::ffi::CStr::from_ptr(name_buf.as_ptr()) };
        if cstr.to_bytes() == b"/dev/tty" {
            continue;
        }
        let opened = open_tty_cstr(name_buf.as_ptr());
        if opened >= 0 {
            return Ok(opened);
        }
    }
    let fallback = open_tty_cstr(c"/dev/tty".as_ptr());
    if fallback >= 0 {
        Ok(fallback)
    } else {
        Err(io::Error::last_os_error())
    }
}

impl RealTty {
    fn open(
        shared_tty_fd: Arc<AtomicI32>,
        signals: Arc<Mutex<Option<SignalHubInner>>>,
    ) -> Result<Self, String> {
        let fd = open_controlling_tty_fd().map_err(|e| e.to_string())?;
        set_fd_cloexec(fd);

        if unsafe { libc::isatty(fd) } != 1 {
            unsafe {
                libc::close(fd);
            }
            return Err("not a terminal".to_owned());
        }

        let mut orig_termios: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &raw mut orig_termios) } != 0 {
            let err = io::Error::last_os_error();
            unsafe {
                libc::close(fd);
            }
            return Err(err.to_string());
        }

        if let Err(err) = set_fd_nonblock(fd) {
            unsafe {
                libc::close(fd);
            }
            return Err(err.to_string());
        }

        let wake_pipe = match WakePipe::new() {
            Ok(pipe) => pipe,
            Err(err) => {
                unsafe {
                    libc::close(fd);
                }
                return Err(err.to_string());
            }
        };

        let sig_read_fd = {
            let mut guard = signals.lock().expect("signals mutex");
            if guard.is_none() {
                match SignalHubInner::new() {
                    Ok(hub) => *guard = Some(hub),
                    Err(err) => {
                        drop(wake_pipe);
                        unsafe {
                            libc::close(fd);
                        }
                        return Err(err.to_string());
                    }
                }
            }
            guard.as_ref().expect("signal hub initialized").read_fd
        };

        shared_tty_fd.store(fd, Ordering::Release);

        Ok(Self {
            tty_fd: fd,
            shared_tty_fd,
            orig_termios,
            in_raw_mode: false,
            closed: false,
            wake_pipe: Some(wake_pipe),
            signals,
            sig_read_fd,
            pending_signals: VecDeque::new(),
            timers: HashMap::new(),
        })
    }

    fn wake_read_fd(&self) -> RawFd {
        self.wake_pipe.as_ref().map_or(-1, WakePipe::read_fd)
    }

    fn earliest_expired_timer(&self, now: Instant) -> Option<TimerSlot> {
        earliest_expired_timer(&self.timers, now)
    }

    fn next_poll_timeout_ms(&self, now: Instant) -> libc::c_int {
        next_poll_timeout_ms(&self.timers, now)
    }

    fn restore_raw_mode_quietly(&mut self) {
        *ACTIVE_TTY_RESTORE
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        if self.in_raw_mode && self.tty_fd >= 0 {
            self.in_raw_mode = false;
            unsafe {
                let _ = libc::tcsetattr(self.tty_fd, libc::TCSANOW, &raw const self.orig_termios);
            }
        }
    }

    fn sync_termination_signal_state(&self) {
        let has_queued_term = self
            .pending_signals
            .iter()
            .any(|s| matches!(s, PagerSignal::SigInt | PagerSignal::SigTerm));
        if !has_queued_term {
            TERMINATION_SIGNAL_PENDING.store(false, Ordering::Release);
            let term_fd = TERM_SIGNAL_READ_FD.load(Ordering::Acquire);
            if term_fd >= 0 {
                drain_pipe(term_fd, |_| {});
                if TERMINATION_SIGNAL_PENDING.load(Ordering::Acquire) {
                    let term_wfd = TERM_SIGNAL_WRITE_FD.load(Ordering::Acquire);
                    if term_wfd >= 0 {
                        let byte = libc::SIGINT as u8;
                        unsafe {
                            let _ = libc::write(
                                term_wfd,
                                (&raw const byte).cast::<libc::c_void>(),
                                1,
                            );
                        }
                    }
                }
            }
        }
    }

    fn release_resources(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        REPORTING_ALL_KEYS_ACTIVE.store(false, Ordering::Release);
        self.restore_raw_mode_quietly();

        if let Ok(mut guard) = self.signals.lock()
            && let Some(mut hub) = guard.take()
        {
            hub.close_fds();
        }
        self.sig_read_fd = -1;
        self.wake_pipe = None;

        if self.tty_fd >= 0 {
            let fd = self.tty_fd;
            self.tty_fd = -1;
            let _ = self.shared_tty_fd.compare_exchange(
                fd,
                -1,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            unsafe {
                libc::close(fd);
            }
        }
    }
}

impl PagerTty for RealTty {
    fn set_raw(&mut self, mode: bool) -> Result<(), String> {
        if self.tty_fd < 0 {
            return Err("terminal is closed".to_owned());
        }
        if mode {
            let mut raw = self.orig_termios;
            unsafe {
                libc::cfmakeraw(&raw mut raw);
            }
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if unsafe { libc::tcsetattr(self.tty_fd, libc::TCSANOW, &raw const raw) } != 0 {
                return Err(io::Error::last_os_error().to_string());
            }
            self.in_raw_mode = true;
            install_terminal_panic_hook();
            *ACTIVE_TTY_RESTORE
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some((self.tty_fd, self.orig_termios));
        } else if self.in_raw_mode {
            self.in_raw_mode = false;
            *ACTIVE_TTY_RESTORE
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            if unsafe { libc::tcsetattr(self.tty_fd, libc::TCSANOW, &raw const self.orig_termios) }
                != 0
            {
                return Err(io::Error::last_os_error().to_string());
            }
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), String> {
        self.release_resources();
        Ok(())
    }

    fn waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        match self.wake_pipe.as_ref() {
            Some(pipe) => Arc::new(pipe.waker()),
            None => Arc::new(|| {}),
        }
    }

    fn set_timer(&mut self, slot: TimerSlot, delay_ms: u64) {
        self.timers
            .insert(slot, Instant::now() + Duration::from_millis(delay_ms));
    }

    fn cancel_timer(&mut self, slot: TimerSlot) {
        self.timers.remove(&slot);
    }

    fn has_timer(&self, slot: TimerSlot) -> bool {
        self.timers.contains_key(&slot)
    }

    fn delay(&mut self, ms: u64) {
        if ms == 0 {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let rem = deadline.saturating_duration_since(now);
            let timeout = i32::try_from(rem.as_millis().max(1)).unwrap_or(i32::MAX);
            let mut pfd = libc::pollfd {
                fd: self.sig_read_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let nfds = if self.sig_read_fd >= 0 { 1 } else { 0 };
            let rc = unsafe { libc::poll(&raw mut pfd, nfds, timeout) };
            if rc > 0 {
                break;
            }
            if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }

    fn next_event(&mut self) -> PagerPollEvent {
        loop {
            if let Some(sig) = self.pending_signals.pop_front() {
                self.sync_termination_signal_state();
                return PagerPollEvent::Signal(sig);
            }
            if self.closed || self.tty_fd < 0 {
                return PagerPollEvent::TtyEof;
            }

            let now = Instant::now();
            let timeout_ms = self.next_poll_timeout_ms(now);
            let wake_read_fd = self.wake_read_fd();
            let fds_fit_select = [self.sig_read_fd, wake_read_fd, self.tty_fd]
                .into_iter()
                .all(|fd| fd < 0 || (fd as usize) < libc::FD_SETSIZE);

            let (rc, sig_ready, wake_ready, tty_ready, tty_hup) = if fds_fit_select {
                let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
                unsafe {
                    libc::FD_ZERO(&raw mut rfds);
                }
                let mut max_fd: RawFd = -1;
                for fd in [self.sig_read_fd, wake_read_fd, self.tty_fd] {
                    if fd >= 0 {
                        unsafe {
                            libc::FD_SET(fd, &raw mut rfds);
                        }
                        if fd > max_fd {
                            max_fd = fd;
                        }
                    }
                }
                let mut tv = libc::timeval {
                    tv_sec: if timeout_ms >= 0 {
                        (timeout_ms / 1000) as _
                    } else {
                        0
                    },
                    tv_usec: if timeout_ms >= 0 {
                        ((timeout_ms % 1000) * 1000) as _
                    } else {
                        0
                    },
                };
                let tv_ptr = if timeout_ms < 0 {
                    std::ptr::null_mut()
                } else {
                    &raw mut tv
                };
                let rc = unsafe {
                    libc::select(
                        max_fd + 1,
                        &raw mut rfds,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        tv_ptr,
                    )
                };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return PagerPollEvent::TtyError(format!(
                        "terminal event wait failed: {err}"
                    ));
                }
                let sig_r = rc > 0
                    && self.sig_read_fd >= 0
                    && unsafe { libc::FD_ISSET(self.sig_read_fd, &raw const rfds) };
                let wake_r = rc > 0
                    && wake_read_fd >= 0
                    && unsafe { libc::FD_ISSET(wake_read_fd, &raw const rfds) };
                let tty_r = rc > 0
                    && self.tty_fd >= 0
                    && unsafe { libc::FD_ISSET(self.tty_fd, &raw const rfds) };
                (rc, sig_r, wake_r, tty_r, false)
            } else {
                let mut pfds = [
                    libc::pollfd {
                        fd: self.sig_read_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_read_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: self.tty_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];

                let rc = unsafe {
                    libc::poll(
                        pfds.as_mut_ptr(),
                        pfds.len() as libc::nfds_t,
                        timeout_ms,
                    )
                };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return PagerPollEvent::TtyError(format!(
                        "terminal event poll failed: {err}"
                    ));
                }
                if rc > 0 && (pfds[2].revents & libc::POLLNVAL) != 0 {
                    return PagerPollEvent::TtyError(
                        "terminal descriptor does not support poll (POLLNVAL)".to_owned(),
                    );
                }
                (
                    rc,
                    rc > 0 && (pfds[0].revents & libc::POLLIN) != 0,
                    rc > 0 && (pfds[1].revents & libc::POLLIN) != 0,
                    rc > 0 && (pfds[2].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0,
                    rc > 0 && (pfds[2].revents & libc::POLLHUP) != 0,
                )
            };

            if sig_ready {
                drain_pipe(self.sig_read_fd, |b| {
                    if let Some(sig) = PagerSignal::from_signum(b) {
                        self.pending_signals.push_back(sig);
                    }
                });
                let popped = self.pending_signals.pop_front();
                self.sync_termination_signal_state();
                if let Some(sig) = popped {
                    return PagerPollEvent::Signal(sig);
                }
            }

            if tty_ready {
                let mut buf = [0u8; 4096];
                loop {
                    let n = unsafe {
                        libc::read(
                            self.tty_fd,
                            buf.as_mut_ptr().cast::<libc::c_void>(),
                            buf.len(),
                        )
                    };
                    if n > 0 {
                        return PagerPollEvent::TtyBytes(buf[..n as usize].to_vec());
                    }
                    if n == 0 {
                        return PagerPollEvent::TtyEof;
                    }
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.kind() == io::ErrorKind::WouldBlock {
                        if tty_hup {
                            return PagerPollEvent::TtyEof;
                        }
                        break;
                    }
                    if matches!(err.raw_os_error(), Some(code) if code == libc::EIO || code == libc::ENXIO)
                    {
                        return PagerPollEvent::TtyEof;
                    }
                    return PagerPollEvent::TtyError(format!("terminal read failed: {err}"));
                }
            }

            if wake_ready {
                drain_pipe(wake_read_fd, |_| {});
                return PagerPollEvent::Woken;
            }

            if (rc == 0 || timeout_ms == 0)
                && let Some(slot) = self.earliest_expired_timer(Instant::now())
            {
                self.timers.remove(&slot);
                return PagerPollEvent::TimerFired(slot);
            }
        }
    }
}

impl Drop for RealTty {
    fn drop(&mut self) {
        self.release_resources();
    }
}

fn earliest_expired_timer(timers: &HashMap<TimerSlot, Instant>, now: Instant) -> Option<TimerSlot> {
    let mut chosen: Option<(TimerSlot, Instant)> = None;
    for slot in ALL_TIMERS {
        if let Some(&deadline) = timers.get(&slot)
            && deadline <= now
        {
            match chosen {
                None => chosen = Some((slot, deadline)),
                Some((_, best)) if deadline < best => chosen = Some((slot, deadline)),
                _ => {}
            }
        }
    }
    chosen.map(|(slot, _)| slot)
}

fn next_poll_timeout_ms(timers: &HashMap<TimerSlot, Instant>, now: Instant) -> libc::c_int {
    let Some(earliest) = timers.values().min().copied() else {
        return -1;
    };
    let rem = earliest.saturating_duration_since(now);
    if rem.is_zero() {
        return 0;
    }
    let ms = rem.as_millis();
    let rounded = if ms == 0 { 1 } else { ms };
    i32::try_from(rounded).unwrap_or(i32::MAX)
}

fn query_winsize_fd(fd: RawFd) -> Option<(usize, usize)> {
    if fd < 0 || unsafe { libc::isatty(fd) } != 1 {
        return None;
    }
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ as _, &raw mut ws) };
    if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        Some((usize::from(ws.ws_col), usize::from(ws.ws_row)))
    } else {
        None
    }
}

/// Real terminal, git, GitHub, touch-gate, webhook-relay, and filesystem dependencies.
pub struct RealPagerDeps {
    home: PathBuf,
    tty_fd: Arc<AtomicI32>,
    signals: Arc<Mutex<Option<SignalHubInner>>>,
    repo_io: OnceLock<Result<RealPushIo, String>>,
    github: Arc<dyn GitHubApi>,
    blame: Arc<dyn BlameRunner>,
}

impl RealPagerDeps {
    pub fn new(home: PathBuf) -> Self {
        let token_source =
            Arc::new(|_cancel: &CancelToken| github_token().map_err(|e| ServiceError::Other(e.to_string())));
        Self {
            home,
            tty_fd: Arc::new(AtomicI32::new(-1)),
            signals: Arc::new(Mutex::new(None)),
            repo_io: OnceLock::new(),
            github: Arc::new(github_api(token_source)),
            blame: Arc::new(blame_runner()),
        }
    }

    fn repository(&self) -> Option<&RealPushIo> {
        self.repo_io
            .get_or_init(|| {
                real_push_io(RealPushIoOptions::new(
                    Arc::new(|_| {}),
                    Arc::new(|_, _| Box::new(|| {})),
                ))
            })
            .as_ref()
            .ok()
    }
}

impl PagerDeps for RealPagerDeps {
    fn open_tty(&self) -> Result<Box<dyn PagerTty>, String> {
        let tty = RealTty::open(Arc::clone(&self.tty_fd), Arc::clone(&self.signals))?;
        Ok(Box::new(tty))
    }

    fn write(&self, text: &str) -> Result<(), String> {
        let data = text.as_bytes();
        let mut offset = 0usize;
        while offset < data.len() {
            let written = unsafe {
                libc::write(
                    libc::STDOUT_FILENO,
                    data[offset..].as_ptr().cast::<libc::c_void>(),
                    data.len() - offset,
                )
            };
            if written < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err.to_string());
            }
            if written == 0 {
                return Err("hixide: terminal accepted no bytes.".to_owned());
            }
            offset += written as usize;
        }
        Ok(())
    }

    fn console_size(&self) -> Result<(usize, usize), String> {
        let active_tty = self.tty_fd.load(Ordering::Acquire);
        for fd in [active_tty, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            if let Some(size) = query_winsize_fd(fd) {
                return Ok(size);
            }
        }
        Err("not a terminal".to_owned())
    }

    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn add_signal_listener(&self, signal: PagerSignal) -> Result<(), String> {
        let mut guard = self.signals.lock().expect("signals mutex");
        if guard.is_none() {
            *guard = Some(SignalHubInner::new().map_err(|e| e.to_string())?);
        }
        guard.as_mut().expect("signal hub").install(signal)
    }

    fn remove_signal_listener(&self, signal: PagerSignal) -> Result<(), String> {
        let mut guard = self.signals.lock().expect("signals mutex");
        if let Some(ref mut hub) = *guard {
            hub.restore(signal)?;
        }
        Ok(())
    }

    fn exit(&self, code: i32) -> ViewError {
        std::process::exit(code)
    }

    fn on_grammar_load(
        &self,
        _listener: Box<dyn Fn(Option<String>) + Send + Sync>,
    ) -> Box<dyn FnOnce() + Send> {
        // Every compiled grammar is linked directly into the binary.
        Box::new(|| {})
    }

    fn push_io(
        &self,
        output: Arc<dyn TaskOutput>,
        cancel: CancelToken,
    ) -> Result<Box<dyn PushIo>, String> {
        let out_for_write = Arc::clone(&output);
        let out_for_step = output;
        let mut opts = RealPushIoOptions::new(
            Arc::new(move |text| out_for_write.write(text)),
            Arc::new(move |text, kind| out_for_step.step(text, kind)),
        );
        opts.cancel = Some(cancel);
        let io = real_push_io(opts)?;
        Ok(Box::new(io))
    }

    fn git(&self, args: &[&str]) -> Option<String> {
        self.repository()?.query(args)
    }

    fn open(&self, url: &str) -> bool {
        match self.repository() {
            Some(repo) => repo.open(url),
            None => open_in_browser(url),
        }
    }

    fn github(&self) -> Arc<dyn GitHubApi> {
        Arc::clone(&self.github)
    }

    fn touch_gate(&self, token: &str) -> Box<dyn PullRequestService> {
        Box::new(touch_gate(token, TouchGateIo::for_home(&self.home)))
    }

    fn pull_request_list(&self, cancel: &CancelToken) -> Result<Option<String>, String> {
        cancel.check()?;
        let list = read_pull_request_list(&self.home.join(".cache").join("github-prs.tsv"))
            .map_err(|e| e.to_string())?;
        cancel.check()?;
        Ok(list)
    }

    fn relay(&self, address: &str) -> Option<RelayConnect> {
        relay_address(address)
    }

    fn blame(&self) -> Arc<dyn BlameRunner> {
        Arc::clone(&self.blame)
    }

    fn files(&self) -> Box<dyn FileGateway> {
        real_file_gateway()
    }
}

/// Construct production [`PagerDeps`] finding user files under `$HOME`.
pub fn real_pager_deps() -> Arc<dyn PagerDeps> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    real_pager_deps_for_home(home)
}

/// Construct production [`PagerDeps`] finding user files under `home`.
pub fn real_pager_deps_for_home(home: impl Into<PathBuf>) -> Arc<dyn PagerDeps> {
    Arc::new(RealPagerDeps::new(home.into()))
}

// ============================================================================
// Internal Shared Wrappers & Background Worker Protocol
// ============================================================================

struct SharedSemantics(Arc<dyn Semantics>);

impl Semantics for SharedSemantics {
    fn type_at(&self, offset: usize) -> Option<String> {
        self.0.type_at(offset)
    }

    fn definition_of(&self, offset: usize) -> Vec<DefTarget> {
        self.0.definition_of(offset)
    }

    fn file_lines(&self, file_path: &str) -> Option<Vec<Line>> {
        self.0.file_lines(file_path)
    }

    fn prewarm(&self) {
        self.0.prewarm();
    }

    fn dispose(&self) {
        self.0.dispose();
    }
}

#[derive(Clone)]
enum RetryKind {
    Push {
        confirmed: bool,
        main: Option<String>,
    },
    CreatePr {
        branch: String,
        learned_remote: String,
        learned_branch: String,
    },
    MergePr {
        request: MergeRequest,
    },
}

impl RetryKind {
    fn label(&self) -> &'static str {
        match self {
            Self::Push { .. } => RETRY_PUSH,
            Self::CreatePr { .. } => RETRY_CREATE,
            Self::MergePr { .. } => RETRY_MERGE,
        }
    }
}

enum WorkerMsg {
    GrammarLoaded(Option<String>),
    SectionBatch(SectionBatchMsg),
    BlameFinished {
        load: BlameLoad,
        result: Result<Vec<BlameLine>, String>,
    },
    TaskWrite {
        task_id: u64,
        text: String,
    },
    TaskStepBegin {
        task_id: u64,
        step_id: u64,
        text: TaskText,
        kind: StepKind,
        show_task_end: bool,
    },
    TaskStepEnd {
        task_id: u64,
        step_id: u64,
    },
    TaskConfirmPush {
        task_id: u64,
        main: String,
        question: TaskText,
    },
    TaskConfirmLand {
        task_id: u64,
        settings: ViewSettings,
        request: MergeRequest,
    },
    TaskQuitForPr {
        task_id: u64,
        url: String,
        delay: u64,
    },
    TaskFinished {
        task_id: u64,
        summary: TaskText,
        retry: Option<RetryKind>,
    },
    WatchConnecting {
        watch_id: u64,
    },
    WatchConnected {
        watch_id: u64,
        waiting: TaskText,
    },
    WatchStopped {
        watch_id: u64,
        reason: TaskText,
        redraw: bool,
    },
    WatchMatched {
        watch_id: u64,
        url: String,
        quit_delay: u64,
    },
}

#[derive(Clone)]
struct WorkerChannel {
    tx: Sender<WorkerMsg>,
    waker: Arc<dyn Fn() + Send + Sync>,
}

impl WorkerChannel {
    fn send(&self, msg: WorkerMsg) {
        if self.tx.send(msg).is_ok() {
            (self.waker)();
        }
    }
}

struct TaskChannelOutput {
    task_id: u64,
    next_step_id: Arc<AtomicU64>,
    chan: WorkerChannel,
}

impl TaskChannelOutput {
    fn begin_step(&self, text: TaskText, kind: StepKind, show_task_end: bool) -> EndStep {
        let step_id = self.next_step_id.fetch_add(1, Ordering::Relaxed);
        self.chan.send(WorkerMsg::TaskStepBegin {
            task_id: self.task_id,
            step_id,
            text,
            kind,
            show_task_end,
        });
        let chan = self.chan.clone();
        let task_id = self.task_id;
        Box::new(move || {
            chan.send(WorkerMsg::TaskStepEnd { task_id, step_id });
        })
    }
}

impl TaskOutput for TaskChannelOutput {
    fn write(&self, text: &str) {
        self.chan.send(WorkerMsg::TaskWrite {
            task_id: self.task_id,
            text: text.to_owned(),
        });
    }

    fn step(&self, text: TaskText, kind: StepKind) -> EndStep {
        self.begin_step(text, kind, false)
    }
}

fn failure_text(message: &str) -> TaskText {
    words(format!("{message}."))
}

fn service_failure_text(err: &ServiceError) -> TaskText {
    match err {
        ServiceError::Refusal(refusal) => {
            let status = refusal.status().to_string();
            let reason = refusal.reason();
            if reason.is_empty() {
                let mut parts = vec![TaskPart::Words("GitHub answered ".to_owned())];
                parts.extend(name(status));
                parts.push(TaskPart::Words(".".to_owned()));
                say(parts)
            } else {
                let mut parts = vec![TaskPart::Words("GitHub answered ".to_owned())];
                parts.extend(name(status));
                parts.push(TaskPart::Words(": ".to_owned()));
                parts.extend(quote(reason));
                say(parts)
            }
        }
        ServiceError::Aborted(msg) | ServiceError::Other(msg) => failure_text(msg),
    }
}

enum TaskError {
    Service(ServiceError),
    Message(String),
}

impl TaskError {
    fn is_retryable(&self) -> bool {
        match self {
            Self::Service(s) => s.is_retryable(),
            Self::Message(_) => true,
        }
    }

    fn to_task_text(&self) -> TaskText {
        match self {
            Self::Service(s) => service_failure_text(s),
            Self::Message(m) => failure_text(m),
        }
    }
}

impl From<ServiceError> for TaskError {
    fn from(value: ServiceError) -> Self {
        Self::Service(value)
    }
}

impl From<String> for TaskError {
    fn from(value: String) -> Self {
        Self::Message(value)
    }
}

enum PullRequestLookup<T> {
    Open(PullRequest),
    Missing(T),
}

fn look_for_pull_request<T, F>(
    deps: &dyn PagerDeps,
    out: &TaskChannelOutput,
    target: &PullRequestTarget,
    cancel: &CancelToken,
    alongside: F,
) -> Result<PullRequestLookup<T>, TaskError>
where
    T: Send,
    F: FnOnce() -> Result<T, TaskError> + Send,
{
    let mut step_parts = vec![TaskPart::Words(
        "Looking for the pull request of ".to_owned(),
    )];
    step_parts.extend(name(&target.branch));
    step_parts.push(TaskPart::Words(" in ".to_owned()));
    step_parts.extend(name(&target.repository));
    let looking = out.step(say(step_parts), StepKind::Work);

    let list = deps.pull_request_list(cancel).map_err(TaskError::Message)?;
    if let Some(ref raw_list) = list
        && let Some(listed) = listed_pull_request(raw_list, target)
    {
        looking();
        return Ok(PullRequestLookup::Open(listed));
    }

    let github = deps.github();
    let (also, found) = settle_both(alongside, move || -> Result<Option<PullRequest>, TaskError> {
        let found = github.find(target, cancel)?;
        looking();
        Ok(found)
    })?;

    match found {
        Some(pr) => Ok(PullRequestLookup::Open(pr)),
        None => Ok(PullRequestLookup::Missing(also)),
    }
}

struct ActiveWatchSlot {
    next_id: AtomicU64,
    active: Mutex<Option<(u64, CancelToken)>>,
}

impl ActiveWatchSlot {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            active: Mutex::new(None),
        }
    }

    fn allocate(&self, token: CancelToken) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let prev = self.active.lock().expect("watch slot mutex").replace((id, token));
        if let Some((_, old_tok)) = prev {
            old_tok.cancel();
        }
        id
    }

    fn current_id(&self) -> u64 {
        self.active
            .lock()
            .expect("watch slot mutex")
            .as_ref()
            .map_or(0, |(id, _)| *id)
    }

    fn stop(&self) {
        if let Some((_, tok)) = self.active.lock().expect("watch slot mutex").take() {
            tok.cancel();
        }
    }
}

type DeliveryMatcher = Box<dyn FnMut(&GitHubDelivery) -> Option<String> + Send>;

fn start_watching_on_worker(
    deps: &Arc<dyn PagerDeps>,
    chan: &WorkerChannel,
    watch_slot: &Arc<ActiveWatchSlot>,
    settings: &ViewSettings,
    task_cancel: &CancelToken,
    waiting: TaskText,
    matcher_opt: Option<DeliveryMatcher>,
) {
    if !settings.quit_on_pull_request {
        return;
    }
    let watch_token = CancelToken::new();
    let watch_id = watch_slot.allocate(watch_token.clone());

    let Some(connect) = deps.relay(&settings.webhook_relay) else {
        chan.send(WorkerMsg::WatchStopped {
            watch_id,
            reason: words("no webhook relay is set in the settings."),
            redraw: false,
        });
        return;
    };
    let Some(matcher) = matcher_opt else {
        let mut parts = Vec::new();
        parts.extend(name("origin"));
        parts.push(TaskPart::Words(" is not a GitHub repository.".to_owned()));
        chan.send(WorkerMsg::WatchStopped {
            watch_id,
            reason: say(parts),
            redraw: false,
        });
        return;
    };
    if task_cancel.is_cancelled() {
        chan.send(WorkerMsg::WatchStopped {
            watch_id,
            reason: words("the watch was aborted."),
            redraw: false,
        });
        return;
    }

    let ready = Arc::new((Mutex::new(false), Condvar::new()));
    let mark_ready = |pair: &Arc<(Mutex<bool>, Condvar)>| {
        let (lock, cv) = &**pair;
        let mut guard = lock.lock().expect("watch ready mutex");
        if !*guard {
            *guard = true;
            cv.notify_all();
        }
    };

    let ready_for_abort = Arc::clone(&ready);
    let watch_for_abort = watch_token.clone();
    let chan_for_abort = chan.clone();
    let abort_guard = Arc::new(Mutex::new(Some(task_cancel.on_cancel(move || {
        watch_for_abort.cancel();
        chan_for_abort.send(WorkerMsg::WatchStopped {
            watch_id,
            reason: words("the watch was aborted."),
            redraw: false,
        });
        mark_ready(&ready_for_abort);
    }))));

    let ready_for_watch_cancel = Arc::clone(&ready);
    let _watch_cancel_guard = watch_token.on_cancel(move || {
        mark_ready(&ready_for_watch_cancel);
    });

    chan.send(WorkerMsg::WatchConnecting { watch_id });

    let ready_for_thread = Arc::clone(&ready);
    let ready_for_err = Arc::clone(&ready);
    let abort_guard_for_conn = Arc::clone(&abort_guard);
    let abort_guard_for_err = Arc::clone(&abort_guard);
    let chan_for_conn = chan.clone();
    let chan_for_done = chan.clone();
    let quit_delay = settings.quit_delay;
    let watch_for_thread = watch_token.clone();

    let spawn_res = thread::Builder::new()
        .name("hixide-pr-watch".to_owned())
        .spawn(move || {
            let outcome =
                watch_for_pull_request(&*connect, matcher, &watch_for_thread, move || {
                    // Once connected, detach from the task's own cancel token so the watch
                    // continues while the finished task dialog remains on screen.
                    let _ = abort_guard_for_conn.lock().expect("abort guard").take();
                    chan_for_conn.send(WorkerMsg::WatchConnected { watch_id, waiting });
                    mark_ready(&ready_for_thread);
                });
            match outcome {
                Ok(url) => {
                    if !watch_for_thread.is_cancelled() {
                        chan_for_done.send(WorkerMsg::WatchMatched {
                            watch_id,
                            url,
                            quit_delay,
                        });
                    }
                }
                Err(err) => {
                    let _ = abort_guard_for_err.lock().expect("abort guard").take();
                    if !watch_for_thread.is_cancelled() {
                        chan_for_done.send(WorkerMsg::WatchStopped {
                            watch_id,
                            reason: failure_text(&err),
                            redraw: true,
                        });
                    }
                    mark_ready(&ready_for_err);
                }
            }
        });

    match spawn_res {
        Ok(_handle) => {
            // Wait until the relay socket is connected (or fails / aborts) before opening the
            // browser page so no webhook delivery sent right after page load can be missed.
            let (lock, cv) = &*ready;
            let mut started = lock.lock().expect("watch ready mutex");
            while !*started && !watch_token.is_cancelled() {
                started = cv.wait(started).expect("watch ready condvar");
            }
        }
        Err(err) => {
            let _ = abort_guard.lock().expect("abort guard").take();
            chan.send(WorkerMsg::WatchStopped {
                watch_id,
                reason: failure_text(&err.to_string()),
                redraw: false,
            });
        }
    }
}

fn select_pr_service(
    deps: &dyn PagerDeps,
    settings: &ViewSettings,
) -> Box<dyn PullRequestService> {
    if settings.pull_request_tool == PullRequestTool::TouchGate {
        deps.touch_gate(&settings.touch_gate_token)
    } else {
        struct GithubServiceAdapter(Arc<dyn GitHubApi>);
        impl PullRequestService for GithubServiceAdapter {
            fn create(
                &self,
                request: &CreateRequest,
                step: crate::tasklog::BeginStep<'_>,
                cancel: &CancelToken,
            ) -> Result<String, ServiceError> {
                self.0.create(request, step, cancel)
            }
            fn merge(
                &self,
                request: &MergeRequest,
                step: crate::tasklog::BeginStep<'_>,
                cancel: &CancelToken,
            ) -> Result<(), ServiceError> {
                self.0.merge(request, step, cancel)
            }
        }
        Box::new(GithubServiceAdapter(deps.github()))
    }
}

fn create_pull_request_on_worker(
    deps: &Arc<dyn PagerDeps>,
    out: &TaskChannelOutput,
    settings: &ViewSettings,
    branch: &str,
    known_remote: &str,
    known_branch: &str,
    cancel: &CancelToken,
) -> (TaskText, Option<RetryKind>) {
    let learned = Mutex::new((known_remote.to_owned(), known_branch.to_owned()));

    let attempt = (|| -> Result<TaskText, TaskError> {
        let target = pull_request_target(|args| deps.git(args), branch)?;
        let repository = target.repository.clone();
        let head = target.head.clone();
        let remote = target.remote.clone();

        let lookup = look_for_pull_request(deps.as_ref(), out, &target, cancel, || {
            if remote == known_remote {
                Ok(known_branch.to_owned())
            } else {
                let mut ask_parts = vec![TaskPart::Words(
                    "Asking GitHub which branch is the default of ".to_owned(),
                )];
                ask_parts.extend(name(&repository));
                let asking = out.step(say(ask_parts), StepKind::Work);
                let named = deps.github().default_branch(&repository, cancel)?;
                asking();
                *learned.lock().expect("learned branch mutex") = (remote.clone(), named.clone());
                Ok(named)
            }
        })?;

        let base = match lookup {
            PullRequestLookup::Open(open) => {
                let mut parts = vec![TaskPart::Words("Pull request ".to_owned())];
                parts.extend(pull_request(open.number, &open.url));
                parts.push(TaskPart::Words(" is open: ".to_owned()));
                parts.extend(link(&open.url));
                return Ok(say(parts));
            }
            PullRequestLookup::Missing(base_branch) => base_branch,
        };

        let pr_text = pull_request_text(|args| deps.git(args), &target, &base)?;
        let mut create_parts = vec![TaskPart::Words("Creating a pull request in ".to_owned())];
        create_parts.extend(name(&repository));
        create_parts.push(TaskPart::Words(" from ".to_owned()));
        create_parts.extend(name(&head));
        create_parts.push(TaskPart::Words(" into ".to_owned()));
        create_parts.extend(name(&base));
        let creating = out.step(say(create_parts), StepKind::Work);

        let service = select_pr_service(deps.as_ref(), settings);
        let service_step = |text: TaskText, kind: StepKind| out.begin_step(text, kind, true);
        let url = service.create(
            &CreateRequest {
                repository,
                head,
                base,
                title: pr_text.title,
                body: pr_text.body,
            },
            &service_step,
            cancel,
        )?;
        creating();

        if settings.quit_on_pull_request && is_pull_request_url(&url) {
            out.chan.send(WorkerMsg::TaskQuitForPr {
                task_id: out.task_id,
                url: url.clone(),
                delay: settings.quit_delay,
            });
        }

        Ok(if is_pull_request_url(&url) {
            let mut parts = vec![TaskPart::Words("Created ".to_owned())];
            parts.extend(link(&url));
            say(parts)
        } else {
            let mut parts = vec![TaskPart::Words("Created the pull request: ".to_owned())];
            parts.extend(quote(&url));
            say(parts)
        })
    })();

    match attempt {
        Ok(text) => (text, None),
        Err(err) => {
            let retry = err.is_retryable().then(|| {
                let (learned_remote, learned_branch) =
                    learned.lock().expect("learned branch mutex").clone();
                RetryKind::CreatePr {
                    branch: branch.to_owned(),
                    learned_remote,
                    learned_branch,
                }
            });
            let summary = if cancel.is_cancelled() {
                words("Creating the pull request was aborted. It may have been created anyway.")
            } else {
                let mut parts =
                    vec![TaskPart::Words("Creating the pull request failed: ".to_owned())];
                parts.extend(err.to_task_text());
                say(parts)
            };
            (summary, retry)
        }
    }
}

fn merge_pull_request_on_worker(
    deps: &Arc<dyn PagerDeps>,
    out: &TaskChannelOutput,
    request: &MergeRequest,
    settings: &ViewSettings,
    cancel: &CancelToken,
) -> (TaskText, Option<RetryKind>) {
    let url = pull_request_url(&request.repository, request.number);
    let mut step_parts = vec![TaskPart::Words("Merging pull request ".to_owned())];
    step_parts.extend(pull_request(request.number, &url));
    step_parts.push(TaskPart::Words(" of ".to_owned()));
    step_parts.extend(name(&request.repository));
    step_parts.push(TaskPart::Words(" by ".to_owned()));
    step_parts.extend(name(request.method.as_str()));
    let merging = out.step(say(step_parts), StepKind::Work);

    let service = select_pr_service(deps.as_ref(), settings);
    let service_step = |text: TaskText, kind: StepKind| out.begin_step(text, kind, true);
    match service.merge(request, &service_step, cancel) {
        Ok(()) => {
            merging();
            if settings.quit_on_pull_request {
                out.chan.send(WorkerMsg::TaskQuitForPr {
                    task_id: out.task_id,
                    url: url.clone(),
                    delay: settings.quit_delay,
                });
            }
            let mut parts = vec![TaskPart::Words("Merged ".to_owned())];
            parts.extend(link(&url));
            (say(parts), None)
        }
        Err(err) => {
            let task_err = TaskError::Service(err);
            let retry = task_err.is_retryable().then(|| RetryKind::MergePr {
                request: request.clone(),
            });
            let summary = if cancel.is_cancelled() {
                words("Landing aborted. The pull request may have merged anyway.")
            } else {
                let mut parts = vec![TaskPart::Words("Landing failed: ".to_owned())];
                parts.extend(task_err.to_task_text());
                say(parts)
            };
            (summary, retry)
        }
    }
}

// ============================================================================
// Main Pager Driver
// ============================================================================

/// Run the interactive TTY pager using the real controlling terminal and process environment.
pub fn run_pager(
    doc: Document,
    options: PagerOptions,
    semantics: Option<Box<dyn Semantics>>,
    edit_source: Option<Box<dyn EditableSource>>,
) -> Result<(), ViewError> {
    run_pager_with_deps(doc, options, semantics, edit_source, real_pager_deps())
}

#[derive(Clone, Copy)]
struct RevealWalk {
    shown: usize,
    count: usize,
}

/// Run the interactive pager against an injected [`PagerDeps`] implementation.
pub fn run_pager_with_deps(
    doc: Document,
    mut options: PagerOptions,
    semantics: Option<Box<dyn Semantics>>,
    edit_source: Option<Box<dyn EditableSource>>,
    deps: Arc<dyn PagerDeps>,
) -> Result<(), ViewError> {
    let tty = match deps.open_tty() {
        Ok(t) => t,
        Err(err) => {
            return Err(ViewError::new(format!(
                "hixide: cannot open /dev/tty for keyboard input ({err}). Pipe through a real terminal, or use --plain."
            )));
        }
    };

    let pad_bg: Option<Rgb> = options.session.color.then_some(ui::STATUS_BAR.bg).flatten();
    let (init_w, init_h) = resolve_console_size(deps.as_ref());

    let shared_sem: Option<Arc<dyn Semantics>> = semantics.map(Arc::from);
    let session_sem: Option<Box<dyn Semantics>> = shared_sem
        .as_ref()
        .map(|s| Box::new(SharedSemantics(Arc::clone(s))) as Box<dyn Semantics>);

    let session = Session::new(
        doc,
        options.session,
        init_w,
        init_h,
        session_sem,
        edit_source,
        Some(deps.files()),
    );

    let (worker_tx, worker_rx): (Sender<WorkerMsg>, Receiver<WorkerMsg>) = mpsc::channel();
    let worker_chan = WorkerChannel {
        tx: worker_tx,
        waker: tty.waker(),
    };

    let gram_chan = worker_chan.clone();
    let stop_parser_listener = deps.on_grammar_load(Box::new(move |failure| {
        gram_chan.send(WorkerMsg::GrammarLoaded(failure));
    }));

    let _ = deps.add_signal_listener(PagerSignal::SigWinch);
    let _ = deps.add_signal_listener(PagerSignal::SigInt);
    let _ = deps.add_signal_listener(PagerSignal::SigTerm);

    let mut driver = PagerDriver {
        deps: Arc::clone(&deps),
        tty,
        session,
        painter: FramePainter {
            pad_bg,
            reporting_all_keys: false,
            painted: Vec::new(),
        },
        torn_down: false,
        cleaned_up: false,
        blame_cancel: BlameCancel::new(),
        reveal_walk: None,
        section_highlighter: options.section_highlighter.take(),
        section_highlight_failure: None,
        viewport_doc_line: Arc::new(AtomicUsize::new(0)),
        parses_running: false,
        session_tracks_highlighting: false,
        stop_parses: None,
        parses_ended: options.parses_ended.take(),
        worker_rx,
        worker_chan,
        next_task_id: 0,
        current_task_id: 0,
        task_cancel: None,
        next_step_id: Arc::new(AtomicU64::new(1)),
        active_steps: HashMap::new(),
        watch_slot: Arc::new(ActiveWatchSlot::new()),
        active_watch_connecting: None,
        retry: None,
        confirmed_main: None,
        merge_settings: None,
        prewarm_handle: None,
        shared_sem,
        stop_parser_listener: Some(stop_parser_listener),
    };

    driver.run()
}

struct FramePainter {
    pad_bg: Option<Rgb>,
    reporting_all_keys: bool,
    painted: Vec<String>,
}

impl FramePainter {
    fn paint(
        &mut self,
        deps: &dyn PagerDeps,
        doc: &Document,
        view: &ViewState,
        changed_only: bool,
    ) -> Result<(), ViewError> {
        let rows = render_frame(doc, view);
        let all_keys = view.dialog.is_some();

        let mut out = String::with_capacity(rows.len() * (view.width + 32) + 64);
        out.push_str(SYNC_START);
        if all_keys != self.reporting_all_keys {
            out.push_str(if all_keys {
                term::REPORT_ALL_KEYS
            } else {
                term::REPORT_KEYS_AS_BEFORE
            });
        }
        if !changed_only
            && let Some(bg) = self.pad_bg
        {
            out.push_str(&term::set_default_bg(bg));
        }
        out.push_str(CSI);
        out.push_str("?7l");
        out.push_str(term::HIDE_CURSOR);

        let same_height = self.painted.len() == rows.len();
        for (i, row) in rows.iter().enumerate() {
            if changed_only && same_height && self.painted[i] == *row {
                continue;
            }
            out.push_str(&term::move_to(i + 1, 1));
            out.push_str(term::CLEAR_LINE);
            out.push_str(row);
        }
        self.painted = rows;
        out.push_str(CSI);
        out.push_str("?7h");

        if let Some(cur) = cursor_screen_pos(doc, view) {
            out.push_str(&term::move_to(cur.row, cur.col));
            out.push_str(term::SHOW_CURSOR);
        }
        out.push_str(SYNC_END);

        let prev_reporting = self.reporting_all_keys;
        self.reporting_all_keys |= all_keys;
        if all_keys && !prev_reporting {
            REPORTING_ALL_KEYS_ACTIVE.store(true, Ordering::Release);
        }
        deps.write(&out).map_err(ViewError::new)?;
        self.reporting_all_keys = all_keys;
        if !all_keys && prev_reporting {
            REPORTING_ALL_KEYS_ACTIVE.store(false, Ordering::Release);
        }
        Ok(())
    }
}

struct PagerDriver {
    deps: Arc<dyn PagerDeps>,
    tty: Box<dyn PagerTty>,
    session: Session,
    painter: FramePainter,
    torn_down: bool,
    cleaned_up: bool,
    blame_cancel: BlameCancel,
    reveal_walk: Option<RevealWalk>,

    section_highlighter: Option<Arc<DeferredSectionHighlighter>>,
    section_highlight_failure: Option<String>,
    viewport_doc_line: Arc<AtomicUsize>,
    parses_running: bool,
    session_tracks_highlighting: bool,
    stop_parses: Option<Box<dyn FnOnce() + Send>>,
    parses_ended: Option<Box<dyn FnOnce() + Send>>,

    worker_rx: Receiver<WorkerMsg>,
    worker_chan: WorkerChannel,
    next_task_id: u64,
    current_task_id: u64,
    task_cancel: Option<CancelToken>,
    next_step_id: Arc<AtomicU64>,
    active_steps: HashMap<u64, EndStep>,
    watch_slot: Arc<ActiveWatchSlot>,
    active_watch_connecting: Option<(u64, EndStep)>,
    retry: Option<RetryKind>,
    confirmed_main: Option<String>,
    merge_settings: Option<ViewSettings>,

    prewarm_handle: Option<thread::JoinHandle<()>>,
    shared_sem: Option<Arc<dyn Semantics>>,
    stop_parser_listener: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for PagerDriver {
    fn drop(&mut self) {
        self.teardown_all();
    }
}

impl PagerDriver {
    fn teardown_all(&mut self) {
        if self.torn_down {
            return;
        }
        self.torn_down = true;
        if let Some(stop) = self.stop_parser_listener.take() {
            stop();
        }
        self.stop_reveal();
        self.stop_expiry();
        self.stop_push();
        self.tty.cancel_timer(TimerSlot::Reparse);
        let _ = self.deps.remove_signal_listener(PagerSignal::SigInt);
        let _ = self.deps.remove_signal_listener(PagerSignal::SigTerm);
        let _ = self.deps.remove_signal_listener(PagerSignal::SigWinch);
        self.cleanup();
        if let Some(sem) = self.shared_sem.take() {
            sem.dispose();
        }
        if let Some(handle) = self.prewarm_handle.take() {
            let _ = handle.join();
        }
    }

    fn cleanup(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        let stop_parses = self.stop_parses.take();
        self.parses_running = false;
        if let Some(ref cancel) = self.task_cancel {
            cancel.cancel();
        }
        self.stop_watching();
        for slot in [TimerSlot::Quit, TimerSlot::Spinner, TimerSlot::Key] {
            self.tty.cancel_timer(slot);
        }
        self.blame_cancel.cancel();
        let _ = self.tty.set_raw(false);

        let mut out = String::with_capacity(96);
        if self.painter.reporting_all_keys {
            out.push_str(term::REPORT_KEYS_AS_BEFORE);
            self.painter.reporting_all_keys = false;
        }
        out.push_str(term::DISABLE_BRACKETED_PASTE);
        out.push_str(term::DISABLE_MOUSE);
        out.push_str(CSI);
        out.push_str("?7h");
        out.push_str(term::SHOW_CURSOR);
        if self.painter.pad_bg.is_some() {
            out.push_str(term::RESET_DEFAULT_BG);
        }
        out.push_str(term::LEAVE_ALT_SCREEN);
        if let Some(msg) = self.session.exit_message() {
            out.push_str(msg);
            out.push('\n');
        }
        let _ = self.deps.write(&out);
        REPORTING_ALL_KEYS_ACTIVE.store(false, Ordering::Release);
        let _ = self.tty.close();
        if let Some(stop) = stop_parses {
            stop();
        }
    }

    fn paint(
        &mut self,
        doc: &Document,
        view: &ViewState,
        changed_only: bool,
    ) -> Result<(), ViewError> {
        self.painter
            .paint(self.deps.as_ref(), doc, view, changed_only)
    }

    fn is_highlighting(&self) -> bool {
        self.parses_running && (!self.session_tracks_highlighting || self.session.highlighting())
    }

    fn draw(&mut self, changed_only: bool) -> Result<(), ViewError> {
        if self.cleaned_up {
            return Ok(());
        }
        self.viewport_doc_line
            .store(self.session.viewport_doc_line(), Ordering::Relaxed);
        let view = self.session.view();
        let doc = self.session.doc();
        self.painter
            .paint(self.deps.as_ref(), doc, &view, changed_only)?;

        if (self.session.task_spinning() || self.is_highlighting())
            && !self.tty.has_timer(TimerSlot::Spinner)
        {
            self.tty.set_timer(TimerSlot::Spinner, SPINNER_FRAME_MS);
        }
        if let Some(key_delay) = self.session.key_frame_delay()
            && !self.tty.has_timer(TimerSlot::Key)
        {
            self.tty.set_timer(TimerSlot::Key, key_delay);
        }
        for load in self.session.take_blame_loads() {
            let runner = self.deps.blame();
            let cancel = self.blame_cancel.clone();
            let chan = self.worker_chan.clone();
            let _ = thread::Builder::new()
                .name("hixide-blame".to_owned())
                .spawn(move || {
                    let result = runner.run_cancellable(&load.request, &cancel);
                    chan.send(WorkerMsg::BlameFinished { load, result });
                });
        }
        Ok(())
    }

    fn draw_or_quit(&mut self) -> Result<bool, ViewError> {
        if self.session.quit {
            return Ok(true);
        }
        self.draw(false)?;
        if let Some(delay) = self.session.pull_request_quit_delay()
            && !self.tty.has_timer(TimerSlot::Quit)
        {
            self.tty.set_timer(TimerSlot::Quit, delay);
        }
        Ok(false)
    }

    fn stop_reveal(&mut self) {
        self.tty.cancel_timer(TimerSlot::Reveal);
        self.reveal_walk = None;
    }

    fn start_reveal(&mut self) -> bool {
        let Some(reveal) = self.session.pending_reveal else {
            return false;
        };
        if reveal.count < 2 {
            return false;
        }
        self.reveal_walk = Some(RevealWalk {
            shown: 1,
            count: reveal.count,
        });
        self.tty.set_timer(TimerSlot::Reveal, REVEAL_FRAME_MS);
        true
    }

    fn stop_push(&mut self) {
        self.tty.cancel_timer(TimerSlot::Push);
    }

    fn stop_expiry(&mut self) {
        self.tty.cancel_timer(TimerSlot::Expiry);
    }

    fn start_expiry(&mut self) {
        if self.session.transient_message {
            self.tty.set_timer(TimerSlot::Expiry, MESSAGE_LINGER_MS);
        }
    }

    fn schedule_reparse(&mut self) {
        self.tty.set_timer(TimerSlot::Reparse, REPARSE_DEBOUNCE_MS);
    }

    fn stop_watching(&mut self) {
        self.watch_slot.stop();
        self.active_watch_connecting = None;
    }

    fn end_parses(&mut self, message: Option<String>) {
        self.parses_running = false;
        if let Some(stop) = self.stop_parses.take() {
            stop();
        }
        if let Some(ended) = self.parses_ended.take() {
            ended();
        }
        self.session.show_highlight_progress(None);
        if let Some(msg) = message {
            self.session.show_message(msg);
        }
    }

    fn start_section_highlights(&mut self) -> Result<(), ViewError> {
        let Some(highlighter) = self.section_highlighter.take() else {
            return Ok(());
        };
        if highlighter.pending_file_count() == 0 {
            if let Some(ended) = self.parses_ended.take() {
                ended();
            }
            return Ok(());
        }
        self.parses_running = true;
        self.section_highlight_failure = None;
        self.session.show_highlight_progress(Some(0.0));
        self.session_tracks_highlighting = self.session.highlighting();
        let viewport_line = Arc::clone(&self.viewport_doc_line);
        let chan = self.worker_chan.clone();
        let stop = self.deps.highlight_sections(
            highlighter,
            viewport_line,
            Box::new(move |batch| {
                chan.send(WorkerMsg::SectionBatch(batch));
            }),
        );
        self.stop_parses = Some(stop);
        self.drain_worker_messages()?;
        if !self.is_highlighting() {
            self.end_parses(None);
        }
        self.draw(true)
    }

    fn handle_section_batch(
        &mut self,
        sections: Vec<CompletedDiffSection>,
        completed_files: usize,
        total_files: usize,
        finished: bool,
    ) -> Result<(), ViewError> {
        if self.cleaned_up {
            return Ok(());
        }
        if !self.is_highlighting() {
            self.end_parses(None);
            return Ok(());
        }
        if self.section_highlight_failure.is_none() {
            self.section_highlight_failure =
                sections.iter().find_map(|sec| sec.failure.clone());
        }
        if !sections.is_empty() {
            self.session.apply_completed_sections(sections);
        }
        if finished {
            let msg = self.section_highlight_failure.take().map(|f| {
                format!("Some files could not be highlighted, and are shown as plain text: {f}")
            });
            self.end_parses(msg);
        } else {
            let denom = total_files.max(1) as f64;
            self.session
                .show_highlight_progress(Some(completed_files as f64 / denom));
        }
        self.draw(true)
    }

    fn service_settings(&mut self) {
        if self.session.settings_requested {
            self.session.settings_requested = false;
            let settings = read_settings(|args| self.deps.git(args));
            self.session.open_settings(settings);
        }
        if let Some(save) = self.session.settings_to_save.take() {
            let ok = save_settings(|args| self.deps.git(args), &save.shown, &save.settings);
            self.session.show_message(if ok {
                "Settings saved."
            } else {
                "Git could not save the settings."
            });
        }
    }

    fn begin_new_task_phase(&mut self, title: Option<&str>) -> (u64, CancelToken, TaskChannelOutput) {
        self.next_task_id += 1;
        let task_id = self.next_task_id;
        self.current_task_id = task_id;
        self.active_steps.clear();
        let cancel = CancelToken::new();
        self.task_cancel = Some(cancel.clone());
        let cancel_for_ui = cancel.clone();
        let abort_cb: Box<dyn FnOnce() + Send> = Box::new(move || {
            cancel_for_ui.cancel();
        });
        match title {
            Some(t) => self.session.begin_task(t, abort_cb),
            None => self.session.continue_task(abort_cb),
        }
        let out = TaskChannelOutput {
            task_id,
            next_step_id: Arc::clone(&self.next_step_id),
            chan: self.worker_chan.clone(),
        };
        (task_id, cancel, out)
    }

    fn start_branch_push(&mut self, again: bool, confirmed: bool, main: Option<String>) {
        self.session.branch_push_requested = false;
        self.session.push_confirmed = false;
        self.stop_watching();
        self.retry = None;

        let (task_id, cancel, out) = self.begin_new_task_phase((!again).then_some("Push"));
        let deps = Arc::clone(&self.deps);
        let chan = self.worker_chan.clone();
        let watch_slot = Arc::clone(&self.watch_slot);

        let _ = thread::Builder::new()
            .name("hixide-push".to_owned())
            .spawn(move || {
                let out_arc: Arc<dyn TaskOutput> = Arc::new(TaskChannelOutput {
                    task_id,
                    next_step_id: Arc::clone(&out.next_step_id),
                    chan: chan.clone(),
                });
                let io = match deps.push_io(out_arc, cancel.clone()) {
                    Ok(io) => io,
                    Err(err) => {
                        let mut parts = vec![TaskPart::Words("Push failed: ".to_owned())];
                        parts.extend(failure_text(&err));
                        chan.send(WorkerMsg::TaskFinished {
                            task_id,
                            summary: say(parts),
                            retry: None,
                        });
                        return;
                    }
                };

                let retry_slot: Mutex<Option<RetryKind>> = Mutex::new(None);
                let deps_for_pushed = Arc::clone(&deps);
                let chan_for_pushed = chan.clone();
                let watch_for_pushed = Arc::clone(&watch_slot);
                let cancel_for_pushed = cancel.clone();
                let out_for_pushed = TaskChannelOutput {
                    task_id,
                    next_step_id: Arc::clone(&out.next_step_id),
                    chan: chan.clone(),
                };
                let io_ref: &dyn PushIo = io.as_ref();

                let on_pushed = |branch: &str,
                                 url: Option<&str>,
                                 origin_main: &str|
                 -> Result<TaskText, String> {
                    let settings = read_settings(|args| deps_for_pushed.git(args));
                    match settings.pull_request_tool {
                        PullRequestTool::Api | PullRequestTool::TouchGate => {
                            let (text, retry_opt) = create_pull_request_on_worker(
                                &deps_for_pushed,
                                &out_for_pushed,
                                &settings,
                                branch,
                                "origin",
                                origin_main,
                                &cancel_for_pushed,
                            );
                            if let Some(r) = retry_opt {
                                *retry_slot.lock().expect("retry slot") = Some(r);
                            }
                            Ok(text)
                        }
                        PullRequestTool::Browser | PullRequestTool::Link => {
                            let Some(offered_url) = url else {
                                return Ok(Vec::new());
                            };
                            let head_opt =
                                pushed_head(|args| deps_for_pushed.git(args), branch);
                            let matcher = head_opt.map(|head| {
                                Box::new(move |delivery: &GitHubDelivery| {
                                    opened_pull_request(delivery, &head)
                                }) as DeliveryMatcher
                            });
                            start_watching_on_worker(
                                &deps_for_pushed,
                                &chan_for_pushed,
                                &watch_for_pushed,
                                &settings,
                                &cancel_for_pushed,
                                words("Waiting for the pull request to open."),
                                matcher,
                            );
                            Ok(if settings.pull_request_tool == PullRequestTool::Browser {
                                open_page(io_ref, offered_url)
                            } else {
                                let mut parts =
                                    vec![TaskPart::Words("Create a pull request at ".to_owned())];
                                parts.extend(link(offered_url));
                                say(parts)
                            })
                        }
                    }
                };

                let on_failed = |output: &str, learned: Option<&str>| {
                    if !push_refused(output) {
                        *retry_slot.lock().expect("retry slot") = Some(RetryKind::Push {
                            confirmed,
                            main: learned.map(str::to_owned).or_else(|| main.clone()),
                        });
                    }
                };

                type AskCallback = Box<dyn FnOnce(&str) -> (String, TaskText) + Send>;
                let deps_for_ask = Arc::clone(&deps);
                let cancel_for_ask = cancel.clone();
                let out_for_ask = TaskChannelOutput {
                    task_id,
                    next_step_id: Arc::clone(&out.next_step_id),
                    chan: chan.clone(),
                };
                let prepare_ask = (!confirmed).then_some({
                    move |branch: &str, remote: &PushedBranch| -> Result<AskCallback, String> {
                        let open_text = (|| -> Result<TaskText, TaskError> {
                            let target = pull_request_target(|args| deps_for_ask.git(args), branch)?;
                            let lookup = look_for_pull_request(
                                deps_for_ask.as_ref(),
                                &out_for_ask,
                                &target,
                                &cancel_for_ask,
                                || Ok(()),
                            )?;
                            Ok(match lookup {
                                PullRequestLookup::Missing(()) => {
                                    words("It has no open pull request.")
                                }
                                PullRequestLookup::Open(found) => {
                                    let mut parts =
                                        vec![TaskPart::Words("Pull request ".to_owned())];
                                    parts.extend(pull_request(found.number, &found.url));
                                    parts.push(TaskPart::Words(" is open from it: ".to_owned()));
                                    parts.extend(link(&found.url));
                                    say(parts)
                                }
                            })
                        })()
                        .unwrap_or_else(|err| {
                            if cancel_for_ask.is_cancelled() {
                                words("Stopped looking for its pull request.")
                            } else {
                                let mut parts = vec![TaskPart::Words(
                                    "Could not look for its pull request: ".to_owned(),
                                )];
                                parts.extend(err.to_task_text());
                                say(parts)
                            }
                        });

                        let mut question = describe_push(branch, remote);
                        question.push(TaskPart::Words(" ".to_owned()));
                        question.extend(open_text);
                        let question = say(question);
                        Ok(Box::new(move |named_main: &str| {
                            (named_main.to_owned(), question)
                        }))
                    }
                });

                let result = push_branch_with(
                    io_ref,
                    Some(&cancel),
                    Some(on_pushed),
                    Some(on_failed),
                    prepare_ask,
                    main.as_deref(),
                );

                match result {
                    Ok(PushOutcome::Asked((named_main, question))) => {
                        chan.send(WorkerMsg::TaskConfirmPush {
                            task_id,
                            main: named_main,
                            question,
                        });
                    }
                    Ok(PushOutcome::Summary(summary)) => {
                        let retry = retry_slot.into_inner().expect("retry slot");
                        chan.send(WorkerMsg::TaskFinished {
                            task_id,
                            summary,
                            retry,
                        });
                    }
                    Err(err) => {
                        let mut parts = vec![TaskPart::Words("Push failed: ".to_owned())];
                        parts.extend(failure_text(&err));
                        let retry = retry_slot.into_inner().expect("retry slot");
                        chan.send(WorkerMsg::TaskFinished {
                            task_id,
                            summary: say(parts),
                            retry,
                        });
                    }
                }
            });
    }

    fn start_land(&mut self) {
        self.session.land_requested = false;
        self.stop_watching();
        self.retry = None;
        self.merge_settings = None;

        let (task_id, cancel, out) = self.begin_new_task_phase(Some("Land"));
        let deps = Arc::clone(&self.deps);
        let chan = self.worker_chan.clone();
        let watch_slot = Arc::clone(&self.watch_slot);

        let _ = thread::Builder::new()
            .name("hixide-land".to_owned())
            .spawn(move || {
                enum LandStep {
                    Finished(TaskText, Option<RetryKind>),
                    Confirm(ViewSettings, MergeRequest),
                }

                let outcome = (|| -> Result<LandStep, TaskError> {
                    let settings = read_settings(|args| deps.git(args));
                    let symref = deps.git(&["symbolic-ref", "--quiet", "HEAD"]);
                    let branch = symref
                        .as_deref()
                        .map(str::trim)
                        .and_then(|s| s.strip_prefix("refs/heads/"))
                        .filter(|b| !b.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            TaskError::Message("this checkout is not on a branch".to_owned())
                        })?;

                    let target = pull_request_target(|args| deps.git(args), &branch)?;
                    let lookup =
                        look_for_pull_request(deps.as_ref(), &out, &target, &cancel, || Ok(()))?;
                    cancel.check().map_err(TaskError::Message)?;

                    let found = match lookup {
                        PullRequestLookup::Missing(()) => {
                            let mut parts = Vec::new();
                            parts.extend(name(&branch));
                            parts.push(TaskPart::Words(
                                " has no open pull request in ".to_owned(),
                            ));
                            parts.extend(name(&target.repository));
                            parts.push(TaskPart::Words(".".to_owned()));
                            return Ok(LandStep::Finished(say(parts), None));
                        }
                        PullRequestLookup::Open(pr) => pr,
                    };

                    match settings.pull_request_tool {
                        PullRequestTool::Link | PullRequestTool::Browser => {
                            let repo_for_match = target.repository.clone();
                            let num_for_match = found.number;
                            let matcher: DeliveryMatcher =
                                Box::new(move |delivery: &GitHubDelivery| {
                                    merged_pull_request(delivery, &repo_for_match, num_for_match)
                                });
                            start_watching_on_worker(
                                &deps,
                                &chan,
                                &watch_slot,
                                &settings,
                                &cancel,
                                words("Waiting for the pull request to merge."),
                                Some(matcher),
                            );
                            let summary = if settings.pull_request_tool == PullRequestTool::Browser
                                && deps.open(&found.url)
                            {
                                let mut parts = vec![TaskPart::Words("Opened ".to_owned())];
                                parts.extend(link(&found.url));
                                say(parts)
                            } else {
                                let mut parts = vec![TaskPart::Words("Pull request ".to_owned())];
                                parts.extend(pull_request(found.number, &found.url));
                                parts.push(TaskPart::Words(": ".to_owned()));
                                parts.extend(link(&found.url));
                                say(parts)
                            };
                            Ok(LandStep::Finished(summary, None))
                        }
                        PullRequestTool::TouchGate | PullRequestTool::Api => {
                            let sha = deps
                                .git(&["rev-parse", "--verify", "--quiet", "HEAD"])
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| {
                                    TaskError::Message("nothing is checked out".to_owned())
                                })?;
                            let method =
                                deps.github().merge_method(&target.repository, &cancel)?;
                            cancel.check().map_err(TaskError::Message)?;
                            let request = MergeRequest {
                                repository: target.repository,
                                number: found.number,
                                method,
                                sha,
                            };
                            if settings.pull_request_tool == PullRequestTool::TouchGate {
                                let (summary, retry) = merge_pull_request_on_worker(
                                    &deps, &out, &request, &settings, &cancel,
                                );
                                Ok(LandStep::Finished(summary, retry))
                            } else {
                                Ok(LandStep::Confirm(settings, request))
                            }
                        }
                    }
                })();

                match outcome {
                    Ok(LandStep::Confirm(settings, request)) => {
                        chan.send(WorkerMsg::TaskConfirmLand {
                            task_id,
                            settings,
                            request,
                        });
                    }
                    Ok(LandStep::Finished(summary, retry)) => {
                        chan.send(WorkerMsg::TaskFinished {
                            task_id,
                            summary,
                            retry,
                        });
                    }
                    Err(err) => {
                        let summary = if cancel.is_cancelled() {
                            words("Landing aborted.")
                        } else {
                            let mut parts = vec![TaskPart::Words("Cannot land: ".to_owned())];
                            parts.extend(err.to_task_text());
                            say(parts)
                        };
                        chan.send(WorkerMsg::TaskFinished {
                            task_id,
                            summary,
                            retry: None,
                        });
                    }
                }
            });
    }

    fn start_merge(&mut self, request: MergeRequest, settings: ViewSettings) {
        self.session.merge_requested = None;
        self.retry = None;

        let (task_id, cancel, out) = self.begin_new_task_phase(None);
        let deps = Arc::clone(&self.deps);
        let chan = self.worker_chan.clone();

        let _ = thread::Builder::new()
            .name("hixide-merge".to_owned())
            .spawn(move || {
                let (summary, retry) =
                    merge_pull_request_on_worker(&deps, &out, &request, &settings, &cancel);
                chan.send(WorkerMsg::TaskFinished {
                    task_id,
                    summary,
                    retry,
                });
            });
    }

    fn start_retry(&mut self, spec: RetryKind) -> Result<(), ViewError> {
        match spec {
            RetryKind::Push { confirmed, main } => {
                self.start_branch_push(true, confirmed, main);
                Ok(())
            }
            RetryKind::CreatePr {
                branch,
                learned_remote,
                learned_branch,
            } => {
                let (task_id, cancel, out) = self.begin_new_task_phase(None);
                self.draw(false)?;
                let deps = Arc::clone(&self.deps);
                let chan = self.worker_chan.clone();
                let _ = thread::Builder::new()
                    .name("hixide-retry-create".to_owned())
                    .spawn(move || {
                        let settings = read_settings(|args| deps.git(args));
                        let (summary, retry) = match settings.pull_request_tool {
                            PullRequestTool::Api | PullRequestTool::TouchGate => {
                                create_pull_request_on_worker(
                                    &deps,
                                    &out,
                                    &settings,
                                    &branch,
                                    &learned_remote,
                                    &learned_branch,
                                    &cancel,
                                )
                            }
                            PullRequestTool::Browser | PullRequestTool::Link => (
                                words("The settings no longer create pull requests."),
                                None,
                            ),
                        };
                        chan.send(WorkerMsg::TaskFinished {
                            task_id,
                            summary,
                            retry,
                        });
                    });
                Ok(())
            }
            RetryKind::MergePr { request } => {
                let (task_id, cancel, out) = self.begin_new_task_phase(None);
                self.draw(false)?;
                let deps = Arc::clone(&self.deps);
                let chan = self.worker_chan.clone();
                let _ = thread::Builder::new()
                    .name("hixide-retry-merge".to_owned())
                    .spawn(move || {
                        let settings = read_settings(|args| deps.git(args));
                        let (summary, retry) = match settings.pull_request_tool {
                            PullRequestTool::Api | PullRequestTool::TouchGate => {
                                merge_pull_request_on_worker(
                                    &deps, &out, &request, &settings, &cancel,
                                )
                            }
                            PullRequestTool::Browser | PullRequestTool::Link => (
                                words("The settings no longer merge pull requests."),
                                None,
                            ),
                        };
                        chan.send(WorkerMsg::TaskFinished {
                            task_id,
                            summary,
                            retry,
                        });
                    });
                Ok(())
            }
        }
    }

    fn start_requested(&mut self) -> Result<(), ViewError> {
        if self.session.branch_push_requested {
            self.start_branch_push(false, false, None);
        }
        if self.session.push_confirmed {
            let main = self.confirmed_main.clone();
            self.start_branch_push(true, true, main);
        }
        if self.session.retry_requested {
            self.session.retry_requested = false;
            if let Some(spec) = self.retry.take() {
                self.start_retry(spec)?;
            }
        }
        if self.session.land_requested {
            self.start_land();
        }
        if let (Some(req), Some(settings)) = (
            self.session.merge_requested.clone(),
            self.merge_settings.clone(),
        ) {
            self.start_merge(req, settings);
        }
        Ok(())
    }

    fn drain_worker_messages(&mut self) -> Result<bool, ViewError> {
        let mut coalesced_sections: Vec<CompletedDiffSection> = Vec::new();
        let mut section_progress: Option<(usize, usize, bool)> = None;
        while let Ok(msg) = self.worker_rx.try_recv() {
            if self.cleaned_up {
                return Ok(false);
            }
            if let WorkerMsg::SectionBatch(batch) = msg {
                coalesced_sections.extend(batch.sections);
                let prev_finished = section_progress.is_some_and(|(_, _, f)| f);
                section_progress = Some((
                    batch.completed_files,
                    batch.total_files,
                    prev_finished || batch.finished,
                ));
                continue;
            }
            if let Some((completed, total, finished)) = section_progress.take() {
                self.handle_section_batch(
                    std::mem::take(&mut coalesced_sections),
                    completed,
                    total,
                    finished,
                )?;
            }
            match msg {
                WorkerMsg::SectionBatch(_) => unreachable!(),
                WorkerMsg::GrammarLoaded(failure) => match failure {
                    None => {
                        self.session.reparse(true);
                        self.draw(false)?;
                    }
                    Some(reason) => {
                        self.session
                            .show_message(format!("{reason} Its files are shown as plain text."));
                        self.draw(false)?;
                    }
                },
                WorkerMsg::BlameFinished { load, result } => {
                    match result {
                        Ok(lines) => self.session.finish_blame_load(&load, lines),
                        Err(reason) => self.session.fail_blame_load(&load, &reason),
                    }
                    if !self.tty.has_timer(TimerSlot::Reveal)
                        && !self.tty.has_timer(TimerSlot::Push)
                    {
                        self.draw(false)?;
                    }
                }
                WorkerMsg::TaskWrite { task_id, text } => {
                    if task_id == self.current_task_id {
                        self.session.append_task_output(&text);
                        self.draw(false)?;
                    }
                }
                WorkerMsg::TaskStepBegin {
                    task_id,
                    step_id,
                    text,
                    kind,
                    show_task_end,
                } => {
                    if task_id == self.current_task_id {
                        if show_task_end {
                            self.session.show_task_end();
                        }
                        let done = self.session.begin_task_step(text, kind);
                        if kind == StepKind::Touch {
                            self.tty.cancel_timer(TimerSlot::Key);
                        }
                        self.active_steps.insert(step_id, done);
                        self.draw(false)?;
                    }
                }
                WorkerMsg::TaskStepEnd { task_id, step_id } => {
                    if task_id == self.current_task_id
                        && let Some(done) = self.active_steps.remove(&step_id)
                    {
                        done();
                        self.draw(false)?;
                    }
                }
                WorkerMsg::TaskConfirmPush {
                    task_id,
                    main,
                    question,
                } => {
                    if task_id == self.current_task_id {
                        self.confirmed_main = Some(main);
                        self.session.confirm_push(question);
                        self.draw(false)?;
                    }
                }
                WorkerMsg::TaskConfirmLand {
                    task_id,
                    settings,
                    request,
                } => {
                    if task_id == self.current_task_id {
                        self.merge_settings = Some(settings);
                        self.session.confirm_land(request);
                        self.draw(false)?;
                    }
                }
                WorkerMsg::TaskQuitForPr {
                    task_id,
                    url,
                    delay,
                } => {
                    if task_id == self.current_task_id {
                        self.session.quit_for_pull_request(url, delay);
                    }
                }
                WorkerMsg::TaskFinished {
                    task_id,
                    summary,
                    retry,
                } => {
                    if task_id == self.current_task_id {
                        let label = retry.as_ref().map_or("", RetryKind::label);
                        let full_summary = if label.is_empty() {
                            summary
                        } else {
                            let mut parts = summary;
                            parts.push(TaskPart::Words(" To retry, press ".to_owned()));
                            parts.extend(name(label));
                            parts.push(TaskPart::Words(".".to_owned()));
                            say(parts)
                        };
                        self.retry = retry;
                        self.session.finish_task(full_summary, label);
                        if self.draw_or_quit()? {
                            return Ok(true);
                        }
                    }
                }
                WorkerMsg::WatchConnecting { watch_id } => {
                    if watch_id == self.watch_slot.current_id() {
                        let done = self.session.begin_watch_step(
                            words("Connecting to the webhook relay"),
                            StepKind::Work,
                        );
                        self.active_watch_connecting = Some((watch_id, done));
                        self.draw(false)?;
                    }
                }
                WorkerMsg::WatchConnected { watch_id, waiting } => {
                    if watch_id == self.watch_slot.current_id() {
                        if let Some((cid, done)) = self.active_watch_connecting.take()
                            && cid == watch_id
                        {
                            done();
                        }
                        let _ = self.session.begin_watch_step(waiting, StepKind::Person);
                        self.draw(false)?;
                    }
                }
                WorkerMsg::WatchStopped {
                    watch_id,
                    reason,
                    redraw,
                } => {
                    if watch_id == self.watch_slot.current_id() {
                        self.active_watch_connecting = None;
                        self.session.stop_pull_request_watch(reason);
                        if redraw {
                            self.draw(false)?;
                        }
                    }
                }
                WorkerMsg::WatchMatched {
                    watch_id,
                    url,
                    quit_delay,
                } => {
                    if watch_id == self.watch_slot.current_id() {
                        self.session.quit_for_pull_request(url, quit_delay);
                        if self.draw_or_quit()? {
                            return Ok(true);
                        }
                    }
                }
            }
        }
        if let Some((completed, total, finished)) = section_progress.take()
            && !self.cleaned_up
        {
            self.handle_section_batch(coalesced_sections, completed, total, finished)?;
        }
        Ok(self.session.quit)
    }

    fn handle_timer(&mut self, slot: TimerSlot) -> Result<bool, ViewError> {
        match slot {
            TimerSlot::Spinner => {
                if !(self.session.task_spinning() || self.session.highlighting())
                    || self.tty.has_timer(TimerSlot::Push)
                {
                    return Ok(false);
                }
                self.session.advance_spinner();
                self.draw(true)?;
            }
            TimerSlot::Key => {
                if self.session.key_frame_delay().is_none() || self.tty.has_timer(TimerSlot::Push) {
                    return Ok(false);
                }
                self.session.advance_key();
                self.draw(true)?;
            }
            TimerSlot::Reveal => {
                if let Some(mut walk) = self.reveal_walk.take() {
                    let frame = if walk.shown < walk.count {
                        self.session.reveal_frame(walk.shown)
                    } else {
                        None
                    };
                    if let Some(f) = frame {
                        self.paint(&f.doc, &f.view, false)?;
                        walk.shown += 1;
                        self.reveal_walk = Some(walk);
                        self.tty.set_timer(TimerSlot::Reveal, REVEAL_FRAME_MS);
                    } else {
                        self.draw(false)?;
                        self.start_expiry();
                    }
                }
            }
            TimerSlot::Push => {
                self.session.pending_push = None;
                self.draw(false)?;
                self.start_expiry();
            }
            TimerSlot::Expiry => {
                self.session.expire_message();
                self.draw(false)?;
            }
            TimerSlot::Reparse => {
                self.session.reparse(false);
                self.draw(false)?;
            }
            TimerSlot::Quit => {
                self.session.complete_pull_request_quit();
                if self.draw_or_quit()? {
                    return Ok(true);
                }
            }
        }
        Ok(self.session.quit)
    }

    fn handle_signal(&mut self, sig: PagerSignal) -> Result<(), ViewError> {
        match sig {
            PagerSignal::SigWinch => {
                let (w, h) = resolve_console_size(self.deps.as_ref());
                self.stop_reveal();
                self.stop_expiry();
                self.stop_push();
                self.session.resize(w, h);
                self.draw(false)?;
                self.start_expiry();
                Ok(())
            }
            PagerSignal::SigInt => {
                self.stop_reveal();
                self.stop_expiry();
                self.stop_push();
                if self.session.request_quit_from_signal() {
                    self.draw(false)
                } else {
                    self.cleanup();
                    if let Some(sem) = self.shared_sem.take() {
                        sem.dispose();
                    }
                    Err(self.deps.exit(130))
                }
            }
            PagerSignal::SigTerm => {
                self.cleanup();
                if let Some(sem) = self.shared_sem.take() {
                    sem.dispose();
                }
                Err(self.deps.exit(143))
            }
        }
    }

    fn run(&mut self) -> Result<(), ViewError> {
        self.tty.set_raw(true).map_err(ViewError::new)?;

        let mut startup = String::with_capacity(64);
        startup.push_str(term::ENTER_ALT_SCREEN);
        startup.push_str(term::ENABLE_MOUSE);
        startup.push_str(term::ENABLE_BRACKETED_PASTE);
        startup.push_str(term::HIDE_CURSOR);
        if let Some(bg) = self.painter.pad_bg {
            startup.push_str(&term::set_default_bg(bg));
        }
        self.deps.write(&startup).map_err(ViewError::new)?;

        self.draw(false)?;
        if self.section_highlighter.is_some() {
            self.start_section_highlights()?;
        }

        if let Some(ref sem) = self.shared_sem
            && !(self.session.is_diff() && self.session.doc().structure.len() > 256)
        {
            let sem_bg = Arc::clone(sem);
            self.prewarm_handle = thread::Builder::new()
                .name("hixide-prewarm".to_owned())
                .stack_size(16 * 1024 * 1024)
                .spawn(move || sem_bg.prewarm())
                .ok();
        }

        let mut leftover: Vec<u8> = Vec::new();

        while !self.session.quit {
            if self.drain_worker_messages()? {
                break;
            }

            let read_bytes = match self.tty.next_event() {
                PagerPollEvent::TtyBytes(bytes) => bytes,
                PagerPollEvent::TtyEof => break,
                PagerPollEvent::TtyError(msg) => {
                    self.cleanup();
                    return Err(ViewError::new(format!("hixide: {msg}")));
                }
                PagerPollEvent::Woken => {
                    if self.drain_worker_messages()? {
                        break;
                    }
                    continue;
                }
                PagerPollEvent::TimerFired(slot) => {
                    if self.handle_timer(slot)? {
                        break;
                    }
                    continue;
                }
                PagerPollEvent::Signal(sig) => {
                    self.handle_signal(sig)?;
                    continue;
                }
            };

            let chunk = if leftover.is_empty() {
                read_bytes
            } else {
                let mut joined = std::mem::take(&mut leftover);
                joined.extend_from_slice(&read_bytes);
                joined
            };
            let decoded = decode_keys(&chunk);
            leftover = if decoded.rest.len() > MAX_DECODE_LEFTOVER_BYTES {
                Vec::new()
            } else {
                decoded.rest
            };

            if decoded.keys.is_empty() {
                continue;
            }

            let mut push_started = false;
            for key in &decoded.keys {
                self.stop_reveal();
                self.stop_expiry();
                self.stop_push();
                push_started = false;

                let mut paint_failure: Option<ViewError> = None;
                {
                    let deps = self.deps.as_ref();
                    let painter = &mut self.painter;
                    let tty = &mut self.tty;
                    let mut on_button_press = |pushed: PushedFrame| {
                        if let Err(err) = painter.paint(deps, &pushed.doc, &pushed.view, false) {
                            paint_failure = Some(err);
                            return;
                        }
                        tty.set_timer(TimerSlot::Push, PUSH_FRAME_MS);
                        push_started = true;
                    };
                    self.session.handle_key(key, Some(&mut on_button_press));
                }
                if let Some(err) = paint_failure {
                    return Err(err);
                }

                self.service_settings();
                self.start_requested()?;
                if self.session.quit {
                    break;
                }
            }

            if self.session.quit {
                self.stop_reveal();
                self.stop_expiry();
                if push_started {
                    self.stop_push();
                    self.tty.delay(PUSH_FRAME_MS);
                }
                break;
            }

            if !self.session.task_dialog_up() {
                self.stop_watching();
            }
            if self.stop_parses.is_some() && !self.is_highlighting() {
                self.end_parses(None);
            }
            if !self.session.pull_request_quit_pending() {
                self.tty.cancel_timer(TimerSlot::Quit);
            }

            if !self.start_reveal() && !push_started {
                self.draw(false)?;
                self.start_expiry();
            }
            if self.session.needs_reparse {
                self.schedule_reparse();
            }
        }

        self.teardown_all();
        Ok(())
    }
}

fn resolve_console_size(deps: &dyn PagerDeps) -> (usize, usize) {
    if let Ok((cols, rows)) = deps.console_size()
        && cols > 0
        && rows > 0
    {
        return (cols, rows);
    }
    let width = deps
        .env("COLUMNS")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(80);
    let height = deps
        .env("LINES")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(24);
    (width, height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse_diff;
    use crate::diffdoc::{
        DiffWorkspace, PendingParses, WorkspaceCache, build_diff_document_with_options,
    };
    use crate::diffedit::diff_source;
    use crate::github::{GitHubRefusal, MergeMethod};
    use crate::languages::plain_text_language;
    use crate::languages::registry::language_for_name;
    use crate::model::ViewMode;
    use std::collections::HashSet;
    use std::fs;

    struct NoGitHub;

    impl PullRequestService for NoGitHub {
        fn create(
            &self,
            _request: &CreateRequest,
            _step: crate::tasklog::BeginStep<'_>,
            _cancel: &CancelToken,
        ) -> Result<String, ServiceError> {
            Err(ServiceError::Other("these tests create nothing".to_owned()))
        }

        fn merge(
            &self,
            _request: &MergeRequest,
            _step: crate::tasklog::BeginStep<'_>,
            _cancel: &CancelToken,
        ) -> Result<(), ServiceError> {
            Err(ServiceError::Other("these tests merge nothing".to_owned()))
        }
    }

    impl GitHubApi for NoGitHub {
        fn find(
            &self,
            _target: &PullRequestTarget,
            _cancel: &CancelToken,
        ) -> Result<Option<PullRequest>, ServiceError> {
            Err(ServiceError::Other("these tests find nothing".to_owned()))
        }

        fn default_branch(
            &self,
            _repository: &str,
            _cancel: &CancelToken,
        ) -> Result<String, ServiceError> {
            Err(ServiceError::Other("these tests ask nothing".to_owned()))
        }

        fn merge_method(
            &self,
            _repository: &str,
            _cancel: &CancelToken,
        ) -> Result<MergeMethod, ServiceError> {
            Err(ServiceError::Other("these tests merge nothing".to_owned()))
        }
    }

    enum FakeStep {
        Bytes(Vec<u8>),
        Eof,
        Signal(PagerSignal),
        FireTimer(TimerSlot),
        FireAllTimers,
        ParserLoaded,
        ParserFailed(String),
        WaitWoken,
    }

    #[derive(Default)]
    struct TtyTracker {
        raw_modes: Vec<bool>,
        closes: usize,
        delays: Vec<u64>,
        armed_timers: HashSet<TimerSlot>,
        woken: Arc<(Mutex<usize>, Condvar)>,
    }

    type ParserListener = Box<dyn Fn(Option<String>) + Send + Sync>;
    type ParserListeners = Arc<Mutex<Vec<ParserListener>>>;
    type SectionBatchCallback = Box<dyn Fn(SectionBatchMsg) + Send + Sync>;
    type StopHighlightFn = Box<dyn FnOnce() + Send>;
    type BgHighlightFn = Box<
        dyn Fn(
                Arc<DeferredSectionHighlighter>,
                Arc<AtomicUsize>,
                SectionBatchCallback,
            ) -> StopHighlightFn
            + Send
            + Sync,
    >;

    struct FakeTty {
        steps: VecDeque<FakeStep>,
        tracker: Arc<Mutex<TtyTracker>>,
        woken: Arc<(Mutex<usize>, Condvar)>,
        parser_listeners: ParserListeners,
        set_raw_fails_on_disable: bool,
        close_fails: bool,
    }

    impl PagerTty for FakeTty {
        fn set_raw(&mut self, mode: bool) -> Result<(), String> {
            self.tracker.lock().unwrap().raw_modes.push(mode);
            if self.set_raw_fails_on_disable && !mode {
                return Err("setRaw failed".to_owned());
            }
            Ok(())
        }

        fn close(&mut self) -> Result<(), String> {
            self.tracker.lock().unwrap().closes += 1;
            if self.close_fails {
                return Err("close failed".to_owned());
            }
            Ok(())
        }

        fn waker(&self) -> Arc<dyn Fn() + Send + Sync> {
            let pair = Arc::clone(&self.woken);
            Arc::new(move || {
                let (lock, cv) = &*pair;
                *lock.lock().unwrap() += 1;
                cv.notify_all();
            })
        }

        fn set_timer(&mut self, slot: TimerSlot, _delay_ms: u64) {
            self.tracker.lock().unwrap().armed_timers.insert(slot);
        }

        fn cancel_timer(&mut self, slot: TimerSlot) {
            self.tracker.lock().unwrap().armed_timers.remove(&slot);
        }

        fn has_timer(&self, slot: TimerSlot) -> bool {
            self.tracker.lock().unwrap().armed_timers.contains(&slot)
        }

        fn delay(&mut self, ms: u64) {
            self.tracker.lock().unwrap().delays.push(ms);
        }

        fn next_event(&mut self) -> PagerPollEvent {
            loop {
                if !matches!(self.steps.front(), Some(FakeStep::WaitWoken)) {
                    let (lock, _) = &*self.woken;
                    let mut count = lock.lock().unwrap();
                    if *count > 0 {
                        *count -= 1;
                        return PagerPollEvent::Woken;
                    }
                }
                let Some(step) = self.steps.pop_front() else {
                    return PagerPollEvent::TtyEof;
                };
                match step {
                    FakeStep::Bytes(b) => return PagerPollEvent::TtyBytes(b),
                    FakeStep::Eof => return PagerPollEvent::TtyEof,
                    FakeStep::Signal(s) => return PagerPollEvent::Signal(s),
                    FakeStep::FireTimer(slot) => {
                        let was_armed = self.tracker.lock().unwrap().armed_timers.remove(&slot);
                        if was_armed {
                            return PagerPollEvent::TimerFired(slot);
                        }
                    }
                    FakeStep::FireAllTimers => {
                        let armed: Vec<TimerSlot> = ALL_TIMERS
                            .into_iter()
                            .filter(|s| self.tracker.lock().unwrap().armed_timers.contains(s))
                            .collect();
                        if let Some(&first) = armed.first() {
                            for &rest in armed.iter().skip(1).rev() {
                                self.steps.push_front(FakeStep::FireTimer(rest));
                            }
                            self.tracker.lock().unwrap().armed_timers.remove(&first);
                            return PagerPollEvent::TimerFired(first);
                        }
                    }
                    FakeStep::ParserLoaded => {
                        let listeners = self.parser_listeners.lock().unwrap();
                        for l in listeners.iter() {
                            l(None);
                        }
                        drop(listeners);
                        let (lock, _) = &*self.woken;
                        let mut count = lock.lock().unwrap();
                        *count = count.saturating_sub(1);
                        return PagerPollEvent::Woken;
                    }
                    FakeStep::ParserFailed(msg) => {
                        let listeners = self.parser_listeners.lock().unwrap();
                        for l in listeners.iter() {
                            l(Some(msg.clone()));
                        }
                        drop(listeners);
                        let (lock, _) = &*self.woken;
                        let mut count = lock.lock().unwrap();
                        *count = count.saturating_sub(1);
                        return PagerPollEvent::Woken;
                    }
                    FakeStep::WaitWoken => {
                        let (lock, cv) = &*self.woken;
                        let mut count = lock.lock().unwrap();
                        while *count == 0 {
                            count = cv.wait(count).unwrap();
                        }
                        *count -= 1;
                        return PagerPollEvent::Woken;
                    }
                }
            }
        }
    }

    struct FakePager {
        open_throws: bool,
        set_raw_fails_on_disable: bool,
        close_fails: bool,
        console_size_result: Result<(usize, usize), String>,
        write_throws_from: Option<usize>,
        add_signal_throws_for: Option<PagerSignal>,
        remove_signal_throws: bool,
        env_vars: HashMap<String, String>,
        steps: Mutex<VecDeque<FakeStep>>,
        writes: Mutex<Vec<String>>,
        exited: Mutex<Vec<i32>>,
        installed_signals: Mutex<Vec<PagerSignal>>,
        removed_signals: Mutex<Vec<PagerSignal>>,
        tracker: Arc<Mutex<TtyTracker>>,
        parser_listeners: ParserListeners,
        bg_highlight: Option<BgHighlightFn>,
        blame_fn: Option<Arc<dyn BlameRunner>>,
    }

    impl FakePager {
        fn new(steps: Vec<FakeStep>) -> Arc<Self> {
            Arc::new(Self {
                open_throws: false,
                set_raw_fails_on_disable: false,
                close_fails: false,
                console_size_result: Ok((80, 24)),
                write_throws_from: None,
                add_signal_throws_for: None,
                remove_signal_throws: false,
                env_vars: HashMap::new(),
                steps: Mutex::new(steps.into()),
                writes: Mutex::new(Vec::new()),
                exited: Mutex::new(Vec::new()),
                installed_signals: Mutex::new(Vec::new()),
                removed_signals: Mutex::new(Vec::new()),
                tracker: Arc::new(Mutex::new(TtyTracker::default())),
                parser_listeners: Arc::new(Mutex::new(Vec::new())),
                bg_highlight: None,
                blame_fn: None,
            })
        }

        fn writes(&self) -> Vec<String> {
            self.writes.lock().unwrap().clone()
        }

        fn all_output(&self) -> String {
            self.writes.lock().unwrap().join("")
        }
    }

    impl PagerDeps for FakePager {
        fn open_tty(&self) -> Result<Box<dyn PagerTty>, String> {
            if self.open_throws {
                return Err("no controlling terminal".to_owned());
            }
            let woken = Arc::clone(&self.tracker.lock().unwrap().woken);
            let steps = std::mem::take(&mut *self.steps.lock().unwrap());
            Ok(Box::new(FakeTty {
                steps,
                tracker: Arc::clone(&self.tracker),
                woken,
                parser_listeners: Arc::clone(&self.parser_listeners),
                set_raw_fails_on_disable: self.set_raw_fails_on_disable,
                close_fails: self.close_fails,
            }))
        }

        fn write(&self, text: &str) -> Result<(), String> {
            let mut w = self.writes.lock().unwrap();
            w.push(text.to_owned());
            if let Some(limit) = self.write_throws_from
                && w.len() >= limit
            {
                return Err("write failed".to_owned());
            }
            Ok(())
        }

        fn console_size(&self) -> Result<(usize, usize), String> {
            self.console_size_result.clone()
        }

        fn env(&self, key: &str) -> Option<String> {
            self.env_vars.get(key).cloned()
        }

        fn add_signal_listener(&self, signal: PagerSignal) -> Result<(), String> {
            if self.add_signal_throws_for == Some(signal) {
                return Err("unsupported".to_owned());
            }
            self.installed_signals.lock().unwrap().push(signal);
            Ok(())
        }

        fn remove_signal_listener(&self, signal: PagerSignal) -> Result<(), String> {
            if self.remove_signal_throws {
                return Err("remove failed".to_owned());
            }
            self.removed_signals.lock().unwrap().push(signal);
            Ok(())
        }

        fn exit(&self, code: i32) -> ViewError {
            self.exited.lock().unwrap().push(code);
            ViewError::new(format!("exit {code}"))
        }

        fn on_grammar_load(
            &self,
            listener: Box<dyn Fn(Option<String>) + Send + Sync>,
        ) -> Box<dyn FnOnce() + Send> {
            self.parser_listeners.lock().unwrap().push(listener);
            let list_ref = Arc::clone(&self.parser_listeners);
            Box::new(move || {
                list_ref.lock().unwrap().clear();
            })
        }

        fn push_io(
            &self,
            _output: Arc<dyn TaskOutput>,
            _cancel: CancelToken,
        ) -> Result<Box<dyn PushIo>, String> {
            Err("these tests push nothing".to_owned())
        }

        fn git(&self, _args: &[&str]) -> Option<String> {
            None
        }

        fn open(&self, _url: &str) -> bool {
            false
        }

        fn github(&self) -> Arc<dyn GitHubApi> {
            Arc::new(NoGitHub)
        }

        fn touch_gate(&self, _token: &str) -> Box<dyn PullRequestService> {
            Box::new(NoGitHub)
        }

        fn pull_request_list(&self, _cancel: &CancelToken) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn relay(&self, _address: &str) -> Option<RelayConnect> {
            None
        }

        fn blame(&self) -> Arc<dyn BlameRunner> {
            self.blame_fn.clone().unwrap_or_else(|| {
                Arc::new(|_req: &crate::model::BlameRequest, _cancel: &BlameCancel| {
                    Err("these tests blame nothing".to_owned())
                })
            })
        }

        fn files(&self) -> Box<dyn FileGateway> {
            real_file_gateway()
        }

        fn highlight_sections(
            &self,
            highlighter: Arc<DeferredSectionHighlighter>,
            viewport_line: Arc<AtomicUsize>,
            on_batch: Box<dyn Fn(SectionBatchMsg) + Send + Sync>,
        ) -> Box<dyn FnOnce() + Send> {
            if let Some(ref f) = self.bg_highlight {
                return f(highlighter, viewport_line, on_batch);
            }
            let cancelled = Arc::new(AtomicBool::new(false));
            let handle = start_section_highlight_workers(
                highlighter,
                viewport_line,
                cancelled,
                on_batch,
            );
            Box::new(move || {
                handle.cancel();
                handle.join();
            })
        }
    }

    fn sample_doc() -> Document {
        Document::plain("export const x = 1;\nconst y = x;\n")
    }

    #[test]
    fn missing_controlling_tty_returns_clean_view_error() {
        let mut fake = FakePager::new(Vec::new());
        Arc::get_mut(&mut fake).unwrap().open_throws = true;

        let err = run_pager_with_deps(sample_doc(), PagerOptions::default(), None, None, fake)
            .expect_err("expected /dev/tty error");
        assert!(
            err.message
                .contains("hixide: cannot open /dev/tty for keyboard input"),
            "unexpected message: {}",
            err.message
        );
        assert!(err.message.contains("or use --plain."));
    }

    #[test]
    fn enters_and_leaves_alt_screen_mouse_paste_and_synchronized_frames() {
        let fake = FakePager::new(vec![FakeStep::Eof]);
        let opts = PagerOptions {
            session: SessionOptions {
                color: true,
                show_line_numbers: false,
                ..SessionOptions::default()
            },
            ..PagerOptions::default()
        };
        run_pager_with_deps(sample_doc(), opts, None, None, fake.clone()).expect("pager run");

        let out = fake.all_output();
        assert!(out.contains(term::ENTER_ALT_SCREEN));
        assert!(out.contains(term::LEAVE_ALT_SCREEN));
        assert!(out.contains(term::ENABLE_MOUSE));
        assert!(out.contains(term::DISABLE_MOUSE));
        assert!(out.contains(term::ENABLE_BRACKETED_PASTE));
        assert!(out.contains(term::DISABLE_BRACKETED_PASTE));
        assert!(out.contains(SYNC_START));
        assert!(out.contains(SYNC_END));
        let set_bg = term::set_default_bg(ui::STATUS_BAR.bg.unwrap());
        assert!(out.contains(&set_bg));
        assert!(out.contains(term::RESET_DEFAULT_BG));
        assert!(!out.contains(term::REPORT_ALL_KEYS));
        assert!(!out.contains(term::REPORT_KEYS_AS_BEFORE));

        let tracker = fake.tracker.lock().unwrap();
        assert_eq!(tracker.raw_modes, vec![true, false]);
        assert_eq!(tracker.closes, 1);
    }

    #[test]
    fn restores_terminal_and_closes_tty_when_initial_write_fails() {
        let mut fake = FakePager::new(vec![FakeStep::Eof]);
        Arc::get_mut(&mut fake).unwrap().write_throws_from = Some(1);

        let err = run_pager_with_deps(
            sample_doc(),
            PagerOptions::default(),
            None,
            None,
            fake.clone(),
        )
        .expect_err("write must fail");
        assert_eq!(err.message, "write failed");

        let tracker = fake.tracker.lock().unwrap();
        assert_eq!(tracker.raw_modes, vec![true, false]);
        assert_eq!(tracker.closes, 1);
    }

    #[test]
    fn cleanup_tolerates_raw_mode_close_and_signal_removal_errors() {
        let mut fake = FakePager::new(vec![
            FakeStep::Bytes(vec![0xce]),
            FakeStep::Bytes(vec![0xbb]),
            FakeStep::Eof,
        ]);
        {
            let m = Arc::get_mut(&mut fake).unwrap();
            m.set_raw_fails_on_disable = true;
            m.close_fails = true;
            m.add_signal_throws_for = Some(PagerSignal::SigWinch);
            m.remove_signal_throws = true;
        }

        run_pager_with_deps(
            sample_doc(),
            PagerOptions::default(),
            None,
            None,
            fake.clone(),
        )
        .expect("cleanup tolerates failures");
        assert_eq!(fake.tracker.lock().unwrap().closes, 1);
    }

    #[test]
    fn sigint_and_sigterm_restore_terminal_and_exit_with_expected_codes() {
        for (sig, expected_code) in [(PagerSignal::SigInt, 130), (PagerSignal::SigTerm, 143)] {
            let fake = FakePager::new(vec![FakeStep::Signal(sig)]);
            let err = run_pager_with_deps(
                sample_doc(),
                PagerOptions::default(),
                None,
                None,
                fake.clone(),
            )
            .expect_err("signal must exit");
            assert_eq!(err.message, format!("exit {expected_code}"));
            assert_eq!(*fake.exited.lock().unwrap(), vec![expected_code]);
            assert!(fake.all_output().contains(term::LEAVE_ALT_SCREEN));
            assert_eq!(fake.tracker.lock().unwrap().raw_modes, vec![true, false]);
        }
    }

    #[test]
    fn sigwinch_and_console_size_fallbacks_update_dimensions() {
        let mut fake = FakePager::new(vec![
            FakeStep::Signal(PagerSignal::SigWinch),
            FakeStep::Eof,
        ]);
        {
            let m = Arc::get_mut(&mut fake).unwrap();
            m.console_size_result = Err("no console".to_owned());
            m.env_vars.insert("COLUMNS".to_owned(), "120".to_owned());
            m.env_vars.insert("LINES".to_owned(), "42".to_owned());
        }
        assert_eq!(resolve_console_size(fake.as_ref()), (120, 42));

        run_pager_with_deps(
            sample_doc(),
            PagerOptions::default(),
            None,
            None,
            fake.clone(),
        )
        .expect("sigwinch redraws cleanly");

        let mut fallback_default = FakePager::new(vec![FakeStep::Eof]);
        Arc::get_mut(&mut fallback_default)
            .unwrap()
            .console_size_result = Err("no console".to_owned());
        assert_eq!(resolve_console_size(fallback_default.as_ref()), (80, 24));
    }

    #[test]
    fn semantics_prewarm_runs_after_first_frame_and_disposes_on_exit() {
        struct SpySemantics {
            prewarmed: Arc<AtomicU64>,
            writes_at_prewarm: Arc<AtomicU64>,
            disposed: Arc<AtomicU64>,
            fake: Arc<FakePager>,
        }

        impl Semantics for SpySemantics {
            fn type_at(&self, _offset: usize) -> Option<String> {
                None
            }
            fn definition_of(&self, _offset: usize) -> Vec<DefTarget> {
                Vec::new()
            }
            fn file_lines(&self, _file_path: &str) -> Option<Vec<Line>> {
                None
            }
            fn prewarm(&self) {
                let count = self.fake.writes().len() as u64;
                self.writes_at_prewarm.store(count, Ordering::Release);
                self.prewarmed.fetch_add(1, Ordering::AcqRel);
            }
            fn dispose(&self) {
                self.disposed.fetch_add(1, Ordering::AcqRel);
            }
        }

        let fake = FakePager::new(vec![FakeStep::Eof]);
        let prewarmed = Arc::new(AtomicU64::new(0));
        let writes_at_prewarm = Arc::new(AtomicU64::new(0));
        let disposed = Arc::new(AtomicU64::new(0));
        let spy = Box::new(SpySemantics {
            prewarmed: Arc::clone(&prewarmed),
            writes_at_prewarm: Arc::clone(&writes_at_prewarm),
            disposed: Arc::clone(&disposed),
            fake: Arc::clone(&fake),
        });

        run_pager_with_deps(sample_doc(), PagerOptions::default(), Some(spy), None, fake)
            .expect("pager with semantics");

        assert_eq!(prewarmed.load(Ordering::Acquire), 1);
        assert!(
            writes_at_prewarm.load(Ordering::Acquire) >= 2,
            "first frame must be drawn before prewarm"
        );
        assert_eq!(disposed.load(Ordering::Acquire), 1);
    }

    #[test]
    fn background_section_highlights_patch_session_join_workers_and_invoke_parses_ended() {
        struct MemWs(String);
        impl DiffWorkspace for MemWs {
            fn resolve(&self, path: &str) -> Option<String> {
                Some(format!("/ws/{path}"))
            }
            fn read(&self, abs_path: &str) -> Option<String> {
                (abs_path == "/ws/answer.ts").then(|| self.0.clone())
            }
        }

        let file_text = "export const answer = 42;\n".to_owned();
        let diff = format!(
            "diff --git a/answer.ts b/answer.ts\n--- a/answer.ts\n+++ b/answer.ts\n@@ -1 +1 @@\n-export const answer = 41;\n+{file_text}"
        );
        let ws = Arc::new(MemWs(file_text));
        let cache = WorkspaceCache::new();
        let pending = PendingParses::new(0);
        let model = parse_diff(&diff).expect("valid diff");
        let ts_lang = language_for_name("typescript").expect("ts language");
        let built = build_diff_document_with_options(
            &diff,
            &model,
            ws.as_ref(),
            Some(&cache),
            ViewMode::Source,
            None,
            Some(&pending),
        )
        .expect("build diff doc");
        let source = diff_source(
            Arc::clone(&ws),
            built.edit,
            Some(cache),
            None,
            Some(pending.clone()),
        );
        let highlighter = pending
            .take_section_highlighter(ws as Arc<dyn DiffWorkspace>)
            .expect("deferred section highlighter");
        assert_eq!(highlighter.pending_file_count(), 1);

        let ended_count = Arc::new(AtomicU64::new(0));
        let stopped_count = Arc::new(AtomicU64::new(0));
        let ended_ref = Arc::clone(&ended_count);
        let stopped_ref = Arc::clone(&stopped_count);

        let mut fake = FakePager::new(vec![FakeStep::WaitWoken, FakeStep::Eof]);
        Arc::get_mut(&mut fake).unwrap().bg_highlight =
            Some(Box::new(move |hl, vp, on_batch| {
                let handle = start_section_highlight_workers(
                    hl,
                    vp,
                    Arc::new(AtomicBool::new(false)),
                    on_batch,
                );
                let stop_ctr = Arc::clone(&stopped_ref);
                Box::new(move || {
                    stop_ctr.fetch_add(1, Ordering::AcqRel);
                    handle.cancel();
                    handle.join();
                })
            }));

        run_pager_with_deps(
            built.doc,
            PagerOptions {
                session: SessionOptions {
                    color: true,
                    ..SessionOptions::default()
                },
                section_highlighter: Some(highlighter),
                parses_ended: Some(Box::new(move || {
                    ended_ref.fetch_add(1, Ordering::AcqRel);
                })),
            },
            None,
            Some(source),
            fake.clone(),
        )
        .expect("pager background section highlight");

        assert_eq!(ts_lang.id(), "typescript");
        assert_eq!(stopped_count.load(Ordering::Acquire), 1);
        assert_eq!(ended_count.load(Ordering::Acquire), 1);
        let writes = fake.writes();
        let bg_set = term::set_default_bg(ui::STATUS_BAR.bg.unwrap());
        let batch_frames_with_osc11 = writes[2..]
            .iter()
            .filter(|w| w.contains(&bg_set))
            .count();
        assert_eq!(
            batch_frames_with_osc11, 0,
            "incremental section batch draws must use changed_only without re-emitting OSC 11"
        );
    }

    #[test]
    fn task_error_formatting_quotes_github_refusal_reasons() {
        let plain_refusal = ServiceError::Refusal(GitHubRefusal::new(403, ""));
        assert_eq!(
            crate::tasklog::plain_text(&service_failure_text(&plain_refusal)),
            "GitHub answered 403."
        );

        let detailed_refusal = ServiceError::Refusal(GitHubRefusal::new(
            422,
            r#"{"message":"Validation Failed","errors":[{"message":"A pull request already exists"}]}"#,
        ));
        let parts = service_failure_text(&detailed_refusal);
        assert!(parts.iter().any(TaskPart::is_quote));
        assert_eq!(
            crate::tasklog::plain_text(&parts),
            "GitHub answered 422: Validation Failed. A pull request already exists."
        );
        assert!(!TaskError::Service(detailed_refusal).is_retryable());
        assert!(TaskError::Service(plain_refusal).is_retryable());
    }

    #[test]
    fn real_pager_deps_wires_home_files_git_and_empty_background_parses() {
        let unique = format!(
            "hixide-pager-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let home = std::env::temp_dir().join(unique);
        fs::create_dir_all(home.join(".cache")).unwrap();

        let deps = real_pager_deps_for_home(&home);
        deps.write("").expect("empty write");
        assert!(deps.env("PATH").is_some());
        assert_eq!(deps.env("HIXIDE_DEFINITELY_UNSET_TEST_VAR"), None);
        assert!(deps.relay("").is_none());
        assert!(deps.relay("localhost:8081").is_some());
        assert!(!deps.files().cwd().is_empty());

        let cancel = CancelToken::new();
        assert_eq!(deps.pull_request_list(&cancel).unwrap(), None);
        fs::write(
            home.join(".cache").join("github-prs.tsv"),
            "octo/repo\tfeature\t7\n",
        )
        .unwrap();
        assert_eq!(
            deps.pull_request_list(&cancel).unwrap().as_deref(),
            Some("octo/repo\tfeature\t7\n")
        );

        let tg_err = deps
            .touch_gate("work")
            .merge(
                &MergeRequest {
                    repository: "octo/repo".to_owned(),
                    number: 7,
                    method: MergeMethod::Squash,
                    sha: "c0ffee".to_owned(),
                },
                &|_, _| Box::new(|| {}),
                &cancel,
            )
            .expect_err("missing touch-gate server config");
        assert!(
            tg_err.to_string().contains("touch-gate"),
            "unexpected error: {tg_err}"
        );

        struct EmptyWs;
        impl DiffWorkspace for EmptyWs {
            fn resolve(&self, _: &str) -> Option<String> {
                None
            }
            fn read(&self, _: &str) -> Option<String> {
                None
            }
        }
        let empty_hl = Arc::new(DeferredSectionHighlighter::new(
            Arc::from(""),
            Arc::new(crate::diff::DiffModel {
                files: Vec::new(),
                lines: Vec::new(),
            }),
            Vec::new(),
            Arc::new(EmptyWs),
            None,
            ViewMode::Source,
            Vec::new(),
        ));
        let stop = deps.highlight_sections(
            empty_hl,
            Arc::new(AtomicUsize::new(0)),
            Box::new(|_| {}),
        );
        stop();
        assert_eq!(plain_text_language().id(), "plain-text");

        if let Some(ver) = deps.git(&["--version"]) {
            assert!(ver.starts_with("git version "));
        }

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn timer_deadlines_sleep_indefinitely_when_idle_and_compute_exact_poll_timeout() {
        let base = Instant::now();
        let mut timers: HashMap<TimerSlot, Instant> = HashMap::new();

        assert_eq!(next_poll_timeout_ms(&timers, base), -1);
        assert_eq!(earliest_expired_timer(&timers, base), None);

        timers.insert(TimerSlot::Reveal, base + Duration::from_micros(400));
        assert_eq!(next_poll_timeout_ms(&timers, base), 1);

        timers.clear();
        timers.insert(TimerSlot::Reparse, base + Duration::from_millis(150));
        timers.insert(TimerSlot::Spinner, base + Duration::from_millis(90));
        assert_eq!(next_poll_timeout_ms(&timers, base), 90);
        assert_eq!(earliest_expired_timer(&timers, base), None);
        assert_eq!(
            earliest_expired_timer(&timers, base + Duration::from_millis(95)),
            Some(TimerSlot::Spinner)
        );
        assert_eq!(
            earliest_expired_timer(&timers, base + Duration::from_millis(200)),
            Some(TimerSlot::Spinner)
        );
        assert_eq!(
            next_poll_timeout_ms(&timers, base + Duration::from_millis(200)),
            0
        );
    }

    #[test]
    fn parser_load_callbacks_spinner_timers_and_section_failures_report_status_cleanly() {
        use crate::diffdoc::DiffFileLanguages;
        use crate::languages::{HunkStructureContext, Language, LanguageMetadata};
        use crate::model::StructureNode;

        struct BrokenLang;
        impl Language for BrokenLang {
            fn id(&self) -> &'static str {
                "broken-test"
            }
            fn metadata(&self) -> &'static LanguageMetadata {
                static META: LanguageMetadata = LanguageMetadata {
                    extensions: &[".broken"],
                    filenames: &[],
                    filename_patterns: &[],
                    aliases: &[],
                    interpreters: &[],
                    signatures: &[],
                    shared_extensions: &[],
                };
                &META
            }
            fn parse_document(&self, _: &str, _: Option<&str>, _: bool) -> Document {
                panic!("broken.ts: syntax failure");
            }
            fn highlight_lines(&self, _: &str, _: Option<&str>, _: bool) -> Vec<Line> {
                panic!("broken.ts: syntax failure");
            }
            fn create_highlighter(
                &self,
                _: &str,
                _: Option<&str>,
            ) -> Box<dyn crate::languages::Highlighter> {
                unreachable!()
            }
            fn hunk_structure(&self, _: HunkStructureContext<'_>) -> Vec<StructureNode> {
                Vec::new()
            }
        }

        struct MemWs(String);
        impl DiffWorkspace for MemWs {
            fn resolve(&self, path: &str) -> Option<String> {
                Some(format!("/ws/{path}"))
            }
            fn read(&self, abs_path: &str) -> Option<String> {
                (abs_path == "/ws/broken.ts").then(|| self.0.clone())
            }
        }

        let file_text = "const broken = 1;\n".to_owned();
        let diff = format!(
            "diff --git a/broken.ts b/broken.ts\n--- a/broken.ts\n+++ b/broken.ts\n@@ -1 +1 @@\n-const broken = 0;\n+{file_text}"
        );
        let ws = Arc::new(MemWs(file_text));
        let pending = PendingParses::new(0);
        let model = parse_diff(&diff).expect("valid diff");
        let broken_lang: Arc<dyn Language> = Arc::new(BrokenLang);
        let langs = vec![DiffFileLanguages {
            old_language: Arc::clone(&broken_lang),
            new_language: broken_lang,
        }];
        let built = build_diff_document_with_options(
            &diff,
            &model,
            ws.as_ref(),
            None,
            ViewMode::Source,
            Some(&langs),
            Some(&pending),
        )
        .expect("build diff doc");
        let highlighter = pending
            .take_section_highlighter(ws as Arc<dyn DiffWorkspace>)
            .expect("section highlighter");

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_for_worker = Arc::clone(&gate);
        let ended = Arc::new(AtomicU64::new(0));
        let ended_ref = Arc::clone(&ended);

        let mut fake = FakePager::new(vec![
            FakeStep::FireAllTimers,
            FakeStep::ParserLoaded,
            FakeStep::ParserFailed("tree-sitter init error".to_owned()),
            FakeStep::WaitWoken,
            FakeStep::Eof,
        ]);
        Arc::get_mut(&mut fake).unwrap().console_size_result = Ok((120, 24));
        Arc::get_mut(&mut fake).unwrap().bg_highlight =
            Some(Box::new(move |hl, vp, on_batch| {
                let g = Arc::clone(&gate_for_worker);
                let worker = thread::spawn(move || {
                    let (lock, cv) = &*g;
                    let mut go = lock.lock().unwrap();
                    while !*go {
                        go = cv.wait(go).unwrap();
                    }
                    drop(go);
                    let handle = start_section_highlight_workers(
                        hl,
                        vp,
                        Arc::new(AtomicBool::new(false)),
                        on_batch,
                    );
                    handle.join();
                });
                Box::new(move || {
                    let _ = worker.join();
                })
            }));

        // Release the worker once the parser listener fires so FireAllTimers, ParserLoaded, and
        // ParserFailed all execute while background section highlighting is active.
        let release_gate = Arc::clone(&gate);
        let _unsub = fake.on_grammar_load(Box::new(move |failure| {
            if failure.is_some() {
                let (lock, cv) = &*release_gate;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }
        }));

        run_pager_with_deps(
            built.doc,
            PagerOptions {
                session: SessionOptions {
                    color: false,
                    ..SessionOptions::default()
                },
                section_highlighter: Some(highlighter),
                parses_ended: Some(Box::new(move || {
                    ended_ref.fetch_add(1, Ordering::AcqRel);
                })),
            },
            None,
            None,
            fake.clone(),
        )
        .expect("pager handles parser events and failed section highlight");
        assert_eq!(ended.load(Ordering::Acquire), 1);
        let output = fake.all_output();
        assert!(
            output.contains(
                "Some files could not be highlighted, and are shown as plain text: broken.ts: syntax failure"
            ),
            "expected panic failure status message in output, got: {output}"
        );
    }

    #[test]
    fn worker_create_merge_and_relay_watch_emit_expected_task_events() {
        struct MockGitHub {
            created_url: Result<String, ServiceError>,
            merge_result: Result<(), ServiceError>,
        }

        impl PullRequestService for MockGitHub {
            fn create(
                &self,
                req: &CreateRequest,
                _step: crate::tasklog::BeginStep<'_>,
                _cancel: &CancelToken,
            ) -> Result<String, ServiceError> {
                assert_eq!(req.repository, "octo/repo");
                assert_eq!(req.head, "feature");
                assert_eq!(req.base, "main");
                self.created_url.clone()
            }

            fn merge(
                &self,
                req: &MergeRequest,
                _step: crate::tasklog::BeginStep<'_>,
                _cancel: &CancelToken,
            ) -> Result<(), ServiceError> {
                assert_eq!(req.repository, "octo/repo");
                assert_eq!(req.number, 42);
                self.merge_result.clone()
            }
        }

        impl GitHubApi for MockGitHub {
            fn find(
                &self,
                _target: &PullRequestTarget,
                _cancel: &CancelToken,
            ) -> Result<Option<PullRequest>, ServiceError> {
                Ok(None)
            }

            fn default_branch(
                &self,
                _repository: &str,
                _cancel: &CancelToken,
            ) -> Result<String, ServiceError> {
                Ok("main".to_owned())
            }

            fn merge_method(
                &self,
                _repository: &str,
                _cancel: &CancelToken,
            ) -> Result<MergeMethod, ServiceError> {
                Ok(MergeMethod::Squash)
            }
        }

        struct PrDeps {
            gh: Arc<MockGitHub>,
            tsv: Option<String>,
            relay_frame: Option<Vec<u8>>,
        }

        impl PagerDeps for PrDeps {
            fn open_tty(&self) -> Result<Box<dyn PagerTty>, String> {
                Err("unused".to_owned())
            }
            fn write(&self, _text: &str) -> Result<(), String> {
                Ok(())
            }
            fn console_size(&self) -> Result<(usize, usize), String> {
                Ok((80, 24))
            }
            fn env(&self, _key: &str) -> Option<String> {
                None
            }
            fn add_signal_listener(&self, _signal: PagerSignal) -> Result<(), String> {
                Ok(())
            }
            fn remove_signal_listener(&self, _signal: PagerSignal) -> Result<(), String> {
                Ok(())
            }
            fn exit(&self, code: i32) -> ViewError {
                ViewError::new(format!("exit {code}"))
            }
            fn on_grammar_load(
                &self,
                _listener: Box<dyn Fn(Option<String>) + Send + Sync>,
            ) -> Box<dyn FnOnce() + Send> {
                Box::new(|| {})
            }
            fn push_io(
                &self,
                _output: Arc<dyn TaskOutput>,
                _cancel: CancelToken,
            ) -> Result<Box<dyn PushIo>, String> {
                Err("unused".to_owned())
            }
            fn git(&self, args: &[&str]) -> Option<String> {
                match args {
                    ["remote", "get-url", "--push", "origin"] => {
                        Some("git@github.com:octo/repo.git\n".to_owned())
                    }
                    ["remote", "get-url", "origin"] => {
                        Some("git@github.com:octo/repo.git\n".to_owned())
                    }
                    [
                        "rev-list",
                        "--reverse",
                        "--no-merges",
                        "--right-only",
                        "--cherry-pick",
                        "--end-of-options",
                        "refs/remotes/origin/main...HEAD",
                        "--",
                    ] => Some("deadbeef\n".to_owned()),
                    [
                        "-c",
                        "log.showSignature=false",
                        "log",
                        "-1",
                        "--format=%s%x00%b",
                        "deadbeef",
                        "--",
                    ] => Some("Add feature\0Body details.\n".to_owned()),
                    _ => None,
                }
            }
            fn open(&self, _url: &str) -> bool {
                true
            }
            fn github(&self) -> Arc<dyn GitHubApi> {
                self.gh.clone()
            }
            fn touch_gate(&self, _token: &str) -> Box<dyn PullRequestService> {
                Box::new(NoGitHub)
            }
            fn pull_request_list(&self, _cancel: &CancelToken) -> Result<Option<String>, String> {
                Ok(self.tsv.clone())
            }
            fn relay(&self, _address: &str) -> Option<RelayConnect> {
                let frame = self.relay_frame.clone()?;
                Some(Arc::new(move |_cancel| {
                    Ok( crate::github_relay::RelayConnection::new(
                        Box::new(io::Cursor::new(frame.clone())),
                        Arc::new(|| {}),
                        Box::new(|| Ok(())),
                    ))
                }))
            }
            fn blame(&self) -> Arc<dyn BlameRunner> {
                Arc::new(|_req: &crate::model::BlameRequest, _cancel: &BlameCancel| {
                    Err("unused".to_owned())
                })
            }
            fn files(&self) -> Box<dyn FileGateway> {
                real_file_gateway()
            }
        }

        let (tx, rx) = mpsc::channel();
        let chan = WorkerChannel {
            tx,
            waker: Arc::new(|| {}),
        };
        let out = TaskChannelOutput {
            task_id: 1,
            next_step_id: Arc::new(AtomicU64::new(1)),
            chan: chan.clone(),
        };
        let settings = ViewSettings {
            pull_request_tool: PullRequestTool::Api,
            touch_gate_token: String::new(),
            quit_on_pull_request: true,
            quit_delay: 500,
            webhook_relay: "relay.example:8081".to_owned(),
        };
        let cancel = CancelToken::new();

        let body = r#"{"action":"opened","pull_request":{"html_url":"https://github.com/octo/repo/pull/42","head":{"ref":"feature","sha":"deadbeef","repo":{"html_url":"https://github.com/octo/repo"}}}}"#;
        let http_req =
            format!("POST /webhook HTTP/1.1\r\nX-GitHub-Event: pull_request\r\n\r\n{body}");
        let mut relay_frame = (http_req.len() as u32).to_be_bytes().to_vec();
        relay_frame.extend_from_slice(http_req.as_bytes());

        let deps_ok: Arc<dyn PagerDeps> = Arc::new(PrDeps {
            gh: Arc::new(MockGitHub {
                created_url: Ok("https://github.com/octo/repo/pull/42".to_owned()),
                merge_result: Ok(()),
            }),
            tsv: None,
            relay_frame: Some(relay_frame),
        });

        let (created_summary, created_retry) = create_pull_request_on_worker(
            &deps_ok, &out, &settings, "feature", "origin", "main", &cancel,
        );
        assert!(created_retry.is_none());
        assert_eq!(
            crate::tasklog::plain_text(&created_summary),
            "Created https://github.com/octo/repo/pull/42"
        );

        let (merged_summary, merged_retry) = merge_pull_request_on_worker(
            &deps_ok,
            &out,
            &MergeRequest {
                repository: "octo/repo".to_owned(),
                number: 42,
                method: MergeMethod::Squash,
                sha: "deadbeef".to_owned(),
            },
            &settings,
            &cancel,
        );
        assert!(merged_retry.is_none());
        assert_eq!(
            crate::tasklog::plain_text(&merged_summary),
            "Merged https://github.com/octo/repo/pull/42"
        );

        let head = crate::pullrequest::PullRequestHead {
            repository: "https://github.com/octo/repo".to_owned(),
            branch: "feature".to_owned(),
            commit: "deadbeef".to_owned(),
        };
        let slot = Arc::new(ActiveWatchSlot::new());
        start_watching_on_worker(
            &deps_ok,
            &chan,
            &slot,
            &settings,
            &cancel,
            words("Waiting for pull request"),
            Some(Box::new(move |delivery| opened_pull_request(delivery, &head))),
        );

        drop(out);
        drop(chan);
        drop(slot);
        drop(cancel);

        let mut saw_quit_for_pr = 0usize;
        let mut saw_watch_matched = false;
        for msg in rx {
            match msg {
                WorkerMsg::TaskQuitForPr { url, delay, .. } => {
                    assert_eq!(url, "https://github.com/octo/repo/pull/42");
                    assert_eq!(delay, 500);
                    saw_quit_for_pr += 1;
                }
                WorkerMsg::WatchMatched {
                    url, quit_delay, ..
                } => {
                    assert_eq!(url, "https://github.com/octo/repo/pull/42");
                    assert_eq!(quit_delay, 500);
                    saw_watch_matched = true;
                }
                _ => {}
            }
        }
        assert_eq!(saw_quit_for_pr, 2);
        assert!(saw_watch_matched);
    }

    #[test]
    fn real_tty_waits_on_controlling_dev_tty_without_pollnval_and_reads_key() {
        use std::io::{BufRead as _, Write as _};
        use std::os::unix::process::CommandExt as _;

        if std::env::var_os("HIXIDE_REAL_TTY_CHILD").is_some() {
            // Standard streams are pipes in this child process, so RealTty::open opens `/dev/tty`
            // on the controlling terminal attached in `pre_exec`.
            let shared_fd = Arc::new(AtomicI32::new(-1));
            let signals = Arc::new(Mutex::new(None));
            let mut tty = RealTty::open(shared_fd, signals).expect("open controlling /dev/tty");
            tty.set_raw(true).expect("set raw mode on /dev/tty");

            // 1. With no key pressed, next_event waits until the armed timer expires.
            tty.set_timer(TimerSlot::Spinner, 30);
            assert_eq!(
                tty.next_event(),
                PagerPollEvent::TimerFired(TimerSlot::Spinner)
            );

            // 2. Signal readiness to the parent over piped stdout, then wait for a real keystroke.
            io::stdout().write_all(b"READY\n").unwrap();
            io::stdout().flush().unwrap();

            let ev = tty.next_event();
            let _ = tty.close();
            assert_eq!(ev, PagerPollEvent::TtyBytes(vec![b'j']));
            return;
        }

        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        assert_eq!(
            unsafe {
                libc::openpty(
                    &raw mut master,
                    &raw mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0,
            "openpty failed"
        );
        set_fd_cloexec(master);

        let exe = std::env::current_exe().expect("test binary path");
        let mut cmd = std::process::Command::new(exe);
        cmd.env("HIXIDE_REAL_TTY_CHILD", "1")
            .args([
                "--exact",
                "pager::tests::real_tty_waits_on_controlling_dev_tty_without_pollnval_and_reads_key",
                "--nocapture",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(slave, libc::TIOCSCTTY as _, 0 as libc::c_int) < 0 {
                    return Err(io::Error::last_os_error());
                }
                // Keep `slave` open across `exec` to retain the session's controlling terminal.
                // Descriptors `0`, `1`, and `2` remain pipes so `RealTty::open` opens `/dev/tty`.
                Ok(())
            });
        }

        let mut child = cmd.spawn().expect("spawn RealTty child");
        unsafe {
            libc::close(slave);
        }

        let child_out = child.stdout.take().expect("child stdout");
        let mut reader = io::BufReader::new(child_out);
        let mut saw_ready = false;
        let mut line = String::new();
        while reader.read_line(&mut line).expect("read child stdout") > 0 {
            if line == "READY\n" {
                saw_ready = true;
                break;
            }
            line.clear();
        }
        if !saw_ready {
            child.stdout = Some(reader.into_inner());
            let output = child.wait_with_output().expect("wait failed child");
            panic!(
                "child exited before READY: status={:?} stdout={} stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        child.stdout = Some(reader.into_inner());

        let key: u8 = b'j';
        let wn = unsafe { libc::write(master, (&raw const key).cast::<libc::c_void>(), 1) };
        assert_eq!(wn, 1);

        let output = child.wait_with_output().expect("wait for RealTty child");
        unsafe {
            libc::close(master);
        }
        assert!(
            output.status.success(),
            "RealTty `/dev/tty` child failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn real_tty_reports_diagnostic_error_when_descriptor_becomes_invalid() {
        if std::env::var_os("HIXIDE_INVALID_FD_CHILD").is_some() {
            let mut master: RawFd = -1;
            let mut slave: RawFd = -1;
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &raw mut master,
                        &raw mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            set_fd_cloexec(master);
            set_fd_cloexec(slave);
            set_fd_nonblock(slave).unwrap();

            let mut orig_termios: libc::termios = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::tcgetattr(slave, &raw mut orig_termios) }, 0);
            let hub = SignalHubInner::new().unwrap();
            let sig_r = hub.read_fd;
            let mut tty = RealTty {
                tty_fd: slave,
                shared_tty_fd: Arc::new(AtomicI32::new(slave)),
                orig_termios,
                in_raw_mode: false,
                closed: false,
                wake_pipe: Some(WakePipe::new().unwrap()),
                signals: Arc::new(Mutex::new(Some(hub))),
                sig_read_fd: sig_r,
                pending_signals: VecDeque::new(),
                timers: HashMap::new(),
            };

            // Closing the slave descriptor underneath RealTty causes select() to fail with EBADF
            // and return PagerPollEvent::TtyError.
            unsafe {
                libc::close(slave);
            }
            let ev = tty.next_event();
            tty.tty_fd = -1;
            let _ = tty.close();
            unsafe {
                libc::close(master);
            }
            assert!(
                matches!(ev, PagerPollEvent::TtyError(ref msg) if !msg.is_empty()),
                "expected TtyError diagnostic, got {ev:?}"
            );
            return;
        }

        let exe = std::env::current_exe().expect("test binary path");
        let output = std::process::Command::new(exe)
            .env("HIXIDE_INVALID_FD_CHILD", "1")
            .args([
                "--exact",
                "pager::tests::real_tty_reports_diagnostic_error_when_descriptor_becomes_invalid",
                "--nocapture",
            ])
            .output()
            .expect("spawn invalid fd child");
        assert!(
            output.status.success(),
            "invalid fd child failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn start_watching_on_worker_does_not_deadlock_when_relay_connection_fails() {
        struct RefusedRelayDeps(Arc<FakePager>);
        impl PagerDeps for RefusedRelayDeps {
            fn open_tty(&self) -> Result<Box<dyn PagerTty>, String> {
                self.0.open_tty()
            }
            fn write(&self, text: &str) -> Result<(), String> {
                self.0.write(text)
            }
            fn console_size(&self) -> Result<(usize, usize), String> {
                self.0.console_size()
            }
            fn env(&self, key: &str) -> Option<String> {
                self.0.env(key)
            }
            fn add_signal_listener(&self, signal: PagerSignal) -> Result<(), String> {
                self.0.add_signal_listener(signal)
            }
            fn remove_signal_listener(&self, signal: PagerSignal) -> Result<(), String> {
                self.0.remove_signal_listener(signal)
            }
            fn exit(&self, code: i32) -> ViewError {
                self.0.exit(code)
            }
            fn on_grammar_load(
                &self,
                listener: Box<dyn Fn(Option<String>) + Send + Sync>,
            ) -> Box<dyn FnOnce() + Send> {
                self.0.on_grammar_load(listener)
            }
            fn push_io(
                &self,
                output: Arc<dyn TaskOutput>,
                cancel: CancelToken,
            ) -> Result<Box<dyn PushIo>, String> {
                self.0.push_io(output, cancel)
            }
            fn git(&self, args: &[&str]) -> Option<String> {
                self.0.git(args)
            }
            fn open(&self, url: &str) -> bool {
                self.0.open(url)
            }
            fn github(&self) -> Arc<dyn GitHubApi> {
                self.0.github()
            }
            fn touch_gate(&self, token: &str) -> Box<dyn PullRequestService> {
                self.0.touch_gate(token)
            }
            fn pull_request_list(&self, cancel: &CancelToken) -> Result<Option<String>, String> {
                self.0.pull_request_list(cancel)
            }
            fn relay(&self, _address: &str) -> Option<RelayConnect> {
                Some(Arc::new(|_cancel| {
                    Err("Connection refused (os error 61)".to_owned())
                }))
            }
            fn blame(&self) -> Arc<dyn BlameRunner> {
                self.0.blame()
            }
            fn files(&self) -> Box<dyn FileGateway> {
                self.0.files()
            }
        }

        let deps: Arc<dyn PagerDeps> = Arc::new(RefusedRelayDeps(FakePager::new(Vec::new())));
        let (tx, rx) = mpsc::channel();
        let chan = WorkerChannel {
            tx,
            waker: Arc::new(|| {}),
        };
        let slot = Arc::new(ActiveWatchSlot::new());
        let settings = ViewSettings {
            quit_on_pull_request: true,
            webhook_relay: "127.0.0.1:9".to_owned(),
            ..ViewSettings::default()
        };
        let cancel = CancelToken::new();
        let head = crate::pullrequest::PullRequestHead {
            repository: "https://github.com/octo/repo".to_owned(),
            branch: "feature".to_owned(),
            commit: "deadbeef".to_owned(),
        };

        start_watching_on_worker(
            &deps,
            &chan,
            &slot,
            &settings,
            &cancel,
            words("Waiting for pull request"),
            Some(Box::new(move |delivery| opened_pull_request(delivery, &head))),
        );
        drop(chan);

        let saw_stopped = rx
            .into_iter()
            .any(|msg| matches!(msg, WorkerMsg::WatchStopped { redraw: true, .. }));
        assert!(saw_stopped, "expected WatchStopped after failed relay connection");
    }

    #[test]
    fn bracketed_paste_64kib_boundaries_and_split_crlf_paste_q_into_buffer_without_quitting() {
        use crate::editsource::{FileSourceOptions, file_source};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hixide-pager-paste-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        for payload_len in 65_530..=65_542 {
            let file_path = dir.join(format!("p_{payload_len}.txt"));
            fs::write(&file_path, b"").unwrap();
            let src = file_source(
                file_path.to_string_lossy().into_owned(),
                None,
                FileSourceOptions::default(),
            );

            let mut chunk1 = Vec::with_capacity(6 + payload_len);
            chunk1.extend_from_slice(b"\x1b[200~");
            chunk1.resize(6 + payload_len, b'a');

            let fake = FakePager::new(vec![
                FakeStep::Bytes(b"e".to_vec()),
                FakeStep::Bytes(chunk1),
                FakeStep::Bytes(b"q\x1b[201~".to_vec()),
                FakeStep::Bytes(b"\x1bOR\x1bq".to_vec()),
            ]);
            run_pager_with_deps(
                Document::plain(""),
                PagerOptions::default(),
                None,
                Some(src),
                fake,
            )
            .expect("pager paste run");

            let saved = fs::read_to_string(&file_path).unwrap();
            assert_eq!(saved.len(), payload_len + 1);
            assert!(saved.ends_with('q'));
        }

        // When `\r\n` splits across a sixty-four-kibibyte flush boundary, saving produces one line break.
        let crlf_split_path = dir.join("split_crlf.txt");
        fs::write(&crlf_split_path, b"").unwrap();
        let split_src = file_source(
            crlf_split_path.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        let mut cr_chunk = Vec::with_capacity(6 + 65_531);
        cr_chunk.extend_from_slice(b"\x1b[200~");
        cr_chunk.resize(6 + 65_530, b'z');
        cr_chunk.push(b'\r');
        let fake_split = FakePager::new(vec![
            FakeStep::Bytes(b"e".to_vec()),
            FakeStep::Bytes(cr_chunk),
            FakeStep::Bytes(b"\ntail\x1b[201~".to_vec()),
            FakeStep::Bytes(b"\x1bOR\x1bq".to_vec()),
        ]);
        run_pager_with_deps(
            Document::plain(""),
            PagerOptions::default(),
            None,
            Some(split_src),
            fake_split,
        )
        .expect("pager split crlf run");
        let saved_split = fs::read_to_string(&crlf_split_path).unwrap();
        assert_eq!(saved_split.matches('\n').count(), 1);
        assert!(saved_split.ends_with("z\ntail"));

        // An unterminated escape parameter stream longer than MAX_DECODE_LEFTOVER_BYTES is discarded,
        // and a subsequent `q` quits the pager.
        let mut runaway_csi = vec![0x1b, b'['];
        runaway_csi.resize(MAX_DECODE_LEFTOVER_BYTES + 8, b'0');
        let fake_runaway = FakePager::new(vec![
            FakeStep::Bytes(runaway_csi),
            FakeStep::Bytes(b"q".to_vec()),
        ]);
        run_pager_with_deps(
            sample_doc(),
            PagerOptions::default(),
            None,
            None,
            fake_runaway,
        )
        .expect("runaway CSI discarded");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sigwinch_never_flags_pending_termination_signal_while_sigint_and_sigterm_do() {
        // Delivering SIGWINCH leaves the pending termination flag unset.
        posix_signal_handler(libc::SIGWINCH);
        assert!(!has_pending_termination_signal());

        if std::env::var_os("HIXIDE_SIGNAL_PENDING_CHILD").is_some() {
            let mut master: RawFd = -1;
            let mut slave: RawFd = -1;
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &raw mut master,
                        &raw mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            set_fd_cloexec(master);
            set_fd_cloexec(slave);
            set_fd_nonblock(slave).unwrap();

            let mut orig_termios: libc::termios = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::tcgetattr(slave, &raw mut orig_termios) }, 0);
            let mut hub = SignalHubInner::new().unwrap();
            assert!(!has_pending_termination_signal());
            hub.install(PagerSignal::SigWinch).unwrap();
            hub.install(PagerSignal::SigInt).unwrap();
            hub.install(PagerSignal::SigTerm).unwrap();
            let sig_r = hub.read_fd;

            let mut tty = RealTty {
                tty_fd: slave,
                shared_tty_fd: Arc::new(AtomicI32::new(slave)),
                orig_termios,
                in_raw_mode: false,
                closed: false,
                wake_pipe: Some(WakePipe::new().unwrap()),
                signals: Arc::new(Mutex::new(Some(hub))),
                sig_read_fd: sig_r,
                pending_signals: VecDeque::new(),
                timers: HashMap::new(),
            };

            let term_pipe_readable = || -> bool {
                let Some(fd) = termination_signal_pipe_read_fd() else {
                    return false;
                };
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&raw mut pfd, 1, 0) };
                rc > 0 && (pfd.revents & libc::POLLIN) != 0
            };

            assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
            assert!(!has_pending_termination_signal());
            assert!(!term_pipe_readable());
            assert_eq!(
                tty.next_event(),
                PagerPollEvent::Signal(PagerSignal::SigWinch)
            );
            assert!(!has_pending_termination_signal());
            assert!(!term_pipe_readable());

            // Raising SIGWINCH followed by SIGINT keeps termination pending while SIGWINCH is
            // popped first, then clears the flag and drains the termination pipe once SIGINT is popped.
            assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
            assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
            assert!(has_pending_termination_signal());
            assert!(term_pipe_readable());
            assert_eq!(
                tty.next_event(),
                PagerPollEvent::Signal(PagerSignal::SigWinch)
            );
            assert!(has_pending_termination_signal());
            assert!(term_pipe_readable());
            assert_eq!(
                tty.next_event(),
                PagerPollEvent::Signal(PagerSignal::SigInt)
            );
            assert!(!has_pending_termination_signal());
            assert!(!term_pipe_readable());

            // An in-flight LSP request ignores SIGWINCH (even while SIGWINCH sits undrained in the
            // main signal pipe) and wakes immediately when a cross-thread SIGINT arrives afterward.
            if let Some(python) = crate::languages::lsp::resolve_executable("python3") {
                use std::io::Write as _;
                let lsp_dir =
                    std::env::temp_dir().join(format!("hixide-sig-lsp-{}", std::process::id()));
                fs::create_dir_all(&lsp_dir).unwrap();
                fs::write(lsp_dir.join(".git"), "").unwrap();
                let gate_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let gate_port = gate_listener.local_addr().unwrap().port();
                let lsp_script = lsp_dir.join("gated_lsp.py");
                fs::write(
                    &lsp_script,
                    format!(
                        r#"import json, socket, sys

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
        conn = socket.create_connection(("127.0.0.1", {gate_port}))
        token = conn.recv(1)
        conn.close()
        if token == b'1':
            send_msg({{'jsonrpc': '2.0', 'id': msg['id'], 'result': {{'contents': '```c\nint survived_winch\n```'}}}})
        else:
            sys.stdin.buffer.read()
            break
"#
                    ),
                )
                .unwrap();

                let sem = Arc::new(crate::languages::lsp::LspSemantics::with_command(
                    crate::languages::lsp::LspServerCommand {
                        program: python.to_string_lossy().into_owned(),
                        args: vec![lsp_script.to_string_lossy().into_owned()],
                        lsp_language_id: "c".to_owned(),
                    },
                    "int x = 1;\n",
                    &crate::languages::SemanticsOptions {
                        cwd: lsp_dir.to_string_lossy().into_owned(),
                        file_name: Some("x.c".to_owned()),
                    },
                ));

                let sem1 = Arc::clone(&sem);
                let worker1 = thread::spawn(move || sem1.type_at(4));
                let (mut conn1, _) = gate_listener.accept().unwrap();
                assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
                conn1.write_all(b"1").unwrap();
                drop(conn1);
                assert_eq!(worker1.join().unwrap(), Some("int survived_winch".to_owned()));

                let sem2 = Arc::clone(&sem);
                let worker2 = thread::spawn(move || sem2.type_at(4));
                let (_conn2, _) = gate_listener.accept().unwrap();
                assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
                assert_eq!(worker2.join().unwrap(), None);

                assert_eq!(
                    tty.next_event(),
                    PagerPollEvent::Signal(PagerSignal::SigWinch)
                );
                assert!(has_pending_termination_signal());
                assert_eq!(
                    tty.next_event(),
                    PagerPollEvent::Signal(PagerSignal::SigInt)
                );
                assert!(!has_pending_termination_signal());
                sem.dispose();
                let _ = fs::remove_dir_all(&lsp_dir);
            }

            assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
            assert!(has_pending_termination_signal());
            assert!(term_pipe_readable());
            let _ = tty.close();
            assert!(!has_pending_termination_signal());
            assert_eq!(termination_signal_pipe_read_fd(), None);
            unsafe {
                libc::close(master);
            }
            return;
        }

        let exe = std::env::current_exe().expect("test binary path");
        let output = std::process::Command::new(exe)
            .env("HIXIDE_SIGNAL_PENDING_CHILD", "1")
            .args([
                "--exact",
                "pager::tests::sigwinch_never_flags_pending_termination_signal_while_sigint_and_sigterm_do",
                "--nocapture",
            ])
            .output()
            .expect("spawn signal pending child");
        assert!(
            output.status.success(),
            "signal pending child failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn caught_panic_under_suppression_guard_preserves_active_tty_restore_while_unsuppressed_panic_restores_fd()
    {
        use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
        use crate::model::StructureNode;

        struct PanickingLanguage;
        impl Language for PanickingLanguage {
            fn id(&self) -> &str {
                "panicking"
            }
            fn metadata(&self) -> &LanguageMetadata {
                static META: LanguageMetadata = LanguageMetadata {
                    extensions: &[],
                    filenames: &[],
                    filename_patterns: &[],
                    aliases: &[],
                    interpreters: &[],
                    signatures: &[],
                    shared_extensions: &[],
                };
                &META
            }
            fn parse_document(
                &self,
                _text: &str,
                _file_name: Option<&str>,
                _mid_file: bool,
            ) -> Document {
                panic!("simulated grammar panic");
            }
            fn highlight_lines(
                &self,
                _text: &str,
                _file_name: Option<&str>,
                _mid_file: bool,
            ) -> Vec<Line> {
                panic!("simulated highlighter panic");
            }
            fn create_highlighter(
                &self,
                _text: &str,
                _file_name: Option<&str>,
            ) -> Box<dyn Highlighter> {
                panic!("simulated highlighter constructor panic");
            }
            fn hunk_structure(&self, _ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
                Vec::new()
            }
        }

        // In an isolated child process, suppressed panics preserve ACTIVE_TTY_RESTORE and write
        // nothing to stderr, while unsuppressed panics emit to stderr and write the reset sequence.
        if std::env::var_os("HIXIDE_PANIC_HOOK_CHILD").is_some() {
            install_terminal_panic_hook();
            let zero_termios: libc::termios = unsafe { std::mem::zeroed() };

            let (rfd, wfd) = open_nonblocking_pipe().unwrap();
            *ACTIVE_TTY_RESTORE
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some((wfd, zero_termios));

            let suppressed_inline = std::panic::catch_unwind(|| {
                let _guard = suppress_terminal_panic_hook();
                panic!("suppressed inline child panic");
            });
            assert!(suppressed_inline.is_err());
            assert!(
                ACTIVE_TTY_RESTORE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
            );

            struct ChildWs;
            impl DiffWorkspace for ChildWs {
                fn resolve(&self, path: &str) -> Option<String> {
                    Some(format!("/ws/{path}"))
                }
                fn read(&self, _: &str) -> Option<String> {
                    Some("abc\n".to_owned())
                }
            }
            let child_diff = "diff --git a/p.x b/p.x\n--- a/p.x\n+++ b/p.x\n@@ -1 +1 @@\n-old\n+abc\n";
            let child_model = Arc::new(parse_diff(child_diff).expect("child diff"));
            let child_lang: Arc<dyn Language> = Arc::new(PanickingLanguage);
            let child_hl = Arc::new(DeferredSectionHighlighter::new(
                Arc::from(child_diff),
                child_model,
                vec![crate::diffdoc::DiffFileLanguages {
                    old_language: Arc::clone(&child_lang),
                    new_language: child_lang,
                }],
                Arc::new(ChildWs),
                None,
                ViewMode::Source,
                vec![0],
            ));
            let failures: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
            let failures_ref = Arc::clone(&failures);
            let child_handle = start_section_highlight_workers(
                child_hl,
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
                Box::new(move |batch| {
                    for sec in batch.sections {
                        failures_ref.lock().unwrap().push(sec.failure);
                    }
                }),
            );
            child_handle.join();
            assert_eq!(
                failures.lock().unwrap().as_slice(),
                &[Some("simulated grammar panic".to_owned())]
            );
            assert!(
                ACTIVE_TTY_RESTORE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
            );
            let mut probe = [0u8; 16];
            assert!(
                unsafe { libc::read(rfd, probe.as_mut_ptr().cast::<libc::c_void>(), probe.len()) }
                    < 0,
                "suppressed panics must not write terminal reset sequences"
            );
            *ACTIVE_TTY_RESTORE
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            unsafe {
                libc::close(rfd);
                libc::close(wfd);
            }

            let (r1, w1) = open_nonblocking_pipe().unwrap();
            REPORTING_ALL_KEYS_ACTIVE.store(false, Ordering::Release);
            *ACTIVE_TTY_RESTORE
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some((w1, zero_termios));
            let _ = std::panic::catch_unwind(|| panic!("unsuppressed without kitty push"));
            assert!(
                ACTIVE_TTY_RESTORE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none()
            );
            let mut out1 = Vec::new();
            drain_pipe(r1, |b| out1.push(b));
            assert_eq!(out1, PANIC_RESET_WITHOUT_POP_KEYS);
            assert!(!out1.starts_with(b"\x1b[<u"));
            unsafe {
                libc::close(r1);
                libc::close(w1);
            }

            let (r2, w2) = open_nonblocking_pipe().unwrap();
            REPORTING_ALL_KEYS_ACTIVE.store(true, Ordering::Release);
            *ACTIVE_TTY_RESTORE
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some((w2, zero_termios));
            let _ = std::panic::catch_unwind(|| panic!("unsuppressed with kitty push"));
            assert!(!REPORTING_ALL_KEYS_ACTIVE.load(Ordering::Acquire));
            let mut out2 = Vec::new();
            drain_pipe(r2, |b| out2.push(b));
            assert_eq!(out2, PANIC_RESET_WITH_POP_KEYS);
            assert!(out2.starts_with(b"\x1b[<u"));
            unsafe {
                libc::close(r2);
                libc::close(w2);
            }
            return;
        }

        let exe = std::env::current_exe().expect("test binary path");
        let output = std::process::Command::new(exe)
            .env("HIXIDE_PANIC_HOOK_CHILD", "1")
            .args([
                "--exact",
                "pager::tests::caught_panic_under_suppression_guard_preserves_active_tty_restore_while_unsuppressed_panic_restores_fd",
                "--nocapture",
            ])
            .output()
            .expect("spawn panic hook child");
        let child_stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "panic hook child failed: stdout={} stderr={child_stderr}",
            String::from_utf8_lossy(&output.stdout),
        );
        assert!(
            !child_stderr.contains("suppressed inline child panic"),
            "suppressed inline panic leaked to stderr: {child_stderr}"
        );
        assert!(
            !child_stderr.contains("simulated grammar panic"),
            "suppressed background parse panic leaked to stderr: {child_stderr}"
        );
        assert!(
            child_stderr.contains("unsuppressed without kitty push"),
            "unsuppressed panic did not reach default stderr hook: {child_stderr}"
        );
        assert!(
            child_stderr.contains("unsuppressed with kitty push"),
            "unsuppressed panic did not reach default stderr hook: {child_stderr}"
        );
    }

    #[test]
    fn section_highlighter_patches_live_pager_and_large_diffs_skip_automatic_prewarm() {
        struct CountingSemantics(Arc<AtomicUsize>);
        impl Semantics for CountingSemantics {
            fn type_at(&self, _offset: usize) -> Option<String> {
                None
            }
            fn definition_of(&self, _offset: usize) -> Vec<crate::languages::DefTarget> {
                Vec::new()
            }
            fn file_lines(&self, _file_path: &str) -> Option<Vec<Line>> {
                None
            }
            fn prewarm(&self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        // 1. Deferred section highlighter streams syntax-colored section batches into the live
        // pager and invokes parses_ended on completion.
        let big_file = "src/diffedit.rs";
        let full_text = fs::read_to_string(big_file).expect("read src/diffedit.rs");
        let first_line = full_text.lines().next().unwrap_or("");
        let diff = format!(
            "diff --git a/{big_file} b/{big_file}\n--- a/{big_file}\n+++ b/{big_file}\n@@ -1 +1 @@\n-// old\n+{first_line}\n"
        );
        let prepared = crate::view::build_prepared_view(
            diff.as_str(),
            None,
            None,
            crate::view::SourceSelection::default(),
            true,
        )
        .expect("prepare deferred diff");
        assert!(prepared.section_highlighter.is_some());
        let ended_count = Arc::new(AtomicUsize::new(0));
        let ended_ref = Arc::clone(&ended_count);
        let orig_ended = prepared.parses_ended;

        let fake = FakePager::new(vec![FakeStep::WaitWoken, FakeStep::Bytes(b"q".to_vec())]);
        run_pager_with_deps(
            prepared.doc,
            PagerOptions {
                session: SessionOptions {
                    color: true,
                    ..SessionOptions::default()
                },
                section_highlighter: prepared.section_highlighter,
                parses_ended: Some(Box::new(move || {
                    ended_ref.fetch_add(1, Ordering::SeqCst);
                    orig_ended();
                })),
            },
            None,
            Some(prepared.edit_source),
            Arc::clone(&fake) as Arc<dyn PagerDeps>,
        )
        .expect("run pager with section highlighter");
        assert_eq!(ended_count.load(Ordering::SeqCst), 1);

        // 2. Positive vs negative automatic prewarm: small diffs prewarm semantics at startup,
        // whereas diffs with more than 256 files skip automatic prewarm.
        let small_prewarms = Arc::new(AtomicUsize::new(0));
        let small_diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-fn a() {}\n+fn b() {}\n";
        let small_model = parse_diff(small_diff).expect("parse small diff");
        let ws = crate::diffdoc::real_workspace(std::path::Path::new("."));
        let small_built = crate::diffdoc::build_diff_document(small_diff, &small_model, &ws);
        let small_src = diff_source(ws.clone(), small_built.edit, None, None, None);
        run_pager_with_deps(
            small_built.doc,
            PagerOptions::default(),
            Some(Box::new(CountingSemantics(Arc::clone(&small_prewarms)))),
            Some(small_src),
            FakePager::new(vec![FakeStep::Bytes(b"q".to_vec())]),
        )
        .expect("small diff pager");
        assert_eq!(small_prewarms.load(Ordering::SeqCst), 1);

        let large_prewarms = Arc::new(AtomicUsize::new(0));
        let mut large_diff = String::new();
        for i in 0..260 {
            large_diff.push_str(&format!(
                "diff --git a/f{i}.txt b/f{i}.txt\n--- a/f{i}.txt\n+++ b/f{i}.txt\n@@ -1 +1 @@\n-a\n+b\n"
            ));
        }
        let large_model = parse_diff(&large_diff).expect("parse large diff");
        let large_built = crate::diffdoc::build_diff_document(&large_diff, &large_model, &ws);
        assert!(large_built.doc.structure.len() > 256);
        let large_src = diff_source(ws, large_built.edit, None, None, None);
        run_pager_with_deps(
            large_built.doc,
            PagerOptions::default(),
            Some(Box::new(CountingSemantics(Arc::clone(&large_prewarms)))),
            Some(large_src),
            FakePager::new(vec![FakeStep::Bytes(b"q".to_vec())]),
        )
        .expect("large diff pager");
        assert_eq!(large_prewarms.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cleanup_leaves_alt_screen_before_stopping_background_section_parses() {
        let diff = concat!(
            "diff --git a/a.ts b/a.ts\n",
            "--- a/a.ts\n",
            "+++ b/a.ts\n",
            "@@ -1 +1 @@\n",
            "-export const a = 1;\n",
            "+export const a = 2;\n",
        );
        let model = parse_diff(diff).expect("parse diff");
        struct SimpleWs;
        impl DiffWorkspace for SimpleWs {
            fn resolve(&self, path: &str) -> Option<String> {
                Some(format!("/ws/{path}"))
            }
            fn read(&self, _: &str) -> Option<String> {
                Some("export const a = 2;\n".to_owned())
            }
        }
        let ws: Arc<dyn DiffWorkspace> = Arc::new(SimpleWs);

        // 1. Positive case: quitting with `q` while background section parses are still running
        // writes LEAVE_ALT_SCREEN before invoking `stop_parses`, and runs `stop_parses` before
        // `run_pager_with_deps` returns.
        let pending_quit = PendingParses::new(0);
        let built_quit = build_diff_document_with_options(
            diff,
            &model,
            ws.as_ref(),
            None,
            ViewMode::Source,
            None,
            Some(&pending_quit),
        )
        .expect("build quit diff");
        let hl_quit = pending_quit
            .take_section_highlighter(Arc::clone(&ws))
            .expect("quit highlighter");

        let mut fake_quit = FakePager::new(vec![FakeStep::Bytes(b"q".to_vec())]);
        let fake_quit_for_stop = Arc::new(Mutex::new(None::<Arc<FakePager>>));
        let fake_quit_lookup = Arc::clone(&fake_quit_for_stop);
        let left_alt_before_stop = Arc::new(AtomicBool::new(false));
        let left_alt_flag = Arc::clone(&left_alt_before_stop);
        let stop_called = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop_called);

        Arc::get_mut(&mut fake_quit).unwrap().bg_highlight =
            Some(Box::new(move |_hl, _vp, _on_batch| {
                let lookup = Arc::clone(&fake_quit_lookup);
                let left_flag = Arc::clone(&left_alt_flag);
                let called = Arc::clone(&stop_flag);
                Box::new(move || {
                    let pager_ref = lookup
                        .lock()
                        .expect("fake lookup")
                        .as_ref()
                        .cloned()
                        .expect("fake pager stored");
                    left_flag.store(
                        pager_ref.all_output().contains(term::LEAVE_ALT_SCREEN),
                        Ordering::SeqCst,
                    );
                    called.store(true, Ordering::SeqCst);
                })
            }));
        *fake_quit_for_stop.lock().expect("store fake") = Some(Arc::clone(&fake_quit));

        run_pager_with_deps(
            built_quit.doc,
            PagerOptions {
                section_highlighter: Some(hl_quit),
                ..PagerOptions::default()
            },
            None,
            None,
            fake_quit,
        )
        .expect("quit while highlighting");
        assert!(stop_called.load(Ordering::SeqCst));
        assert!(
            left_alt_before_stop.load(Ordering::SeqCst),
            "LEAVE_ALT_SCREEN must be written before stop_parses joins worker threads"
        );

        // 2. Negative case: when section highlighting finishes before `q`, `end_parses` invokes
        // `stop_parses` while the pager is still in the alternate screen.
        let pending_done = PendingParses::new(0);
        let built_done = build_diff_document_with_options(
            diff,
            &model,
            ws.as_ref(),
            None,
            ViewMode::Source,
            None,
            Some(&pending_done),
        )
        .expect("build done diff");
        let hl_done = pending_done
            .take_section_highlighter(ws)
            .expect("done highlighter");

        let mut fake_done = FakePager::new(vec![
            FakeStep::WaitWoken,
            FakeStep::Bytes(b"q".to_vec()),
        ]);
        let fake_done_for_stop = Arc::new(Mutex::new(None::<Arc<FakePager>>));
        let fake_done_lookup = Arc::clone(&fake_done_for_stop);
        let left_alt_on_early_stop = Arc::new(AtomicBool::new(true));
        let early_left_flag = Arc::clone(&left_alt_on_early_stop);

        Arc::get_mut(&mut fake_done).unwrap().bg_highlight =
            Some(Box::new(move |hl, vp, on_batch| {
                let handle = start_section_highlight_workers(
                    hl,
                    vp,
                    Arc::new(AtomicBool::new(false)),
                    on_batch,
                );
                handle.join();
                let lookup = Arc::clone(&fake_done_lookup);
                let flag = Arc::clone(&early_left_flag);
                Box::new(move || {
                    let pager_ref = lookup
                        .lock()
                        .expect("fake lookup")
                        .as_ref()
                        .cloned()
                        .expect("fake pager stored");
                    flag.store(
                        pager_ref.all_output().contains(term::LEAVE_ALT_SCREEN),
                        Ordering::SeqCst,
                    );
                })
            }));
        *fake_done_for_stop.lock().expect("store fake") = Some(Arc::clone(&fake_done));

        run_pager_with_deps(
            built_done.doc,
            PagerOptions {
                section_highlighter: Some(hl_done),
                ..PagerOptions::default()
            },
            None,
            None,
            fake_done,
        )
        .expect("finish before quit");
        assert!(
            !left_alt_on_early_stop.load(Ordering::SeqCst),
            "early completion must stop parses before leaving alternate screen"
        );
    }
}
