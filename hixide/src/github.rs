use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use regex::Regex;
use rustls::pki_types::ServerName;

use crate::github_relay::{CancelToken, connect_tcp_stream};
use crate::tasklog::BeginStep;

/// Non-retryable HTTP statuses indicating that the request itself cannot succeed.
const FINAL_STATUSES: [u16; 4] = [404, 405, 409, 422];

/// Preferred remote names for a pull request's target repository.
const BASE_REMOTES: [&str; 3] = ["upstream", "github", "origin"];

/// GitHub's HTTP refusal response: status code, raw per-line reason messages, and formatted
/// summary sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubRefusal {
    status: u16,
    reason: String,
    message: String,
}

impl GitHubRefusal {
    pub fn new(status: u16, reply: &str) -> Self {
        let parsed = serde_json::from_str::<serde_json::Value>(reply).ok();
        let top_message = match parsed.as_ref() {
            Some(serde_json::Value::Object(map)) => map
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            _ => reply.trim().to_owned(),
        };
        let nested_errors: Vec<String> = match parsed.as_ref() {
            Some(serde_json::Value::Object(map)) => map
                .get("errors")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            item.as_object()
                                .and_then(|obj| obj.get("message"))
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };

        let mut parts: Vec<String> = Vec::with_capacity(1 + nested_errors.len());
        if !top_message.is_empty() {
            parts.push(top_message);
        }
        for err_msg in nested_errors {
            if !err_msg.is_empty() {
                parts.push(err_msg);
            }
        }

        let sentences: String = parts
            .iter()
            .map(|m| m.trim_end_matches('.'))
            .filter(|m| !m.is_empty())
            .collect::<Vec<&str>>()
            .join(". ");

        let message = if sentences.is_empty() {
            format!("GitHub answered {status}")
        } else {
            format!("GitHub answered {status}: {sentences}")
        };
        let reason = parts.join("\n");

        Self {
            status,
            reason,
            message,
        }
    }

    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn retryable(&self) -> bool {
        !FINAL_STATUSES.contains(&self.status)
    }
}

impl fmt::Display for GitHubRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GitHubRefusal {}

/// Error returned by pull request services (`GitHubApi` and `touch_gate`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceError {
    Refusal(GitHubRefusal),
    Aborted(String),
    Other(String),
}

impl ServiceError {
    pub fn as_refusal(&self) -> Option<&GitHubRefusal> {
        match self {
            Self::Refusal(r) => Some(r),
            Self::Aborted(_) | Self::Other(_) => None,
        }
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Refusal(r) => r.retryable(),
            Self::Aborted(_) | Self::Other(_) => true,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Refusal(r) => r.message(),
            Self::Aborted(msg) | Self::Other(msg) => msg,
        }
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ServiceError {}

impl From<GitHubRefusal> for ServiceError {
    fn from(value: GitHubRefusal) -> Self {
        Self::Refusal(value)
    }
}

/// Target repository and head reference for a branch's pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestTarget {
    pub repository: String,
    pub remote: String,
    pub owner: String,
    pub head: String,
    pub branch: String,
}

/// Open pull request on GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub url: String,
}

/// Commit-derived pull request title and description body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestText {
    pub title: String,
    pub body: String,
}

/// How GitHub combines a pull request's commits into its base branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeMethod {
    Squash,
    Merge,
    Rebase,
}

impl MergeMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Squash => "squash",
            Self::Merge => "merge",
            Self::Rebase => "rebase",
        }
    }

    pub fn from_graphql(name: &str) -> Option<Self> {
        match name {
            "SQUASH" => Some(Self::Squash),
            "MERGE" => Some(Self::Merge),
            "REBASE" => Some(Self::Rebase),
            _ => None,
        }
    }
}

impl fmt::Display for MergeMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parameters for creating a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateRequest {
    pub repository: String,
    pub head: String,
    pub base: String,
    pub title: String,
    pub body: String,
}

/// Parameters for merging an open pull request at an expected head commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeRequest {
    pub repository: String,
    pub number: u64,
    pub method: MergeMethod,
    pub sha: String,
}

/// Service capable of creating and merging pull requests.
pub trait PullRequestService: Send + Sync {
    fn create(
        &self,
        request: &CreateRequest,
        step: BeginStep<'_>,
        cancel: &CancelToken,
    ) -> Result<String, ServiceError>;

    fn merge(
        &self,
        request: &MergeRequest,
        step: BeginStep<'_>,
        cancel: &CancelToken,
    ) -> Result<(), ServiceError>;
}

/// GitHub REST and GraphQL API client operations.
pub trait GitHubApi: PullRequestService {
    fn find(
        &self,
        target: &PullRequestTarget,
        cancel: &CancelToken,
    ) -> Result<Option<PullRequest>, ServiceError>;

    fn default_branch(&self, repository: &str, cancel: &CancelToken)
    -> Result<String, ServiceError>;

    fn merge_method(
        &self,
        repository: &str,
        cancel: &CancelToken,
    ) -> Result<MergeMethod, ServiceError>;
}

fn github_remote_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:(?:https?|ssh|git)://(?:[^@/]+@)?github\.com(?::\d+)?/|[^@/:]+@github\.com:)([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+?)(?:\.git)?/?$",
        )
        .expect("github remote regex")
    })
}

/// Canonical `https://github.com/owner/name` repository page for any GitHub clone URL,
/// or `None` when `remote` does not name a GitHub repository.
pub fn github_repository_page(remote: &str) -> Option<String> {
    let caps = github_remote_regex().captures(remote)?;
    Some(format!("https://github.com/{}/{}", &caps[1], &caps[2]))
}

fn repository_name(url: Option<&str>) -> Option<String> {
    let page = github_repository_page(url?.trim())?;
    page.strip_prefix("https://github.com/").map(str::to_owned)
}

/// Determine where a pull request for `branch` (pushed to `origin`) targets: the first GitHub
/// repository among `upstream`, `github`, and `origin`.
pub fn pull_request_target(
    mut git: impl FnMut(&[&str]) -> Option<String>,
    branch: &str,
) -> Result<PullRequestTarget, String> {
    let origin_raw = git(&["remote", "get-url", "--push", "origin"]);
    let Some(origin) = repository_name(origin_raw.as_deref()) else {
        return Err("origin is not a GitHub repository".to_owned());
    };

    let mut remote = "origin".to_owned();
    let mut repository = origin.clone();
    for candidate in BASE_REMOTES {
        let url = git(&["remote", "get-url", candidate]);
        if let Some(found) = repository_name(url.as_deref()) {
            remote = candidate.to_owned();
            repository = found;
            break;
        }
    }

    let owner = origin.split('/').next().unwrap_or("").to_owned();
    let same = origin.eq_ignore_ascii_case(&repository);
    let head = if same {
        branch.to_owned()
    } else {
        format!("{owner}:{branch}")
    };

    Ok(PullRequestTarget {
        repository,
        remote,
        owner,
        head,
        branch: branch.to_owned(),
    })
}

/// Extract the pull request title and description from the oldest non-merge, non-cherry-picked
/// commit on `HEAD` missing from `refs/remotes/<remote>/<base_branch>`.
pub fn pull_request_text(
    mut git: impl FnMut(&[&str]) -> Option<String>,
    target: &PullRequestTarget,
    base_branch: &str,
) -> Result<PullRequestText, String> {
    let base = format!("refs/remotes/{}/{base_branch}", target.remote);
    let range = format!("{base}...HEAD");
    let Some(listed) = git(&[
        "rev-list",
        "--reverse",
        "--no-merges",
        "--right-only",
        "--cherry-pick",
        "--end-of-options",
        &range,
        "--",
    ]) else {
        return Err(format!(
            "git cannot compare the branch with {base}. Fetching {} may fix that",
            target.remote
        ));
    };

    let Some(first) = listed.split('\n').find(|line| !line.is_empty()) else {
        return Err(format!(
            "the branch has no commits that {base} does not have"
        ));
    };

    let Some(message) = git(&[
        "-c",
        "log.showSignature=false",
        "log",
        "-1",
        "--format=%s%x00%b",
        first,
        "--",
    ]) else {
        return Err(format!("git cannot read commit {first}"));
    };

    let (title, body) = match message.split_once('\0') {
        Some((t, b)) => (t.trim().to_owned(), b.trim().to_owned()),
        None => (message.trim().to_owned(), String::new()),
    };
    Ok(PullRequestText { title, body })
}

/// Web URL of pull request `number` in `repository`.
pub fn pull_request_url(repository: &str, number: u64) -> String {
    format!("https://github.com/{repository}/pull/{number}")
}

/// Look up the single open pull request matching `target` in tab-separated `list`
/// (`repository\tbranch\tnumber`). Returns `None` if zero or multiple entries match.
pub fn listed_pull_request(list: &str, target: &PullRequestTarget) -> Option<PullRequest> {
    let mut matched = Vec::new();
    for line in list.split('\n') {
        let mut cols = line.split('\t');
        let (Some(repository), Some(branch), Some(number_str)) =
            (cols.next(), cols.next(), cols.next())
        else {
            continue;
        };
        if repository.eq_ignore_ascii_case(&target.repository)
            && branch == target.branch
            && !number_str.is_empty()
            && !number_str.starts_with('0')
            && number_str.bytes().all(|b| b.is_ascii_digit())
            && let Ok(num) = number_str.parse::<u64>()
        {
            matched.push(num);
        }
    }
    if matched.len() == 1 {
        let number = matched[0];
        Some(PullRequest {
            number,
            url: pull_request_url(&target.repository, number),
        })
    } else {
        None
    }
}

/// Outbound HTTP request sent by `GitHubClient`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// Inbound HTTP response returned by an `HttpTransport`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

impl HttpResponse {
    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Pluggable HTTP transport signature for `GitHubClient`.
pub type HttpTransport =
    Arc<dyn Fn(&HttpRequest, &CancelToken) -> Result<HttpResponse, ServiceError> + Send + Sync>;

/// Pluggable bearer-token provider signature for `GitHubClient`.
pub type TokenSource =
    Arc<dyn Fn(&CancelToken) -> Result<Option<String>, ServiceError> + Send + Sync>;

pub(crate) fn webpki_root_store() -> Arc<rustls::RootCertStore> {
    static ROOTS: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();
    Arc::clone(ROOTS.get_or_init(|| {
        let mut store = rustls::RootCertStore::empty();
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(store)
    }))
}

struct ParsedHttpsUrl {
    host: String,
    port: u16,
    host_header: String,
    path_and_query: String,
}

fn parse_https_url(url: &str) -> Result<ParsedHttpsUrl, ServiceError> {
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(ServiceError::Other(format!(
            "expected https:// URL, got {url}"
        )));
    };
    let split_idx = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..split_idx];
    let tail = &rest[split_idx..];
    let path_and_query = if tail.is_empty() {
        "/".to_owned()
    } else if tail.starts_with('?') {
        format!("/{tail}")
    } else {
        tail.to_owned()
    };

    let (host, port) = if authority.starts_with('[') {
        let Some(close) = authority.find(']') else {
            return Err(ServiceError::Other(format!("invalid host in {url}")));
        };
        let inner = &authority[1..close];
        let after = &authority[close + 1..];
        let port = if after.is_empty() {
            443
        } else if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| ServiceError::Other(format!("invalid port in {url}")))?
        } else {
            return Err(ServiceError::Other(format!("invalid authority in {url}")));
        };
        (inner.to_owned(), port)
    } else if let Some((h, p)) = authority.split_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| ServiceError::Other(format!("invalid port in {url}")))?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), 443)
    };

    if host.is_empty() || port == 0 {
        return Err(ServiceError::Other(format!("invalid endpoint in {url}")));
    }

    let host_header = if port == 443 {
        if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        }
    } else if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };

    Ok(ParsedHttpsUrl {
        host,
        port,
        host_header,
        path_and_query,
    })
}

/// Pure-Rust HTTPS 1.1 transport backed by `rustls` (`ring` provider) and `webpki_roots`.
pub fn https_send(
    request: &HttpRequest,
    cancel: &CancelToken,
) -> Result<HttpResponse, ServiceError> {
    https_send_with_roots(request, webpki_root_store(), cancel)
}

#[allow(deprecated)]
pub(crate) fn ring_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn resolve_redirect_url(
    base: &ParsedHttpsUrl,
    location: &str,
) -> Result<(String, bool), ServiceError> {
    let loc = location.trim();
    if loc.starts_with("https://") {
        let next = parse_https_url(loc)?;
        let same_origin =
            next.host.eq_ignore_ascii_case(&base.host) && next.port == base.port;
        return Ok((loc.to_owned(), same_origin));
    }
    if loc.starts_with("http://") {
        return Err(ServiceError::Other(format!(
            "Refusing plain-HTTP redirect target: {loc}"
        )));
    }
    if loc.starts_with('/') && !loc.starts_with("//") {
        return Ok((format!("https://{}{loc}", base.host_header), true));
    }
    Err(ServiceError::Other(format!(
        "Unsupported redirect Location header: {loc}"
    )))
}

/// Pure-Rust HTTPS 1.1 transport using the supplied `RootCertStore`, following up to five
/// `301`, `302`, `303`, `307`, and `308` redirects over HTTPS.
pub fn https_send_with_roots(
    request: &HttpRequest,
    roots: Arc<rustls::RootCertStore>,
    cancel: &CancelToken,
) -> Result<HttpResponse, ServiceError> {
    const MAX_REDIRECTS: usize = 5;
    let mut current = request.clone();

    for _hop in 0..=MAX_REDIRECTS {
        let parsed = parse_https_url(&current.url)?;
        let (response, location) =
            https_send_once(&current, &parsed, Arc::clone(&roots), cancel)?;
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        let Some(ref loc) = location else {
            return Ok(response);
        };
        let (next_url, same_origin) = resolve_redirect_url(&parsed, loc)?;
        current.url = next_url;
        if !same_origin {
            current
                .headers
                .retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
        }
        if matches!(response.status, 301..=303)
            && !matches!(current.method.as_str(), "GET" | "HEAD")
        {
            current.method = "GET".to_owned();
            current.body = None;
            current
                .headers
                .retain(|(k, _)| !k.eq_ignore_ascii_case("content-type"));
        }
    }

    Err(ServiceError::Other(
        "Too many HTTP redirects from GitHub.".to_owned(),
    ))
}

fn https_send_once(
    request: &HttpRequest,
    parsed: &ParsedHttpsUrl,
    roots: Arc<rustls::RootCertStore>,
    cancel: &CancelToken,
) -> Result<(HttpResponse, Option<String>), ServiceError> {
    cancel.check().map_err(ServiceError::Aborted)?;

    let config = rustls::ClientConfig::builder_with_provider(ring_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| ServiceError::Other(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();

    let server_name = ServerName::try_from(parsed.host.clone())
        .map_err(|e| ServiceError::Other(e.to_string()))?;
    let tls_conn = rustls::ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| ServiceError::Other(e.to_string()))?;

    let tcp_stream = connect_tcp_stream(&parsed.host, parsed.port, Some(cancel)).map_err(|e| {
        if cancel.is_cancelled() {
            ServiceError::Aborted(cancel.reason_or_default())
        } else {
            ServiceError::Other(e)
        }
    })?;

    let cancel_sock = tcp_stream
        .try_clone()
        .map_err(|e| ServiceError::Other(e.to_string()))?;
    let _cancel_guard = cancel.on_cancel(move || {
        let _ = cancel_sock.shutdown(Shutdown::Both);
    });

    let mut stream = rustls::StreamOwned::new(tls_conn, tcp_stream);

    let map_io_err = |err: io::Error| -> ServiceError {
        if cancel.is_cancelled() {
            ServiceError::Aborted(cancel.reason_or_default())
        } else {
            ServiceError::Other(err.to_string())
        }
    };

    let mut wire = Vec::with_capacity(512 + request.body.as_ref().map_or(0, String::len));
    let _ = write!(
        wire,
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept-Encoding: identity\r\n",
        request.method, parsed.path_and_query, parsed.host_header
    );

    let has_user_agent = request
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"));
    if !has_user_agent {
        wire.extend_from_slice(b"User-Agent: hixide\r\n");
    }

    for (name, value) in &request.headers {
        let _ = write!(wire, "{name}: {value}\r\n");
    }

    if let Some(body) = &request.body {
        let _ = write!(wire, "Content-Length: {}\r\n\r\n", body.len());
        wire.extend_from_slice(body.as_bytes());
    } else if matches!(request.method.as_str(), "POST" | "PUT" | "PATCH") {
        wire.extend_from_slice(b"Content-Length: 0\r\n\r\n");
    } else {
        wire.extend_from_slice(b"\r\n");
    }

    stream.write_all(&wire).map_err(map_io_err)?;
    stream.flush().map_err(map_io_err)?;

    let (response, location) =
        read_http_response(&mut stream, &request.method).map_err(map_io_err)?;
    let _ = stream.sock.shutdown(Shutdown::Both);
    cancel.check().map_err(ServiceError::Aborted)?;
    Ok((response, location))
}

struct HttpBuffer<'a, R> {
    reader: &'a mut R,
    buf: Vec<u8>,
    pos: usize,
}

impl<'a, R: Read> HttpBuffer<'a, R> {
    fn new(reader: &'a mut R) -> Self {
        Self {
            reader,
            buf: Vec::with_capacity(8192),
            pos: 0,
        }
    }

    fn fill_more(&mut self) -> io::Result<usize> {
        let mut chunk = [0u8; 8192];
        loop {
            match self.reader.read(&mut chunk) {
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    return Ok(n);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn read_header_block(&mut self) -> io::Result<Vec<u8>> {
        const MAX_HEADER_BYTES: usize = 1024 * 1024;
        loop {
            let unread = &self.buf[self.pos..];
            if let Some(rel) = unread.windows(4).position(|w| w == b"\r\n\r\n") {
                let block = unread[..rel].to_vec();
                self.pos += rel + 4;
                return Ok(block);
            }
            if unread.len() > MAX_HEADER_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP response header exceeds limit",
                ));
            }
            if self.fill_more()? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF before end of HTTP headers",
                ));
            }
        }
    }

    fn read_crlf_line(&mut self) -> io::Result<Vec<u8>> {
        const MAX_LINE_BYTES: usize = 64 * 1024;
        loop {
            let unread = &self.buf[self.pos..];
            if let Some(rel) = unread.windows(2).position(|w| w == b"\r\n") {
                let line = unread[..rel].to_vec();
                self.pos += rel + 2;
                return Ok(line);
            }
            if unread.len() > MAX_LINE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP chunk line exceeds limit",
                ));
            }
            if self.fill_more()? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF in chunked response",
                ));
            }
        }
    }

    fn read_exact_bytes(&mut self, len: usize) -> io::Result<Vec<u8>> {
        while self.buf.len() - self.pos < len {
            if self.fill_more()? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading HTTP response body",
                ));
            }
        }
        let out = self.buf[self.pos..self.pos + len].to_vec();
        self.pos += len;
        Ok(out)
    }

    fn read_to_eof(&mut self) -> io::Result<Vec<u8>> {
        loop {
            match self.fill_more() {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(err) => return Err(err),
            }
        }
        let out = self.buf[self.pos..].to_vec();
        self.pos = self.buf.len();
        Ok(out)
    }
}

fn read_http_response<R: Read>(
    reader: &mut R,
    request_method: &str,
) -> io::Result<(HttpResponse, Option<String>)> {
    let mut http = HttpBuffer::new(reader);
    let (status, headers) = loop {
        let block = http.read_header_block()?;
        let head_str = String::from_utf8_lossy(&block);
        let mut lines = head_str.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let mut status_parts = status_line.split_whitespace();
        let _proto = status_parts.next().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status line")
        })?;
        let status = status_parts
            .next()
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP status code")
            })?;

        let mut map: HashMap<String, String> = HashMap::new();
        for line in lines {
            if let Some((name, val)) = line.split_once(':') {
                let key = name.trim().to_ascii_lowercase();
                let trimmed_val = val.trim().to_owned();
                map.entry(key)
                    .and_modify(|existing| {
                        existing.push_str(", ");
                        existing.push_str(&trimmed_val);
                    })
                    .or_insert(trimmed_val);
            }
        }

        if (100..200).contains(&status) && status != 101 {
            continue;
        }
        break (status, map);
    };

    let body_bytes = if request_method.eq_ignore_ascii_case("HEAD")
        || (100..200).contains(&status)
        || status == 204
        || status == 304
    {
        Vec::new()
    } else if headers
        .get("transfer-encoding")
        .is_some_and(|te| {
            te.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
        })
    {
        let mut out = Vec::new();
        loop {
            let line_bytes = http.read_crlf_line()?;
            let line = String::from_utf8_lossy(&line_bytes);
            let size_hex = line.split(';').next().unwrap_or("").trim();
            let chunk_size = usize::from_str_radix(size_hex, 16).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP chunk size")
            })?;
            if chunk_size == 0 {
                loop {
                    let trailer = http.read_crlf_line()?;
                    if trailer.is_empty() {
                        break;
                    }
                }
                break;
            }
            let chunk = http.read_exact_bytes(chunk_size)?;
            out.extend_from_slice(&chunk);
            let crlf = http.read_exact_bytes(2)?;
            if crlf != b"\r\n" {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "missing CRLF after HTTP chunk",
                ));
            }
        }
        out
    } else if let Some(cl) = headers.get("content-length") {
        let len = cl
            .split(',')
            .next()
            .unwrap_or("")
            .trim()
            .parse::<usize>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length"))?;
        http.read_exact_bytes(len)?
    } else {
        http.read_to_eof()?
    };

    let location = headers.get("location").cloned();
    Ok((
        HttpResponse {
            status,
            body: String::from_utf8_lossy(&body_bytes).into_owned(),
        },
        location,
    ))
}

fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(char::from(b));
        } else {
            let _ = fmt::Write::write_fmt(&mut out, format_args!("%{b:02X}"));
        }
    }
    out
}

/// Concrete `GitHubApi` implementation using a `TokenSource` and `HttpTransport`.
pub struct GitHubClient {
    token: TokenSource,
    send: HttpTransport,
    base_url: String,
}

impl GitHubClient {
    pub fn new(token: TokenSource, send: HttpTransport) -> Self {
        Self {
            token,
            send,
            base_url: "https://api.github.com".to_owned(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        cancel: &CancelToken,
        body: Option<String>,
        required: bool,
    ) -> Result<serde_json::Value, ServiceError> {
        cancel.check().map_err(ServiceError::Aborted)?;
        let key = (self.token)(cancel)?;
        cancel.check().map_err(ServiceError::Aborted)?;

        if key.is_none() && required {
            return Err(ServiceError::Other(
                "there is no GitHub token: set GH_TOKEN, or sign in with `gh auth login`"
                    .to_owned(),
            ));
        }

        let mut headers = vec![
            ("Accept".to_owned(), "application/vnd.github+json".to_owned()),
            ("X-GitHub-Api-Version".to_owned(), "2022-11-28".to_owned()),
        ];
        if let Some(token) = key {
            headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
        }
        if body.is_some() {
            headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        }

        let request = HttpRequest {
            method: method.to_owned(),
            url: format!("{}{path}", self.base_url),
            headers,
            body,
        };
        let response = (self.send)(&request, cancel)?;
        if !response.is_ok() {
            return Err(ServiceError::Refusal(GitHubRefusal::new(
                response.status,
                &response.body,
            )));
        }
        Ok(serde_json::from_str(&response.body).unwrap_or(serde_json::Value::Null))
    }
}

impl PullRequestService for GitHubClient {
    fn create(
        &self,
        request: &CreateRequest,
        _step: BeginStep<'_>,
        cancel: &CancelToken,
    ) -> Result<String, ServiceError> {
        let payload = serde_json::json!({
            "head": request.head,
            "base": request.base,
            "title": request.title,
            "body": request.body,
        });
        let reply = self.call(
            "POST",
            &format!("/repos/{}/pulls", request.repository),
            cancel,
            Some(payload.to_string()),
            true,
        )?;
        let url = reply
            .as_object()
            .and_then(|obj| obj.get("html_url"))
            .and_then(serde_json::Value::as_str);
        match url {
            Some(u) => Ok(u.to_owned()),
            None => Err(ServiceError::Other(
                "GitHub did not say which pull request it created".to_owned(),
            )),
        }
    }

    fn merge(
        &self,
        request: &MergeRequest,
        _step: BeginStep<'_>,
        cancel: &CancelToken,
    ) -> Result<(), ServiceError> {
        let payload = serde_json::json!({
            "merge_method": request.method.as_str(),
            "sha": request.sha,
        });
        let _ = self.call(
            "PUT",
            &format!("/repos/{}/pulls/{}/merge", request.repository, request.number),
            cancel,
            Some(payload.to_string()),
            true,
        )?;
        Ok(())
    }
}

impl GitHubApi for GitHubClient {
    fn find(
        &self,
        target: &PullRequestTarget,
        cancel: &CancelToken,
    ) -> Result<Option<PullRequest>, ServiceError> {
        let head = encode_uri_component(&format!("{}:{}", target.owner, target.branch));
        let reply = self.call(
            "GET",
            &format!("/repos/{}/pulls?state=open&head={head}", target.repository),
            cancel,
            None,
            false,
        )?;
        let number = reply
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(serde_json::Value::as_object)
            .and_then(|obj| obj.get("number"))
            .and_then(serde_json::Value::as_u64);
        Ok(number.map(|n| PullRequest {
            number: n,
            url: pull_request_url(&target.repository, n),
        }))
    }

    fn default_branch(
        &self,
        repository: &str,
        cancel: &CancelToken,
    ) -> Result<String, ServiceError> {
        let reply = self.call(
            "GET",
            &format!("/repos/{repository}"),
            cancel,
            None,
            false,
        )?;
        let branch = reply
            .as_object()
            .and_then(|obj| obj.get("default_branch"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty());
        match branch {
            Some(b) => Ok(b.to_owned()),
            None => Err(ServiceError::Other(format!(
                "GitHub did not say which branch is {repository}'s default"
            ))),
        }
    }

    fn merge_method(
        &self,
        repository: &str,
        cancel: &CancelToken,
    ) -> Result<MergeMethod, ServiceError> {
        let mut parts = repository.split('/');
        let owner = parts.next().unwrap_or("");
        let repo_name = parts.next().unwrap_or("");
        let payload = serde_json::json!({
            "query": "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { viewerDefaultMergeMethod } }",
            "variables": { "owner": owner, "name": repo_name },
        });
        let reply = self.call("POST", "/graphql", cancel, Some(payload.to_string()), true)?;
        let method = reply
            .as_object()
            .and_then(|obj| obj.get("data"))
            .and_then(serde_json::Value::as_object)
            .and_then(|data| data.get("repository"))
            .and_then(serde_json::Value::as_object)
            .and_then(|repo| repo.get("viewerDefaultMergeMethod"))
            .and_then(serde_json::Value::as_str)
            .and_then(MergeMethod::from_graphql);

        match method {
            Some(m) => Ok(m),
            None => Err(ServiceError::Other(format!(
                "GitHub did not say how {repository} merges: {reply}"
            ))),
        }
    }
}

/// Construct a `GitHubClient` backed by the pure-Rust `rustls` HTTPS 1.1 client.
pub fn github_api(token: TokenSource) -> GitHubClient {
    GitHubClient::new(token, Arc::new(https_send))
}

/// Construct a `GitHubClient` with a custom HTTP transport.
pub fn github_api_with_transport(token: TokenSource, send: HttpTransport) -> GitHubClient {
    GitHubClient::new(token, send)
}

/// Resolve the GitHub bearer token from the process environment (`GH_TOKEN` or `GITHUB_TOKEN`)
/// or `gh auth token`.
pub fn github_token() -> io::Result<Option<String>> {
    let env = crate::gitenv::current_env_map();
    github_token_with(&env, "gh")
}

/// Resolve the GitHub bearer token from `env` (`GH_TOKEN` or `GITHUB_TOKEN`) or by running `gh`.
pub fn github_token_with(env: &HashMap<String, String>, gh: &str) -> io::Result<Option<String>> {
    if let Some(tok) = env.get("GH_TOKEN").filter(|s| !s.is_empty()) {
        return Ok(Some(tok.clone()));
    }
    if let Some(tok) = env.get("GITHUB_TOKEN").filter(|s| !s.is_empty()) {
        return Ok(Some(tok.clone()));
    }

    let mut cmd = Command::new(gh);
    cmd.args(["auth", "token"])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    if !gh.contains('/') {
        let default_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
        cmd.env("PATH", default_path);
    }
    cmd.envs(env);

    match cmd.output() {
        Ok(out) => {
            let token = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if out.status.success() && !token.is_empty() {
                Ok(Some(token))
            } else {
                Ok(None)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Acquire a shared `flock(2)` lock on `fd`, held until the open file description closes.
pub fn lock_file_shared(fd: RawFd) -> io::Result<()> {
    loop {
        let rc = unsafe { libc::flock(fd, libc::LOCK_SH) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Read the cached pull request list at `path` while holding a shared `flock(2)` lock,
/// returning `Ok(None)` when `path` does not exist.
pub fn read_pull_request_list(path: &Path) -> io::Result<Option<String>> {
    read_pull_request_list_with_lock(path, lock_file_shared)
}

/// Read the cached pull request list at `path` using `lock` to acquire a shared lock first.
pub fn read_pull_request_list_with_lock(
    path: &Path,
    lock: impl FnOnce(RawFd) -> io::Result<()>,
) -> io::Result<Option<String>> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    lock(file.as_raw_fd())?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    Ok(Some(contents))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    use crate::tasklog::{EndStep, StepKind, TaskText};

    fn noop_step(_text: TaskText, _kind: StepKind) -> EndStep {
        Box::new(|| {})
    }

    fn target_fixture() -> PullRequestTarget {
        PullRequestTarget {
            repository: "Octo/Repo".into(),
            remote: "upstream".into(),
            owner: "fork".into(),
            head: "fork:feature".into(),
            branch: "feature".into(),
        }
    }

    fn remotes_git<'a>(
        remotes: &'a [(&'a str, &'a str)],
        push_origin: Option<&'a str>,
    ) -> impl FnMut(&[&str]) -> Option<String> + 'a {
        move |args: &[&str]| {
            if args == ["remote", "get-url", "--push", "origin"] {
                return push_origin.map(|u| format!("{u}\n"));
            }
            if args.len() == 3 && args[0] == "remote" && args[1] == "get-url" {
                return remotes
                    .iter()
                    .find(|(name, _)| *name == args[2])
                    .map(|(_, url)| format!("{url}\n"));
            }
            None
        }
    }

    fn fake_transport(
        status: u16,
        body: &str,
    ) -> (HttpTransport, Arc<Mutex<Vec<HttpRequest>>>) {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec = Arc::clone(&recorded);
        let reply_body = body.to_owned();
        let transport: HttpTransport = Arc::new(move |req, _cancel| {
            rec.lock().unwrap().push(req.clone());
            Ok(HttpResponse {
                status,
                body: reply_body.clone(),
            })
        });
        (transport, recorded)
    }

    fn fixed_token(tok: Option<&str>) -> TokenSource {
        let owned = tok.map(str::to_owned);
        Arc::new(move |_cancel| Ok(owned.clone()))
    }

    #[test]
    fn pull_request_target_resolves_remotes_and_fork_heads() {
        let target = pull_request_target(
            remotes_git(
                &[
                    ("origin", "git@github.com:fork/repo.git"),
                    ("upstream", "https://github.com/Octo/Repo.git"),
                    ("github", "https://github.com/other/repo"),
                ],
                Some("git@github.com:fork/repo.git"),
            ),
            "feature",
        )
        .expect("target");
        assert_eq!(target, target_fixture());

        let fallback_gh = pull_request_target(
            remotes_git(
                &[
                    ("origin", "git@github.com:fork/repo.git"),
                    ("upstream", "https://example.test/repo.git"),
                    ("github", "https://github.com/octo/repo"),
                ],
                Some("git@github.com:fork/repo.git"),
            ),
            "feature",
        )
        .expect("github fallback");
        assert_eq!(fallback_gh.repository, "octo/repo");
        assert_eq!(fallback_gh.remote, "github");

        let same_case_insensitive = pull_request_target(
            remotes_git(
                &[("upstream", "https://github.com/octo/repo")],
                Some("git@github.com:Octo/Repo.git"),
            ),
            "feature",
        )
        .expect("same repo different case");
        assert_eq!(same_case_insensitive.head, "feature");

        let err = pull_request_target(
            remotes_git(&[], Some("https://example.test/repo.git")),
            "feature",
        )
        .unwrap_err();
        assert_eq!(err, "origin is not a GitHub repository");
    }

    #[test]
    fn pull_request_text_reads_oldest_unique_commit_in_real_repo() {
        let root = std::env::temp_dir().join(format!(
            "hixide-gh-text-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let canonical = fs::canonicalize(&root).unwrap();
        let global_cfg = canonical.join("gitconfig");
        fs::write(&global_cfg, "").unwrap();

        let run_git = |args: &[&str]| -> Option<String> {
            let out = Command::new("git")
                .args(args)
                .current_dir(&canonical)
                .env_clear()
                .env("PATH", std::env::var("PATH").unwrap_or_default())
                .env("HOME", &canonical)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", &global_cfg)
                .env("GIT_AUTHOR_NAME", "Author")
                .env("GIT_AUTHOR_EMAIL", "author@example.test")
                .env("GIT_COMMITTER_NAME", "Author")
                .env("GIT_COMMITTER_EMAIL", "author@example.test")
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        };

        let commit_file = |name: &str, msg: &str| {
            fs::write(canonical.join(name), format!("{name}\n")).unwrap();
            run_git(&["add", name]).unwrap();
            run_git(&["commit", "--quiet", "-m", msg]).unwrap();
        };

        run_git(&["init", "--quiet", "-b", "main"]).unwrap();
        commit_file("base.txt", "Base");
        commit_file("shared.txt", "Shared change");
        let shared = run_git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        run_git(&["reset", "--quiet", "--hard", "HEAD~1"]).unwrap();
        run_git(&["update-ref", "refs/remotes/upstream/main", &shared]).unwrap();
        run_git(&["switch", "--quiet", "-c", "feature"]).unwrap();
        commit_file("shared.txt", "Shared change, picked");
        commit_file(
            "first.txt",
            "Fix the frobnicator\n\nIt was broken.\n\nNow not.",
        );
        commit_file("second.txt", "Second");

        let text = pull_request_text(|a| run_git(a), &target_fixture(), "main").unwrap();
        assert_eq!(
            text,
            PullRequestText {
                title: "Fix the frobnicator".into(),
                body: "It was broken.\n\nNow not.".into(),
            }
        );
        assert!(
            pull_request_text(|a| run_git(a), &target_fixture(), "trunk")
                .unwrap_err()
                .contains("git cannot compare the branch with refs/remotes/upstream/trunk")
        );

        run_git(&["update-ref", "refs/remotes/upstream/main", "HEAD"]).unwrap();
        assert!(
            pull_request_text(|a| run_git(a), &target_fixture(), "main")
                .unwrap_err()
                .contains("the branch has no commits that refs/remotes/upstream/main does not have")
        );

        assert_eq!(
            pull_request_text(
                |args| (args.first() == Some(&"rev-list")).then(|| "abc123\n".to_owned()),
                &target_fixture(),
                "main"
            )
            .unwrap_err(),
            "git cannot read commit abc123"
        );

        let _ = fs::remove_dir_all(&canonical);
    }

    #[test]
    fn listed_pull_request_matches_unique_entry_case_insensitively() {
        let list = [
            "octo/repo\tother\t3",
            "else/repo\tfeature\t4",
            "octo/repo\tfeature\tfive",
            "octo/repo\tfeature\t07",
            "",
            "OCTO/repo\tfeature\t9803",
        ]
        .join("\n");
        assert_eq!(
            listed_pull_request(&list, &target_fixture()),
            Some(PullRequest {
                number: 9803,
                url: "https://github.com/Octo/Repo/pull/9803".into(),
            })
        );
        assert_eq!(listed_pull_request("", &target_fixture()), None);
        assert_eq!(
            listed_pull_request(
                "octo/repo\tfeature\t3\nocto/repo\tfeature\t4\n",
                &target_fixture()
            ),
            None
        );
    }

    #[test]
    fn github_refusal_formats_messages_reasons_and_retryability() {
        let r1 = GitHubRefusal::new(
            405,
            r#"{"message":"Merge already in progress","documentation_url":"https://docs.github.com","status":"405"}"#,
        );
        assert_eq!(r1.message(), "GitHub answered 405: Merge already in progress");
        assert!(!r1.retryable());

        let r2 = GitHubRefusal::new(
            422,
            r#"{"message":"Validation Failed.","errors":[{"message":"A pull request already exists."},{"code":"x"}]}"#,
        );
        assert_eq!(
            r2.message(),
            "GitHub answered 422: Validation Failed. A pull request already exists"
        );
        assert_eq!(
            r2.reason(),
            "Validation Failed.\nA pull request already exists."
        );
        assert!(!r2.retryable());

        let r3 = GitHubRefusal::new(502, "Bad gateway\n");
        assert_eq!(r3.message(), "GitHub answered 502: Bad gateway");
        assert!(r3.retryable());

        assert_eq!(GitHubRefusal::new(502, "{}").message(), "GitHub answered 502");
        assert_eq!(GitHubRefusal::new(502, "{}").reason(), "");
        assert_eq!(
            GitHubRefusal::new(422, r#"{"message":".","errors":[{"message":"Taken."}]}"#).message(),
            "GitHub answered 422: Taken"
        );
    }

    #[test]
    fn github_api_endpoints_auth_headers_and_refusals() {
        let cancel = CancelToken::new();

        let (send_find, reqs_find) = fake_transport(200, r#"[{"number":7},{"number":8}]"#);
        let found = github_api_with_transport(fixed_token(Some("t0k")), send_find)
            .find(&target_fixture(), &cancel)
            .unwrap();
        assert_eq!(
            found,
            Some(PullRequest {
                number: 7,
                url: "https://github.com/Octo/Repo/pull/7".into(),
            })
        );
        let r0 = &reqs_find.lock().unwrap()[0];
        assert_eq!(
            r0.url,
            "https://api.github.com/repos/Octo/Repo/pulls?state=open&head=fork%3Afeature"
        );
        assert!(
            r0.headers
                .contains(&("Authorization".into(), "Bearer t0k".into()))
        );

        let (send_anon, reqs_anon) = fake_transport(200, "[]");
        assert_eq!(
            github_api_with_transport(fixed_token(None), send_anon)
                .find(&target_fixture(), &cancel)
                .unwrap(),
            None
        );
        assert!(
            !reqs_anon.lock().unwrap()[0]
                .headers
                .iter()
                .any(|(k, _)| k == "Authorization")
        );

        let (send_def, _) = fake_transport(200, r#"{"default_branch":"trunk"}"#);
        assert_eq!(
            github_api_with_transport(fixed_token(None), send_def)
                .default_branch("octo/repo", &cancel)
                .unwrap(),
            "trunk"
        );

        for (gql, expected) in [
            ("SQUASH", MergeMethod::Squash),
            ("MERGE", MergeMethod::Merge),
            ("REBASE", MergeMethod::Rebase),
        ] {
            let body = format!(r#"{{"data":{{"repository":{{"viewerDefaultMergeMethod":"{gql}"}}}}}}"#);
            let (send_gql, _) = fake_transport(200, &body);
            assert_eq!(
                github_api_with_transport(fixed_token(Some("t0k")), send_gql)
                    .merge_method("octo/repo", &cancel)
                    .unwrap(),
                expected
            );
        }

        let (send_no_tok, reqs_no_tok) = fake_transport(200, "{}");
        let no_tok_err = github_api_with_transport(fixed_token(None), send_no_tok)
            .merge(
                &MergeRequest {
                    repository: "octo/repo".into(),
                    number: 12,
                    method: MergeMethod::Squash,
                    sha: "c0ffee".into(),
                },
                &noop_step,
                &cancel,
            )
            .unwrap_err();
        assert!(no_tok_err.message().contains("there is no GitHub token"));
        assert!(reqs_no_tok.lock().unwrap().is_empty());

        let (send_create, reqs_create) =
            fake_transport(201, r#"{"html_url":"https://github.com/octo/repo/pull/12"}"#);
        let created_url = github_api_with_transport(fixed_token(Some("t0k")), send_create)
            .create(
                &CreateRequest {
                    repository: "octo/repo".into(),
                    head: "fork:feature".into(),
                    base: "main".into(),
                    title: "Title".into(),
                    body: "Body".into(),
                },
                &noop_step,
                &cancel,
            )
            .unwrap();
        assert_eq!(created_url, "https://github.com/octo/repo/pull/12");
        assert_eq!(reqs_create.lock().unwrap()[0].method, "POST");

        // Non-JSON 200 succeeds for merge and fails for create.
        let (send_plain, _) = fake_transport(200, "Merged.");
        let plain_api = github_api_with_transport(fixed_token(Some("t0k")), send_plain);
        plain_api
            .merge(
                &MergeRequest {
                    repository: "octo/repo".into(),
                    number: 12,
                    method: MergeMethod::Merge,
                    sha: "c0ffee".into(),
                },
                &noop_step,
                &cancel,
            )
            .unwrap();
        assert_eq!(
            plain_api
                .create(
                    &CreateRequest {
                        repository: "octo/repo".into(),
                        head: "feature".into(),
                        base: "main".into(),
                        title: "Title".into(),
                        body: String::new(),
                    },
                    &noop_step,
                    &cancel,
                )
                .unwrap_err()
                .message(),
            "GitHub did not say which pull request it created"
        );

        // Cancelling while waiting for token aborts before invoking HTTP transport.
        let (send_unused, reqs_unused) = fake_transport(200, "[]");
        let token_cancel = CancelToken::new();
        let entered_tok = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let entered_tok_ref = Arc::clone(&entered_tok);
        let blocking_token: TokenSource = Arc::new(move |c| {
            let done = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            let done_cb = Arc::clone(&done);
            let _guard = c.on_cancel(move || {
                *done_cb.0.lock().unwrap() = true;
                done_cb.1.notify_all();
            });
            {
                *entered_tok_ref.0.lock().unwrap() = true;
                entered_tok_ref.1.notify_all();
            }
            let mut finished = done.0.lock().unwrap();
            while !*finished {
                finished = done.1.wait(finished).unwrap();
            }
            Err(ServiceError::Aborted(c.reason_or_default()))
        });
        let tok_cancel_worker = token_cancel.clone();
        let target_for_worker = target_fixture();
        let find_handle = std::thread::spawn(move || {
            github_api_with_transport(blocking_token, send_unused)
                .find(&target_for_worker, &tok_cancel_worker)
        });
        {
            let mut started = entered_tok.0.lock().unwrap();
            while !*started {
                started = entered_tok.1.wait(started).unwrap();
            }
        }
        token_cancel.cancel_with("stopped");
        assert_eq!(
            find_handle.join().unwrap(),
            Err(ServiceError::Aborted("stopped".into()))
        );
        assert!(reqs_unused.lock().unwrap().is_empty());
    }

    #[test]
    fn https_send_executes_real_tls_http11_content_length_and_chunked_responses() {
        let (cert_der, key_der) = generate_localhost_p256_cert();

        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(cert_der.clone())).unwrap();
        let roots = Arc::new(roots);

        let server_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(ring_crypto_provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(cert_der)],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
                )
                .unwrap(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let srv = std::thread::spawn(move || {
            // Request 1: Content-Length JSON response.
            let (tcp1, _) = listener.accept().unwrap();
            let conn1 = rustls::ServerConnection::new(Arc::clone(&server_cfg)).unwrap();
            let mut tls1 = rustls::StreamOwned::new(conn1, tcp1);
            let mut buf = [0u8; 1024];
            let n = tls1.read(&mut buf).unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]);
            assert!(req_text.contains("User-Agent: hixide\r\n"));
            let body1 = r#"{"default_branch":"main"}"#;
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body1}",
                body1.len()
            );
            tls1.write_all(resp1.as_bytes()).unwrap();
            tls1.flush().unwrap();
            tls1.conn.send_close_notify();
            let _ = tls1.flush();

            // Request 2: Chunked Transfer-Encoding response after 100 Continue.
            let (tcp2, _) = listener.accept().unwrap();
            let conn2 = rustls::ServerConnection::new(server_cfg).unwrap();
            let mut tls2 = rustls::StreamOwned::new(conn2, tcp2);
            let _ = tls2.read(&mut buf).unwrap();
            let chunked = concat!(
                "HTTP/1.1 100 Continue\r\n\r\n",
                "HTTP/1.1 201 Created\r\nTransfer-Encoding: chunked\r\n\r\n",
                "10\r\n{\"html_url\":\"htt\r\n",
                "1f\r\nps://github.com/octo/repo/pull/\r\n",
                "4\r\n12\"}\r\n",
                "0\r\n\r\n"
            );
            tls2.write_all(chunked.as_bytes()).unwrap();
            tls2.flush().unwrap();
            tls2.conn.send_close_notify();
            let _ = tls2.flush();
        });

        let roots_for_client = Arc::clone(&roots);
        let transport: HttpTransport =
            Arc::new(move |req, cancel| https_send_with_roots(req, Arc::clone(&roots_for_client), cancel));
        let client = GitHubClient::new(fixed_token(Some("t0k")), transport)
            .with_base_url(format!("https://127.0.0.1:{port}"));

        let cancel = CancelToken::new();
        assert_eq!(client.default_branch("octo/repo", &cancel).unwrap(), "main");
        let created = client
            .create(
                &CreateRequest {
                    repository: "octo/repo".into(),
                    head: "feature".into(),
                    base: "main".into(),
                    title: "Title".into(),
                    body: "Body".into(),
                },
                &noop_step,
                &cancel,
            )
            .unwrap();
        assert_eq!(created, "https://github.com/octo/repo/pull/12");

        srv.join().unwrap();
    }

    fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let len = content.len();
        if len < 128 {
            out.push(len as u8);
        } else if len < 256 {
            out.extend_from_slice(&[0x81, len as u8]);
        } else {
            out.extend_from_slice(&[0x82, (len >> 8) as u8, (len & 0xff) as u8]);
        }
        out.extend_from_slice(content);
        out
    }

    pub(crate) fn generate_localhost_p256_cert() -> (Vec<u8>, Vec<u8>) {
        use ring::rand::SystemRandom;
        use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};

        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();

        // AlgorithmIdentifier for ecdsa-with-SHA256 (1.2.840.10045.4.3.2)
        let sig_alg = der_tlv(0x30, &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]);
        let version = der_tlv(0xa0, &[0x02, 0x01, 0x02]);
        let serial = der_tlv(0x02, &[0x01]);
        // Name: RDN CN=localhost (2.5.4.3)
        let atv = der_tlv(
            0x30,
            &[
                0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x09, b'l', b'o', b'c', b'a', b'l', b'h', b'o',
                b's', b't',
            ],
        );
        let name = der_tlv(0x30, &der_tlv(0x31, &atv));
        let mut validity_body = der_tlv(0x17, b"240101000000Z");
        validity_body.extend_from_slice(&der_tlv(0x17, b"491231235959Z"));
        let validity = der_tlv(0x30, &validity_body);

        // SubjectPublicKeyInfo: id-ecPublicKey (1.2.840.10045.2.1) + secp256r1 (1.2.840.10045.3.1.7)
        let spki_alg = der_tlv(
            0x30,
            &[
                0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86,
                0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
            ],
        );
        let mut pub_bits = vec![0x00];
        pub_bits.extend_from_slice(kp.public_key().as_ref());
        let mut spki_body = spki_alg;
        spki_body.extend_from_slice(&der_tlv(0x03, &pub_bits));
        let spki = der_tlv(0x30, &spki_body);

        // Extension subjectAltName (2.5.29.17): DNS:localhost, IP:127.0.0.1
        let mut san_names = der_tlv(0x82, b"localhost");
        san_names.extend_from_slice(&der_tlv(0x87, &[127, 0, 0, 1]));
        let san_value = der_tlv(0x30, &san_names);
        let mut san_ext_body = vec![0x06, 0x03, 0x55, 0x1d, 0x11];
        san_ext_body.extend_from_slice(&der_tlv(0x04, &san_value));
        let extensions = der_tlv(0xa3, &der_tlv(0x30, &der_tlv(0x30, &san_ext_body)));

        let mut tbs_body = Vec::new();
        for part in [version, serial, sig_alg.clone(), name.clone(), validity, name, spki, extensions] {
            tbs_body.extend_from_slice(&part);
        }
        let tbs = der_tlv(0x30, &tbs_body);
        let sig = kp.sign(&rng, &tbs).unwrap();
        let mut sig_bits = vec![0x00];
        sig_bits.extend_from_slice(sig.as_ref());

        let mut cert_body = tbs;
        cert_body.extend_from_slice(&sig_alg);
        cert_body.extend_from_slice(&der_tlv(0x03, &sig_bits));
        (der_tlv(0x30, &cert_body), pkcs8.as_ref().to_vec())
    }

    #[test]
    fn http11_response_parser_decodes_content_length_chunked_100_continue_and_eof() {
        let raw_cl = b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n{\"merged\":true}extra";
        let (resp_cl, loc_cl) = read_http_response(&mut &raw_cl[..], "PUT").unwrap();
        assert_eq!(resp_cl.status, 200);
        assert_eq!(resp_cl.body, r#"{"merged":true}"#);
        assert_eq!(loc_cl, None);

        let raw_chunked = concat!(
            "HTTP/1.1 100 Continue\r\n\r\n",
            "HTTP/1.1 201 Created\r\nLocation: https://api.github.com/repositories/1/pulls/2\r\nTransfer-Encoding: chunked\r\n\r\n",
            "7;ext=1\r\n{\"id\":1\r\n",
            "1\r\n}\r\n",
            "0\r\nX-Trailer: done\r\n\r\n"
        );
        let (resp_ch, loc_ch) = read_http_response(&mut raw_chunked.as_bytes(), "POST").unwrap();
        assert_eq!(resp_ch.status, 201);
        assert_eq!(resp_ch.body, r#"{"id":1}"#);
        assert_eq!(
            loc_ch.as_deref(),
            Some("https://api.github.com/repositories/1/pulls/2")
        );

        let raw_eof = b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\nBad gateway\n";
        let (resp_eof, _) = read_http_response(&mut &raw_eof[..], "GET").unwrap();
        assert_eq!(resp_eof.status, 502);
        assert_eq!(resp_eof.body, "Bad gateway\n");

        let base = parse_https_url("https://api.github.com/repos/old/name/pulls").unwrap();
        assert_eq!(
            resolve_redirect_url(&base, "/repositories/99/pulls").unwrap(),
            ("https://api.github.com/repositories/99/pulls".to_owned(), true)
        );
        assert_eq!(
            resolve_redirect_url(&base, "https://uploads.github.com/items").unwrap(),
            ("https://uploads.github.com/items".to_owned(), false)
        );
        assert!(resolve_redirect_url(&base, "http://api.github.com/insecure").is_err());
        assert!(resolve_redirect_url(&base, "//other.host/path").is_err());
        assert!(resolve_redirect_url(&base, "//").is_err());
    }

    #[test]
    fn https_send_with_roots_follows_303_and_307_redirects_rejects_protocol_relative_and_caps_hops()
    {
        fn read_full_http_request(
            tls: &mut rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>,
        ) -> String {
            let mut raw = Vec::new();
            let mut chunk = [0u8; 1024];
            let header_end = loop {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                let n = tls.read(&mut chunk).unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP request headers");
                raw.extend_from_slice(&chunk[..n]);
            };
            let head_str = String::from_utf8_lossy(&raw[..header_end]);
            let content_len = head_str
                .split("\r\n")
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while raw.len() < header_end + content_len {
                let n = tls.read(&mut chunk).unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP request body");
                raw.extend_from_slice(&chunk[..n]);
            }
            String::from_utf8_lossy(&raw[..header_end + content_len]).into_owned()
        }

        fn send_http_reply(
            tls: &mut rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>,
            reply: &str,
        ) {
            tls.write_all(reply.as_bytes()).unwrap();
            tls.flush().unwrap();
            tls.conn.send_close_notify();
            let _ = tls.flush();
        }

        let (cert_der, key_der) = generate_localhost_p256_cert();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(cert_der.clone())).unwrap();
        let roots = Arc::new(roots);

        let server_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(ring_crypto_provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(cert_der)],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
                )
                .unwrap(),
        );

        let listener1 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port1 = listener1.local_addr().unwrap().port();
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = listener2.local_addr().unwrap().port();

        let cfg_srv1 = Arc::clone(&server_cfg);
        let srv1 = std::thread::spawn(move || {
            // A 303 See Other response rewrites POST to GET and drops the body and Content-Type header.
            let (tcp, _) = listener1.accept().unwrap();
            let mut tls = rustls::StreamOwned::new(
                rustls::ServerConnection::new(Arc::clone(&cfg_srv1)).unwrap(),
                tcp,
            );
            let req1 = read_full_http_request(&mut tls);
            assert!(req1.starts_with("POST /create HTTP/1.1\r\n"));
            assert!(req1.contains("Authorization: Bearer secret\r\n"));
            assert!(req1.contains("Content-Type: application/json\r\n"));
            assert!(req1.ends_with("{\"x\":1}"));
            send_http_reply(
                &mut tls,
                "HTTP/1.1 303 See Other\r\nLocation: /created\r\nContent-Length: 0\r\n\r\n",
            );

            // The follow-up GET on the same origin keeps Authorization.
            let (tcp, _) = listener1.accept().unwrap();
            let mut tls = rustls::StreamOwned::new(
                rustls::ServerConnection::new(Arc::clone(&cfg_srv1)).unwrap(),
                tcp,
            );
            let req2 = read_full_http_request(&mut tls);
            assert!(req2.starts_with("GET /created HTTP/1.1\r\n"));
            assert!(req2.contains("Authorization: Bearer secret\r\n"));
            assert!(!req2.to_ascii_lowercase().contains("content-type:"));
            assert!(req2.ends_with("\r\n\r\n"));
            send_http_reply(
                &mut tls,
                "HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\ndone-303",
            );

            // A 307 Temporary Redirect to another origin keeps the POST method and body.
            let (tcp, _) = listener1.accept().unwrap();
            let mut tls = rustls::StreamOwned::new(
                rustls::ServerConnection::new(Arc::clone(&cfg_srv1)).unwrap(),
                tcp,
            );
            let req3 = read_full_http_request(&mut tls);
            assert!(req3.starts_with("POST /preserve HTTP/1.1\r\n"));
            let redir_307 = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://127.0.0.1:{port2}/target\r\nContent-Length: 0\r\n\r\n"
            );
            send_http_reply(&mut tls, &redir_307);

            // A protocol-relative redirect target fails.
            let (tcp, _) = listener1.accept().unwrap();
            let mut tls = rustls::StreamOwned::new(
                rustls::ServerConnection::new(Arc::clone(&cfg_srv1)).unwrap(),
                tcp,
            );
            let _ = read_full_http_request(&mut tls);
            send_http_reply(
                &mut tls,
                "HTTP/1.1 302 Found\r\nLocation: //other.host/path\r\nContent-Length: 0\r\n\r\n",
            );

            // Six consecutive redirects exceed the five-redirect limit and fail.
            for hop in 0..=5 {
                let (tcp, _) = listener1.accept().unwrap();
                let mut tls = rustls::StreamOwned::new(
                    rustls::ServerConnection::new(Arc::clone(&cfg_srv1)).unwrap(),
                    tcp,
                );
                let _ = read_full_http_request(&mut tls);
                let loop_reply = format!(
                    "HTTP/1.1 302 Found\r\nLocation: /loop/{}\r\nContent-Length: 0\r\n\r\n",
                    hop + 1
                );
                send_http_reply(&mut tls, &loop_reply);
            }
        });

        let srv2 = std::thread::spawn(move || {
            let (tcp, _) = listener2.accept().unwrap();
            let mut tls =
                rustls::StreamOwned::new(rustls::ServerConnection::new(server_cfg).unwrap(), tcp);
            let req = read_full_http_request(&mut tls);
            assert!(req.starts_with("POST /target HTTP/1.1\r\n"));
            assert!(req.contains("Content-Type: application/json\r\n"));
            assert!(!req.to_ascii_lowercase().contains("authorization:"));
            assert!(req.ends_with("{\"keep\":true}"));
            send_http_reply(
                &mut tls,
                "HTTP/1.1 201 Created\r\nContent-Length: 8\r\n\r\ndone-307",
            );
        });

        let cancel = CancelToken::new();

        let resp_303 = https_send_with_roots(
            &HttpRequest {
                method: "POST".to_owned(),
                url: format!("https://127.0.0.1:{port1}/create"),
                headers: vec![
                    ("Authorization".to_owned(), "Bearer secret".to_owned()),
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                ],
                body: Some("{\"x\":1}".to_owned()),
            },
            Arc::clone(&roots),
            &cancel,
        )
        .unwrap();
        assert_eq!(resp_303.status, 200);
        assert_eq!(resp_303.body, "done-303");

        let resp_307 = https_send_with_roots(
            &HttpRequest {
                method: "POST".to_owned(),
                url: format!("https://127.0.0.1:{port1}/preserve"),
                headers: vec![
                    ("Authorization".to_owned(), "Bearer secret".to_owned()),
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                ],
                body: Some("{\"keep\":true}".to_owned()),
            },
            Arc::clone(&roots),
            &cancel,
        )
        .unwrap();
        assert_eq!(resp_307.status, 201);
        assert_eq!(resp_307.body, "done-307");

        let proto_rel_err = https_send_with_roots(
            &HttpRequest {
                method: "GET".to_owned(),
                url: format!("https://127.0.0.1:{port1}/proto-rel"),
                headers: Vec::new(),
                body: None,
            },
            Arc::clone(&roots),
            &cancel,
        )
        .unwrap_err();
        assert!(
            proto_rel_err
                .message()
                .contains("Unsupported redirect Location header: //other.host/path"),
            "unexpected error: {proto_rel_err}"
        );

        let max_redir_err = https_send_with_roots(
            &HttpRequest {
                method: "GET".to_owned(),
                url: format!("https://127.0.0.1:{port1}/loop/0"),
                headers: Vec::new(),
                body: None,
            },
            roots,
            &cancel,
        )
        .unwrap_err();
        assert_eq!(
            max_redir_err,
            ServiceError::Other("Too many HTTP redirects from GitHub.".to_owned())
        );

        srv1.join().unwrap();
        srv2.join().unwrap();
    }

    #[test]
    fn github_token_reads_env_and_gh_cli_and_propagates_permission_errors() {
        let mut env = HashMap::new();
        env.insert("GH_TOKEN".into(), "a".into());
        env.insert("GITHUB_TOKEN".into(), "b".into());
        assert_eq!(
            github_token_with(&env, "/nonexistent/gh").unwrap(),
            Some("a".into())
        );

        env.remove("GH_TOKEN");
        assert_eq!(
            github_token_with(&env, "/nonexistent/gh").unwrap(),
            Some("b".into())
        );

        let root: PathBuf = std::env::temp_dir().join(format!(
            "hixide-gh-tok-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let make_script = |name: &str, body: &str, mode: u32| -> String {
            let p = root.join(name);
            fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
            p.to_string_lossy().into_owned()
        };

        let empty_env = HashMap::new();
        let ok_gh = make_script("gh", r#"test "$*" = "auth token" && echo t0k"#, 0o755);
        assert_eq!(
            github_token_with(&empty_env, &ok_gh).unwrap(),
            Some("t0k".into())
        );

        let silent_gh = make_script("silent", "exit 0", 0o755);
        assert_eq!(github_token_with(&empty_env, &silent_gh).unwrap(), None);

        let fail_gh = make_script("fails", "echo t0k; exit 1", 0o755);
        assert_eq!(github_token_with(&empty_env, &fail_gh).unwrap(), None);

        assert_eq!(
            github_token_with(&empty_env, &root.join("missing").to_string_lossy()).unwrap(),
            None
        );

        let noexec_gh = make_script("noexec", "echo t0k", 0o644);
        assert_eq!(
            github_token_with(&empty_env, &noexec_gh)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn read_pull_request_list_waits_for_exclusive_flock_writer() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = loop {
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = std::env::temp_dir().join(format!(
                "hixide-pr-list-{}-{n}",
                std::process::id()
            ));
            if fs::create_dir(&candidate).is_ok() {
                break candidate;
            }
        };

        let path = root.join("github-prs.tsv");
        assert_eq!(read_pull_request_list(&path).unwrap(), None);

        fs::write(&path, "stale\n").unwrap();
        let writer_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let rc = unsafe { libc::flock(writer_file.as_raw_fd(), libc::LOCK_EX) };
        assert_eq!(rc, 0);

        let entered = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let entered_clone = Arc::clone(&entered);
        let writer_holding = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let writer_holding_clone = Arc::clone(&writer_holding);
        let path_clone = path.clone();

        let reader_thread = std::thread::spawn(move || {
            let text = read_pull_request_list_with_lock(&path_clone, |fd| {
                {
                    let mut flag = entered_clone.0.lock().unwrap();
                    *flag = true;
                    entered_clone.1.notify_all();
                }
                lock_file_shared(fd)
            })
            .unwrap();
            let resolved_while_locked =
                writer_holding_clone.load(std::sync::atomic::Ordering::Acquire);
            (text, resolved_while_locked)
        });

        {
            let mut flag = entered.0.lock().unwrap();
            while !*flag {
                flag = entered.1.wait(flag).unwrap();
            }
        }

        // Rewrite file while holding LOCK_EX, then release.
        writer_file.set_len(0).unwrap();
        (&writer_file)
            .write_all(b"octo/repo\tmain\t99\n")
            .unwrap();
        writer_file.sync_all().unwrap();
        writer_holding.store(false, std::sync::atomic::Ordering::Release);
        drop(writer_file);

        let (read_text, resolved_while_locked) = reader_thread.join().unwrap();
        assert!(!resolved_while_locked);
        assert_eq!(read_text.as_deref(), Some("octo/repo\tmain\t99\n"));

        // Non-directory parent returns an error (not Ok(None)).
        let regular_file = root.join("cache");
        fs::write(&regular_file, "").unwrap();
        assert!(read_pull_request_list(&regular_file.join("github-prs.tsv")).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
