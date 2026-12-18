use std::collections::{HashMap, VecDeque};
use std::io::{self, Read};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use regex::Regex;
use rustls::pki_types::ServerName;

use crate::github::{ring_crypto_provider, webpki_root_store};

/// Maximum frame payload size accepted from the webhook relay (32 MiB).
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

const DEFAULT_CANCEL_REASON: &str = "the request was aborted";
const GREGORIAN_TO_UNIX_MS: i64 = 12_219_292_800_000;

struct CancelState {
    cancelled: bool,
    reason: Option<String>,
    next_id: u64,
    listeners: Vec<(u64, Box<dyn FnOnce() + Send>)>,
}

/// Thread-safe, zero-polling cancellation token that runs registered callbacks immediately
/// upon cancellation.
#[derive(Clone)]
pub struct CancelToken {
    inner: Arc<Mutex<CancelState>>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.inner.lock().expect("cancel state lock");
        f.debug_struct("CancelToken")
            .field("cancelled", &state.cancelled)
            .field("reason", &state.reason)
            .finish()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(CancelState {
                cancelled: false,
                reason: None,
                next_id: 1,
                listeners: Vec::new(),
            })),
        }
    }

    pub fn cancelled() -> Self {
        Self::cancelled_with(DEFAULT_CANCEL_REASON)
    }

    pub fn cancelled_with(reason: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(CancelState {
                cancelled: true,
                reason: Some(reason.into()),
                next_id: 1,
                listeners: Vec::new(),
            })),
        }
    }

    pub fn cancel(&self) {
        self.cancel_with(DEFAULT_CANCEL_REASON);
    }

    pub fn cancel_with(&self, reason: impl Into<String>) {
        let callbacks = {
            let mut state = self.inner.lock().expect("cancel state lock");
            if state.cancelled {
                return;
            }
            state.cancelled = true;
            state.reason = Some(reason.into());
            std::mem::take(&mut state.listeners)
        };
        for (_, callback) in callbacks {
            callback();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.lock().expect("cancel state lock").cancelled
    }

    pub fn reason(&self) -> Option<String> {
        self.inner.lock().expect("cancel state lock").reason.clone()
    }

    pub fn reason_or_default(&self) -> String {
        self.reason()
            .unwrap_or_else(|| DEFAULT_CANCEL_REASON.to_owned())
    }

    pub fn check(&self) -> Result<(), String> {
        let state = self.inner.lock().expect("cancel state lock");
        if state.cancelled {
            Err(state
                .reason
                .clone()
                .unwrap_or_else(|| DEFAULT_CANCEL_REASON.to_owned()))
        } else {
            Ok(())
        }
    }

    /// Register `callback` to run when this token is cancelled, or run it immediately if
    /// already cancelled. Dropping the returned `CancelGuard` unregisters `callback`.
    pub fn on_cancel(&self, callback: impl FnOnce() + Send + 'static) -> CancelGuard {
        let mut maybe_cb = Some(callback);
        let guard = {
            let mut state = self.inner.lock().expect("cancel state lock");
            if state.cancelled {
                None
            } else {
                let id = state.next_id;
                state.next_id += 1;
                let cb = maybe_cb.take().expect("callback present");
                state.listeners.push((id, Box::new(cb)));
                Some(CancelGuard {
                    inner: Arc::downgrade(&self.inner),
                    id,
                })
            }
        };
        if let Some(cb) = maybe_cb {
            cb();
            CancelGuard {
                inner: Weak::new(),
                id: 0,
            }
        } else {
            guard.expect("guard constructed")
        }
    }
}

/// Guard that unregisters an `on_cancel` listener when dropped before cancellation.
pub struct CancelGuard {
    inner: Weak<Mutex<CancelState>>,
    id: u64,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if self.id == 0 {
            return;
        }
        if let Some(arc) = self.inner.upgrade()
            && let Ok(mut state) = arc.lock()
            && !state.cancelled
        {
            state.listeners.retain(|(entry_id, _)| *entry_id != self.id);
        }
    }
}

/// Parsed `host` and `port` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPort {
    pub host: String,
    pub port: u16,
}

/// Parse a strict `host:port` or `[ipv6]:port` endpoint without credentials, paths, queries,
/// fragments, or surrounding whitespace.
pub fn parse_host_port(address: &str) -> Result<HostPort, String> {
    if address != address.trim()
        || address
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '@' | '?' | '#'))
    {
        return Err(format!("\"{address}\" is not host:port"));
    }
    let Some(colon) = address.rfind(':') else {
        return Err(format!("\"{address}\" names no port"));
    };
    if colon == 0 {
        return Err(format!("\"{address}\" names no port"));
    }
    let raw_host = &address[..colon];
    let raw_port = &address[colon + 1..];
    if raw_port.is_empty() || !raw_port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("\"{address}\" is not host:port"));
    }
    let Ok(port_num) = raw_port.parse::<u32>() else {
        return Err(format!("\"{address}\" names no port"));
    };
    if port_num == 0 || port_num > 65535 {
        return Err(format!("\"{address}\" names no port"));
    }
    let port = port_num as u16;

    if raw_host.starts_with('[') || raw_host.ends_with(']') {
        if !(raw_host.starts_with('[') && raw_host.ends_with(']')) {
            return Err(format!("\"{address}\" is not host:port"));
        }
        let inner = &raw_host[1..raw_host.len() - 1];
        if inner.is_empty() || inner.contains('[') || inner.contains(']') {
            return Err(format!("\"{address}\" is not host:port"));
        }
        return Ok(HostPort {
            host: inner.to_owned(),
            port,
        });
    }
    if raw_host.contains(':') {
        return Err(format!("\"{address}\" is not host:port"));
    }
    Ok(HostPort {
        host: raw_host.to_owned(),
        port,
    })
}

/// One GitHub webhook delivery received from the relay.
#[derive(Debug, Clone, PartialEq)]
pub struct GitHubDelivery {
    pub event: String,
    pub payload: serde_json::Value,
    pub made: Option<i64>,
}

/// Parsed outcome of a single relay frame.
#[derive(Debug, Clone, PartialEq)]
pub enum RelayFrame {
    Delivery(GitHubDelivery),
    Unreadable(String),
}

impl RelayFrame {
    pub fn delivery(&self) -> Option<&GitHubDelivery> {
        match self {
            Self::Delivery(d) => Some(d),
            Self::Unreadable(_) => None,
        }
    }

    pub fn unreadable(&self) -> Option<&str> {
        match self {
            Self::Delivery(_) => None,
            Self::Unreadable(msg) => Some(msg),
        }
    }
}

/// Thread-safe handle that ends a `FrameReader`'s underlying stream so any blocked read
/// returns immediately.
#[derive(Clone)]
pub struct FrameCancelHandle {
    cancelled: Arc<AtomicBool>,
    on_cancel: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl FrameCancelHandle {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(cb) = &self.on_cancel {
            cb();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Buffered reader that assembles exact-length byte slices from an arbitrary `Read` stream.
pub struct FrameReader<R> {
    reader: R,
    buf: VecDeque<u8>,
    cancelled: Arc<AtomicBool>,
    on_cancel: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl<R: Read> FrameReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buf: VecDeque::new(),
            cancelled: Arc::new(AtomicBool::new(false)),
            on_cancel: None,
        }
    }

    pub fn with_canceller(reader: R, on_cancel: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            reader,
            buf: VecDeque::new(),
            cancelled: Arc::new(AtomicBool::new(false)),
            on_cancel: Some(on_cancel),
        }
    }

    pub fn cancel_handle(&self) -> FrameCancelHandle {
        FrameCancelHandle {
            cancelled: Arc::clone(&self.cancelled),
            on_cancel: self.on_cancel.clone(),
        }
    }

    pub fn cancel(&self) {
        self.cancel_handle().cancel();
    }

    pub fn inner_mut(&mut self) -> &mut R {
        &mut self.reader
    }

    pub fn into_inner(self) -> R {
        self.reader
    }

    /// Read the next `length` bytes, returning `Ok(None)` if the stream ends or is cancelled
    /// before `length` bytes arrive.
    pub fn read(&mut self, length: usize) -> io::Result<Option<Vec<u8>>> {
        let mut scratch = [0u8; 8192];
        while self.buf.len() < length {
            if self.cancelled.load(Ordering::Acquire) {
                return Ok(None);
            }
            match self.reader.read(&mut scratch) {
                Ok(0) => return Ok(None),
                Ok(n) => {
                    if self.cancelled.load(Ordering::Acquire) {
                        return Ok(None);
                    }
                    self.buf.extend(&scratch[..n]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    if self.cancelled.load(Ordering::Acquire) {
                        return Ok(None);
                    }
                }
                Err(err) => {
                    if self.cancelled.load(Ordering::Acquire) {
                        return Ok(None);
                    }
                    return Err(err);
                }
            }
        }
        let mut out = Vec::with_capacity(length);
        for _ in 0..length {
            if let Some(b) = self.buf.pop_front() {
                out.push(b);
            }
        }
        Ok(Some(out))
    }

    /// Return `Ok(true)` when the stream reaches EOF with no unread bytes buffered,
    /// and `Ok(false)` once at least one unread byte is available.
    pub fn ended(&mut self) -> io::Result<bool> {
        let mut scratch = [0u8; 4096];
        while self.buf.is_empty() {
            if self.cancelled.load(Ordering::Acquire) {
                return Ok(true);
            }
            match self.reader.read(&mut scratch) {
                Ok(0) => return Ok(true),
                Ok(n) => {
                    if self.cancelled.load(Ordering::Acquire) {
                        return Ok(true);
                    }
                    self.buf.extend(&scratch[..n]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    if self.cancelled.load(Ordering::Acquire) {
                        return Ok(true);
                    }
                }
                Err(err) => {
                    if self.cancelled.load(Ordering::Acquire) {
                        return Ok(true);
                    }
                    return Err(err);
                }
            }
        }
        Ok(false)
    }
}

/// Active connection to the webhook relay.
pub struct RelayConnection {
    reader: Option<Box<dyn Read + Send>>,
    cancel_fn: Arc<dyn Fn() + Send + Sync>,
    close_fn: Option<Box<dyn FnOnce() -> Result<(), String> + Send>>,
}

impl std::fmt::Debug for RelayConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayConnection")
            .field("has_reader", &self.reader.is_some())
            .field("has_close", &self.close_fn.is_some())
            .finish()
    }
}

impl RelayConnection {
    pub fn new(
        reader: Box<dyn Read + Send>,
        cancel_fn: Arc<dyn Fn() + Send + Sync>,
        close_fn: Box<dyn FnOnce() -> Result<(), String> + Send>,
    ) -> Self {
        Self {
            reader: Some(reader),
            cancel_fn,
            close_fn: Some(close_fn),
        }
    }

    /// Complete a TLS 1.3 handshake over `stream` with a server whose certificate names
    /// `host` and comes from a certificate authority in `roots`, aborting if `cancel`
    /// triggers.
    pub fn over_tls(
        mut stream: TcpStream,
        host: &str,
        roots: Arc<rustls::RootCertStore>,
        cancel: Option<&CancelToken>,
    ) -> Result<Self, String> {
        let config = rustls::ClientConfig::builder_with_provider(ring_crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = ServerName::try_from(host.to_owned())
            .map_err(|e| format!("TLS with the relay failed: {host} is not a server name ({e})"))?;
        let mut tls =
            rustls::ClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
        let cancel_stream = stream.try_clone().map_err(|e| e.to_string())?;
        let close_stream = stream.try_clone().map_err(|e| e.to_string())?;
        let cancel_fn: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = cancel_stream.shutdown(Shutdown::Both);
        });
        let on_cancel = Arc::clone(&cancel_fn);
        let _guard = cancel.map(|c| c.on_cancel(move || on_cancel()));
        while tls.is_handshaking() {
            if let Err(err) = tls.complete_io(&mut stream) {
                if let Some(c) = cancel {
                    c.check()?;
                }
                return Err(format!("TLS with the relay failed: {err}"));
            }
        }
        Ok(Self::new(
            Box::new(TlsReader(rustls::StreamOwned::new(tls, stream))),
            cancel_fn,
            Box::new(move || {
                let _ = close_stream.shutdown(Shutdown::Both);
                Ok(())
            }),
        ))
    }

    pub fn cancel_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::clone(&self.cancel_fn)
    }

    pub fn into_frame_reader(mut self) -> (FrameReader<Box<dyn Read + Send>>, RelayCloser) {
        let reader = self
            .reader
            .take()
            .unwrap_or_else(|| Box::new(io::empty()) as Box<dyn Read + Send>);
        let cancel_fn = Arc::clone(&self.cancel_fn);
        let close_fn = self.close_fn.take();
        (
            FrameReader::with_canceller(reader, cancel_fn.clone()),
            RelayCloser {
                cancel_fn,
                close_fn,
            },
        )
    }

    pub fn close(&mut self) -> Result<(), String> {
        (self.cancel_fn)();
        if let Some(close) = self.close_fn.take() {
            close()
        } else {
            Ok(())
        }
    }
}

/// Reads a TLS stream. A close without a TLS `close_notify`, which is how the relay stops,
/// ends the stream like any other close; the frame lengths show when it cuts a frame short.
struct TlsReader(rustls::StreamOwned<rustls::ClientConnection, TcpStream>);

impl Read for TlsReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buf) {
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
            result => result,
        }
    }
}

/// Handle that closes a `RelayConnection` after its reader has been moved into a `FrameReader`.
pub struct RelayCloser {
    cancel_fn: Arc<dyn Fn() + Send + Sync>,
    close_fn: Option<Box<dyn FnOnce() -> Result<(), String> + Send>>,
}

impl RelayCloser {
    pub fn close(&mut self) -> Result<(), String> {
        (self.cancel_fn)();
        if let Some(close) = self.close_fn.take() {
            close()
        } else {
            Ok(())
        }
    }
}

impl Drop for RelayCloser {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Connector function that opens a `RelayConnection`, aborting if `cancel` triggers.
pub type RelayConnect =
    Arc<dyn Fn(Option<&CancelToken>) -> Result<RelayConnection, String> + Send + Sync>;

/// Return a `RelayConnect` for `address` (`host:port`) that speaks TLS 1.3 with
/// `SO_KEEPALIVE` enabled on each socket, trusting the certificate authorities that
/// `webpki-roots` lists, or `None` when `address` is empty.
pub fn relay_address(address: &str) -> Option<RelayConnect> {
    relay_address_trusting(address, webpki_root_store())
}

/// As `relay_address`, trusting only the certificate authorities in `roots`.
pub fn relay_address_trusting(
    address: &str,
    roots: Arc<rustls::RootCertStore>,
) -> Option<RelayConnect> {
    if address.is_empty() {
        return None;
    }
    let owned = address.to_owned();
    Some(Arc::new(move |cancel| {
        let hp = parse_host_port(&owned)?;
        let stream = connect_tcp_stream(&hp.host, hp.port, cancel)?;
        RelayConnection::over_tls(stream, &hp.host, Arc::clone(&roots), cancel)
    }))
}

struct WakePipe {
    read_fd: RawFd,
    write_fd: Arc<Mutex<Option<RawFd>>>,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [0 as RawFd; 2];
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        set_cloexec(fds[0]);
        set_cloexec(fds[1]);
        set_nonblock(fds[0], true)?;
        set_nonblock(fds[1], true)?;
        Ok(Self {
            read_fd: fds[0],
            write_fd: Arc::new(Mutex::new(Some(fds[1]))),
        })
    }

    fn waker(&self) -> impl FnOnce() + Send + 'static {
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

fn set_cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

fn set_nonblock(fd: RawFd, nonblock: bool) -> io::Result<()> {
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

fn enable_so_keepalive(fd: RawFd) -> io::Result<()> {
    let enable: libc::c_int = 1;
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_KEEPALIVE,
            (&raw const enable).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn connect_one_addr(
    addr: SocketAddr,
    wake_read_fd: RawFd,
    cancel: Option<&CancelToken>,
) -> Result<TcpStream, String> {
    if let Some(c) = cancel {
        c.check()?;
    }
    let domain = match addr {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    set_cloexec(fd);
    if let Err(err) = set_nonblock(fd, true) {
        unsafe {
            libc::close(fd);
        }
        return Err(err.to_string());
    }

    let rc = match addr {
        SocketAddr::V4(v4) => {
            let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            #[cfg(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "dragonfly"
            ))]
            {
                sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = v4.port().to_be();
            sa.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes(v4.ip().octets()),
            };
            unsafe {
                libc::connect(
                    fd,
                    (&raw const sa).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(v6) => {
            let mut sa: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            #[cfg(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "dragonfly"
            ))]
            {
                sa.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
            }
            sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sa.sin6_port = v6.port().to_be();
            sa.sin6_flowinfo = v6.flowinfo();
            sa.sin6_addr = libc::in6_addr {
                s6_addr: v6.ip().octets(),
            };
            sa.sin6_scope_id = v6.scope_id();
            unsafe {
                libc::connect(
                    fd,
                    (&raw const sa).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };

    if rc != 0 {
        let err = io::Error::last_os_error();
        let raw = err.raw_os_error();
        if raw != Some(libc::EINPROGRESS) && raw != Some(libc::EINTR) {
            unsafe {
                libc::close(fd);
            }
            return Err(err.to_string());
        }

        loop {
            if let Some(c) = cancel
                && let Err(reason) = c.check()
            {
                unsafe {
                    libc::close(fd);
                }
                return Err(reason);
            }
            let mut fds = [
                libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_read_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let prc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if prc < 0 {
                let perr = io::Error::last_os_error();
                if perr.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                unsafe {
                    libc::close(fd);
                }
                return Err(perr.to_string());
            }
            if fds[1].revents != 0
                || cancel.is_some_and(CancelToken::is_cancelled)
            {
                unsafe {
                    libc::close(fd);
                }
                let reason = cancel
                    .map(CancelToken::reason_or_default)
                    .unwrap_or_else(|| DEFAULT_CANCEL_REASON.to_owned());
                return Err(reason);
            }
            if fds[0].revents != 0 {
                let mut so_error: libc::c_int = 0;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                let grc = unsafe {
                    libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        (&raw mut so_error).cast::<libc::c_void>(),
                        &raw mut len,
                    )
                };
                if grc < 0 {
                    let gerr = io::Error::last_os_error();
                    unsafe {
                        libc::close(fd);
                    }
                    return Err(gerr.to_string());
                }
                if so_error != 0 {
                    unsafe {
                        libc::close(fd);
                    }
                    return Err(io::Error::from_raw_os_error(so_error).to_string());
                }
                break;
            }
        }
    }

    if let Err(err) = set_nonblock(fd, false).and_then(|()| enable_so_keepalive(fd)) {
        unsafe {
            libc::close(fd);
        }
        return Err(err.to_string());
    }

    if let Some(c) = cancel
        && let Err(reason) = c.check()
    {
        unsafe {
            libc::close(fd);
        }
        return Err(reason);
    }

    let stream = unsafe { TcpStream::from_raw_fd(fd) };
    debug_assert!(stream.as_raw_fd() >= 0);
    Ok(stream)
}

/// Open a TCP stream to `host:port` with `SO_KEEPALIVE` enabled, aborting immediately if
/// `cancel` triggers before or during the TCP handshake.
pub fn connect_tcp_stream(
    host: &str,
    port: u16,
    cancel: Option<&CancelToken>,
) -> Result<TcpStream, String> {
    if let Some(c) = cancel {
        c.check()?;
    }
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .collect();
    if addrs.is_empty() {
        return Err(format!("could not resolve {host}:{port}"));
    }
    let pipe = WakePipe::new().map_err(|e| e.to_string())?;
    let _guard = cancel.map(|c| c.on_cancel(pipe.waker()));

    let mut last_err = None;
    for addr in addrs {
        match connect_one_addr(addr, pipe.read_fd, cancel) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                if cancel.is_some_and(CancelToken::is_cancelled) {
                    return Err(err);
                }
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| format!("could not connect to {host}:{port}")))
}

/// Read and parse the next length-prefixed HTTP webhook delivery from `frames`.
/// Returns `Ok(None)` if the stream ends before a complete frame arrives, and `Err` if a
/// frame's declared length exceeds `MAX_FRAME_BYTES`.
pub fn read_delivery<R: Read>(frames: &mut FrameReader<R>) -> Result<Option<RelayFrame>, String> {
    let Some(prefix) = frames.read(4).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let length = u32::from_be_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(format!(
            "a frame of {length} bytes is longer than the relay sends"
        ));
    }
    let Some(request) = frames.read(length).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    Ok(Some(parse_delivery(&request)))
}

/// Parse a raw HTTP webhook request transmitted inside a relay frame.
pub fn parse_delivery(request: &[u8]) -> RelayFrame {
    let Some(end) = find_head_end(request) else {
        return RelayFrame::Unreadable("a request had no end to its head".to_owned());
    };
    let head = String::from_utf8_lossy(&request[..end]);
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in head.split("\r\n").skip(1) {
        if let Some(colon) = line.find(':')
            && colon > 0
        {
            headers.insert(
                line[..colon].trim().to_ascii_lowercase(),
                line[colon + 1..].trim().to_owned(),
            );
        }
    }
    let Some(event) = headers.get("x-github-event").cloned() else {
        return RelayFrame::Unreadable("a request named no event".to_owned());
    };
    let body = String::from_utf8_lossy(&request[end + 4..]);
    let made = headers
        .get("x-github-delivery")
        .and_then(|id| made_at(id));

    let is_form = headers
        .get("content-type")
        .is_some_and(|ct| {
            ct.to_ascii_lowercase()
                .starts_with("application/x-www-form-urlencoded")
        });

    let json_text: std::borrow::Cow<'_, str> = if is_form {
        match form_urlencoded_param(&body, "payload") {
            Some(val) => std::borrow::Cow::Owned(val),
            None => {
                return RelayFrame::Unreadable(format!(
                    "a {event} delivery could not be read: the form carries no payload"
                ));
            }
        }
    } else {
        body
    };

    match serde_json::from_str::<serde_json::Value>(&json_text) {
        Ok(payload) => RelayFrame::Delivery(GitHubDelivery {
            event,
            payload,
            made,
        }),
        Err(err) => {
            RelayFrame::Unreadable(format!("a {event} delivery could not be read: {err}"))
        }
    }
}

fn find_head_end(request: &[u8]) -> Option<usize> {
    request.windows(4).position(|w| w == b"\r\n\r\n")
}

fn uuid_v1_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^([0-9a-f]{8})-([0-9a-f]{4})-1([0-9a-f]{3})-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
            .expect("uuid v1 regex")
    })
}

fn made_at(id: &str) -> Option<i64> {
    let caps = uuid_v1_regex().captures(id)?;
    let hex_ticks = format!("{}{}{}", &caps[3], &caps[2], &caps[1]);
    let ticks = u64::from_str_radix(&hex_ticks, 16).ok()?;
    Some((ticks / 10_000) as i64 - GREGORIAN_TO_UNIX_MS)
}

fn form_urlencoded_param(body: &str, target_key: &str) -> Option<String> {
    for pair in body.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_val) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if decode_urlencoded(raw_key) == target_key {
            return Some(decode_urlencoded(raw_val));
        }
    }
    None
}

fn decode_urlencoded(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    use crate::github::tests::generate_localhost_p256_cert;

    /// A server configuration offering `versions` with a new certificate for `localhost` and
    /// `127.0.0.1`, and the roots that trust only that certificate. Of the relay's two key
    /// exchanges, X25519MLKEM768 and secp384r1, it offers only secp384r1, the one `ring`
    /// has; it offers only AES-256-GCM with SHA-384, as the relay does, and its TLS 1.2
    /// equivalent so that a TLS 1.2 configuration can be built.
    fn test_tls(
        versions: &[&'static rustls::SupportedProtocolVersion],
    ) -> (Arc<rustls::ServerConfig>, Arc<rustls::RootCertStore>) {
        use rustls::crypto::ring::{cipher_suite, kx_group};
        let (cert, key) = generate_localhost_p256_cert();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(cert.clone())).unwrap();
        let mut provider = (*ring_crypto_provider()).clone();
        provider.kx_groups = vec![kx_group::SECP384R1];
        provider.cipher_suites = vec![
            cipher_suite::TLS13_AES_256_GCM_SHA384,
            cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        ];
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(versions)
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
            )
            .unwrap();
        (Arc::new(config), Arc::new(roots))
    }

    /// Accept one connection on `listener` and complete or fail its handshake.
    fn accept_tls(
        listener: &TcpListener,
        config: Arc<rustls::ServerConfig>,
    ) -> rustls::StreamOwned<rustls::ServerConnection, TcpStream> {
        let (mut tcp, _) = listener.accept().unwrap();
        let mut conn = rustls::ServerConnection::new(config).unwrap();
        while conn.is_handshaking() && conn.complete_io(&mut tcp).is_ok() {}
        rustls::StreamOwned::new(conn, tcp)
    }

    fn build_frame(raw_http_request: &str) -> Vec<u8> {
        let body = raw_http_request.as_bytes();
        let mut frame = Vec::with_capacity(4 + body.len());
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(body);
        frame
    }

    struct ChunkedSliceReader {
        data: Vec<u8>,
        pos: usize,
        step: usize,
    }

    impl Read for ChunkedSliceReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let take = buf.len().min(self.step).min(self.data.len() - self.pos);
            buf[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
            self.pos += take;
            Ok(take)
        }
    }

    #[test]
    fn parse_host_port_accepts_ipv4_hostnames_and_bracketed_ipv6_and_rejects_invalid() {
        assert_eq!(
            parse_host_port("127.0.0.1:8081"),
            Ok(HostPort {
                host: "127.0.0.1".into(),
                port: 8081
            })
        );
        assert_eq!(
            parse_host_port("relay.example.test:443"),
            Ok(HostPort {
                host: "relay.example.test".into(),
                port: 443
            })
        );
        assert_eq!(
            parse_host_port("[::1]:9000"),
            Ok(HostPort {
                host: "::1".into(),
                port: 9000
            })
        );
        assert!(parse_host_port("127.0.0.1").unwrap_err().contains("names no port"));
        assert!(parse_host_port("127.0.0.1:0").unwrap_err().contains("names no port"));
        assert!(parse_host_port("127.0.0.1:70000").unwrap_err().contains("names no port"));
        for bad in [
            "127.0.0.1:80/extra",
            "user@127.0.0.1:80",
            "@127.0.0.1:80",
            " 127.0.0.1:80",
            "::1:80",
            "[::1:80",
            "[]:80",
        ] {
            assert!(
                parse_host_port(bad).unwrap_err().contains("is not host:port"),
                "expected host:port error for {bad}"
            );
        }
    }

    #[test]
    fn parses_json_and_form_encoded_frames_uuidv1_timestamps_and_split_chunks() {
        let uuid_v1 = "C232AB00-9414-11EC-B3C8-9F6BDECED846";
        let json_req = [
            "POST /webhook HTTP/1.1",
            "X-GitHub-Event: pull_request",
            &format!("X-GitHub-Delivery: {uuid_v1}"),
            "Content-Type: application/json",
            "",
            r#"{"action":"opened","number":42}"#,
        ]
        .join("\r\n");

        let form_req = [
            "POST /webhook HTTP/1.1",
            "x-github-event: pull_request",
            "x-github-delivery: 550e8400-e29b-41d4-a716-446655440000",
            "content-type: application/x-www-form-urlencoded; charset=utf-8",
            "",
            "payload=%7B%22action%22%3A%22closed%22%2C%22merged%22%3Atrue%2C%22note%22%3A%22a+b%22%7D",
        ]
        .join("\r\n");

        let mut combined = build_frame(&json_req);
        combined.extend_from_slice(&build_frame(&form_req));

        let mut reader = FrameReader::new(ChunkedSliceReader {
            data: combined,
            pos: 0,
            step: 3,
        });

        assert_eq!(
            read_delivery(&mut reader).expect("first frame"),
            Some(RelayFrame::Delivery(GitHubDelivery {
                event: "pull_request".into(),
                payload: serde_json::json!({ "action": "opened", "number": 42 }),
                made: Some(1_645_557_742_000),
            }))
        );
        assert_eq!(
            read_delivery(&mut reader).expect("second frame"),
            Some(RelayFrame::Delivery(GitHubDelivery {
                event: "pull_request".into(),
                payload: serde_json::json!({ "action": "closed", "merged": true, "note": "a b" }),
                made: None,
            }))
        );
        assert_eq!(read_delivery(&mut reader).expect("eof"), None);
    }

    #[test]
    fn reports_malformed_headers_missing_events_bad_payloads_truncated_and_oversized_frames() {
        let no_head_end = build_frame("POST / HTTP/1.1\r\nX-GitHub-Event: push");
        let no_event =
            build_frame("POST / HTTP/1.1\r\nContent-Type: application/json\r\n\r\n{}");
        let bad_form = build_frame(
            "POST / HTTP/1.1\r\nX-GitHub-Event: push\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\nother=1",
        );
        let bad_json = build_frame("POST / HTTP/1.1\r\nX-GitHub-Event: push\r\n\r\n{not-json");
        let truncated =
            build_frame("POST / HTTP/1.1\r\nX-GitHub-Event: push\r\n\r\n{}")[..10].to_vec();

        let mut stream = Vec::new();
        for chunk in [no_head_end, no_event, bad_form, bad_json, truncated] {
            stream.extend_from_slice(&chunk);
        }
        let mut reader = FrameReader::new(io::Cursor::new(stream));

        assert_eq!(
            read_delivery(&mut reader).unwrap(),
            Some(RelayFrame::Unreadable(
                "a request had no end to its head".into()
            ))
        );
        assert_eq!(
            read_delivery(&mut reader).unwrap(),
            Some(RelayFrame::Unreadable("a request named no event".into()))
        );
        let form_err = read_delivery(&mut reader).unwrap().unwrap();
        assert!(
            form_err
                .unreadable()
                .unwrap()
                .contains("the form carries no payload")
        );
        let json_err = read_delivery(&mut reader).unwrap().unwrap();
        assert!(
            json_err
                .unreadable()
                .unwrap()
                .starts_with("a push delivery could not be read:")
        );
        assert_eq!(read_delivery(&mut reader).unwrap(), None);

        let oversized_prefix = ((MAX_FRAME_BYTES as u32) + 1).to_be_bytes().to_vec();
        let mut oversized_reader = FrameReader::new(io::Cursor::new(oversized_prefix));
        assert!(
            read_delivery(&mut oversized_reader)
                .unwrap_err()
                .contains("longer than the relay sends")
        );
    }

    #[test]
    fn connects_over_tls_with_keepalive_streams_frames_and_cancels_cleanly() {
        assert!(relay_address("").is_none());
        let bad = relay_address("127.0.0.1").unwrap();
        assert!(bad(None).unwrap_err().contains("names no port"));

        let (config, roots) = test_tls(&[&rustls::version::TLS13]);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();

        let server_thread = std::thread::spawn(move || {
            let mut first = accept_tls(&listener, Arc::clone(&config));
            let frame = build_frame(
                "POST / HTTP/1.1\r\nX-GitHub-Event: ping\r\n\r\n{\"zen\":\"keep it simple\"}",
            );
            // The relay stops without a TLS close_notify.
            first.write_all(&frame).unwrap();
            first.sock.shutdown(Shutdown::Both).unwrap();
            let mut second = accept_tls(&listener, config);
            let mut buf = [0u8; 16];
            let _ = second.read(&mut buf);
        });

        let connect =
            relay_address_trusting(&format!("localhost:{port}"), Arc::clone(&roots)).unwrap();
        let pre_cancelled = CancelToken::cancelled_with("aborted before connect");
        assert_eq!(
            connect(Some(&pre_cancelled)).err().as_deref(),
            Some("aborted before connect")
        );

        let conn = connect(None).expect("connect first");
        let (mut reader, mut closer) = conn.into_frame_reader();
        assert_eq!(
            read_delivery(&mut reader).expect("read ping"),
            Some(RelayFrame::Delivery(GitHubDelivery {
                event: "ping".into(),
                payload: serde_json::json!({ "zen": "keep it simple" }),
                made: None,
            }))
        );
        assert_eq!(read_delivery(&mut reader).expect("eof"), None);
        let _ = closer.close();

        // Verify SO_KEEPALIVE and blocking read cancellation via shutdown(Shutdown::Both).
        let raw_stream = connect_tcp_stream("127.0.0.1", port, None).expect("connect second");
        let mut keepalive_val: libc::c_int = 0;
        let mut opt_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                raw_stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_KEEPALIVE,
                (&raw mut keepalive_val).cast::<libc::c_void>(),
                &raw mut opt_len,
            )
        };
        assert_eq!(rc, 0);
        assert_ne!(keepalive_val, 0);

        let conn2 =
            RelayConnection::over_tls(raw_stream, "127.0.0.1", roots, None).expect("wrap tcp");
        let (mut reader2, _closer2) = conn2.into_frame_reader();
        let cancel_handle = reader2.cancel_handle();
        let cancel_thread = std::thread::spawn(move || {
            cancel_handle.cancel();
        });
        assert_eq!(read_delivery(&mut reader2).expect("cancelled read"), None);
        cancel_thread.join().expect("join cancel thread");
        server_thread.join().expect("join server thread");
    }

    #[test]
    fn refuses_relays_without_a_trusted_certificate_for_the_name_over_tls_1_3() {
        let tls13: &[&'static rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];
        let tls12: &[&'static rustls::SupportedProtocolVersion] = &[&rustls::version::TLS12];
        for (case, name, trusted, versions, expected) in [
            ("an authority webpki-roots does not list", "localhost", false, tls13, "UnknownIssuer"),
            ("a certificate for another name", "relay.example", true, tls13, "not valid for name"),
            ("TLS 1.2", "localhost", true, tls12, "ProtocolVersion"),
            ("a host that is not a server name", "a b", true, tls13, "a b is not a server name"),
        ] {
            let (config, roots) = test_tls(versions);
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
            let port = listener.local_addr().expect("local addr").port();
            let server_thread = std::thread::spawn(move || {
                accept_tls(&listener, config);
            });
            let err = if trusted {
                let stream = connect_tcp_stream("127.0.0.1", port, None).expect("connect");
                RelayConnection::over_tls(stream, name, roots, None)
            } else {
                relay_address(&format!("{name}:{port}")).unwrap()(None)
            }
            .err()
            .unwrap_or_default();
            assert!(
                err.starts_with("TLS with the relay failed: ") && err.contains(expected),
                "a relay with {case} is refused: {err}"
            );
            server_thread.join().expect("join server thread");
        }
    }
}
