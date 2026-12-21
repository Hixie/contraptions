use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use regex::Regex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};

use crate::github::{
    CreateRequest, GitHubRefusal, MergeRequest, PullRequestService, ServiceError, pull_request_url,
};
use crate::github_relay::{CancelToken, FrameReader, connect_tcp_stream, parse_host_port};
use crate::tasklog::{BeginStep, StepKind, TaskPart, TaskText, say, words};

const RELYING_PARTY: &str = "touch-gate";
const MESSAGE_LIMIT: usize = 1 << 20;
const CREATE_PULL_REQUEST: u32 = 1;
const MERGE_PULL_REQUEST: u32 = 2;

const CERT_MISMATCH_MESSAGE: &str = "the touch-gate server's certificate is not the expected one";

/// Outcome of running a `libfido2` command-line tool (`fido2-token` or `fido2-assert`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Subprocess runner signature for `libfido2` tools.
pub type ToolRunner =
    Arc<dyn Fn(&str, &[&str], &str, &CancelToken) -> Result<ToolResult, ServiceError> + Send + Sync>;

/// Bidirectional framed TLS connection to a `touch-gate` server.
pub trait TouchGateConnection: Send {
    fn write(&mut self, bytes: &[u8]) -> Result<(), ServiceError>;
    fn read(&mut self, length: usize) -> Result<Vec<u8>, ServiceError>;
    fn ended(&mut self) -> Result<bool, ServiceError>;
    fn close(&mut self);
}

/// Connector function opening a pinned TLS 1.3 connection to `host:port`.
pub type ConnectFn = Arc<
    dyn Fn(&str, u16, &[u8], &CancelToken) -> Result<Box<dyn TouchGateConnection>, ServiceError>
        + Send
        + Sync,
>;

/// Configuration directory and external I/O hooks for a `touch-gate` client.
#[derive(Clone)]
pub struct TouchGateIo {
    pub directory: PathBuf,
    pub tool: ToolRunner,
    pub connect: ConnectFn,
}

impl TouchGateIo {
    pub fn for_home(home: &Path) -> Self {
        Self {
            directory: home.join(".config").join("touch-gate"),
            tool: Arc::new(run_tool),
            connect: Arc::new(connect_pinned),
        }
    }

    pub fn from_env() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        Self::for_home(&home)
    }
}

/// Typed field in a `touch-gate` binary request payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestField {
    Str(String),
    U64(u64),
}

impl From<&str> for RequestField {
    fn from(value: &str) -> Self {
        Self::Str(value.to_owned())
    }
}

impl From<String> for RequestField {
    fn from(value: String) -> Self {
        Self::Str(value)
    }
}

impl From<u64> for RequestField {
    fn from(value: u64) -> Self {
        Self::U64(value)
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn encode_string(value: &str, out: &mut Vec<u8>) -> Result<(), String> {
    if value.contains('\0') {
        return Err(format!("touch-gate cannot send {value:?}"));
    }
    out.extend_from_slice(value.as_bytes());
    out.push(0);
    Ok(())
}

/// Encode a `touch-gate` binary request of `request_type` signed by `key` with `fields`.
pub fn encode_request(
    request_type: u32,
    key: &str,
    fields: &[RequestField],
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    out.extend_from_slice(&request_type.to_le_bytes());
    encode_string(key, &mut out)?;
    for field in fields {
        match field {
            RequestField::Str(s) => encode_string(s, &mut out)?,
            RequestField::U64(n) => out.extend_from_slice(&n.to_le_bytes()),
        }
    }
    Ok(out)
}

/// Compute the SHA-256 digest of `bytes` using `ring::digest::SHA256`.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Compute the FIDO2 client data hash for `challenge`, `certificate_hash`, and `request`.
pub fn client_data_hash(
    challenge: &[u8],
    certificate_hash: &[u8],
    request: &[u8],
) -> [u8; 32] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(challenge);
    ctx.update(certificate_hash);
    ctx.update(request);
    let digest = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Minimal RFC 4648 standard base64 encoder used exclusively for `fido2-assert` stdin lines.
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };

        out.push(char::from(ALPHABET[usize::from(b0 >> 2)]));
        out.push(char::from(
            ALPHABET[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
        ));
        if chunk.len() > 1 {
            out.push(char::from(
                ALPHABET[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))],
            ));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(ALPHABET[usize::from(b2 & 0x3f)]));
        } else {
            out.push('=');
        }
    }
    out
}

/// Minimal RFC 4648 standard base64 decoder used exclusively for `fido2-assert` stdout lines.
fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let trimmed = text.trim_end_matches('\r');
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = trimmed.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err("a libfido2 tool printed something that is not base64".to_owned());
    }
    let decode_char = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let num_chunks = bytes.len() / 4;
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = idx + 1 == num_chunks;
        let Some(v0) = decode_char(chunk[0]) else {
            return Err("a libfido2 tool printed something that is not base64".to_owned());
        };
        let Some(v1) = decode_char(chunk[1]) else {
            return Err("a libfido2 tool printed something that is not base64".to_owned());
        };
        out.push((v0 << 2) | (v1 >> 4));

        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last && (v1 & 0x0f) == 0 => {}
            (c2, b'=') if is_last && c2 != b'=' => {
                let Some(v2) = decode_char(c2) else {
                    return Err("a libfido2 tool printed something that is not base64".to_owned());
                };
                if (v2 & 0x03) != 0 {
                    return Err("a libfido2 tool printed something that is not base64".to_owned());
                }
                out.push((v1 << 4) | (v2 >> 2));
            }
            (c2, c3) if c2 != b'=' && c3 != b'=' => {
                let Some(v2) = decode_char(c2) else {
                    return Err("a libfido2 tool printed something that is not base64".to_owned());
                };
                let Some(v3) = decode_char(c3) else {
                    return Err("a libfido2 tool printed something that is not base64".to_owned());
                };
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
            }
            _ => return Err("a libfido2 tool printed something that is not base64".to_owned()),
        }
    }
    Ok(out)
}

fn cbor_byte_string(data: &[u8]) -> Result<Vec<u8>, String> {
    let Some(&head) = data.first() else {
        return Err("the authenticator data is not a CBOR byte string".to_owned());
    };
    let (length, start) = match head {
        0x40..=0x57 => (usize::from(head - 0x40), 1usize),
        0x58 if data.len() >= 2 => (usize::from(data[1]), 2usize),
        0x59 if data.len() >= 3 => (
            (usize::from(data[1]) << 8) | usize::from(data[2]),
            3usize,
        ),
        _ => return Err("the authenticator data is not a CBOR byte string".to_owned()),
    };
    if data.len() - start != length {
        return Err("the authenticator data is not a CBOR byte string".to_owned());
    }
    Ok(data[start..].to_vec())
}

fn fido_error_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"FIDO_ERR_[A-Z_]+").expect("fido error regex"))
}

fn fido_error_meaning(code: &str) -> Option<&'static str> {
    match code {
        "FIDO_ERR_RX" => Some(
            "the security key stopped answering. It may have stopped waiting for a touch, been unplugged, or been in use by another program",
        ),
        "FIDO_ERR_TX" => Some(
            "the security key could not be reached. It may have been unplugged, or been in use by another program",
        ),
        "FIDO_ERR_USER_ACTION_TIMEOUT" | "FIDO_ERR_ACTION_TIMEOUT" => {
            Some("the security key was not touched in time")
        }
        "FIDO_ERR_OPERATION_DENIED" => Some("the security key refused the request"),
        "FIDO_ERR_KEEPALIVE_CANCEL" => Some("the request was cancelled on the security key"),
        "FIDO_ERR_NO_CREDENTIALS" => {
            Some("the security key does not hold the credential registered with touch-gate")
        }
        _ => None,
    }
}

/// Format a human-readable explanation of a failing `libfido2` tool invocation from its `stderr`.
pub fn describe_fido_failure(program: &str, stderr: &str) -> String {
    let printed = stderr.trim();
    let last_code = fido_error_regex()
        .find_iter(printed)
        .last()
        .map(|m| m.as_str());
    match last_code.and_then(|code| fido_error_meaning(code).map(|meaning| (code, meaning))) {
        Some((code, meaning)) => format!("{meaning} ({program}: {code})"),
        None => format!("{program} failed: {printed}"),
    }
}

struct Config {
    host: String,
    port: u16,
    certificate: Vec<u8>,
    secret: Vec<u8>,
    keys: Vec<(String, Vec<u8>)>,
}

fn read_config(directory: &Path) -> Result<Config, ServiceError> {
    let read_file = |rel: &Path| -> Result<Vec<u8>, ServiceError> {
        let full = directory.join(rel);
        fs::read(&full)
            .map_err(|err| ServiceError::Other(format!("cannot read {}: {err}", full.display())))
    };

    let raw_server_bytes = read_file(Path::new("server"))?;
    let raw_server = String::from_utf8_lossy(&raw_server_bytes).trim().to_owned();
    let hp = parse_host_port(&raw_server)
        .map_err(|_| ServiceError::Other("the touch-gate server address is not host:port".into()))?;

    let secret = read_file(Path::new("secret"))?;
    if secret.len() != 32 {
        return Err(ServiceError::Other(
            "the touch-gate secret is not 32 bytes long".into(),
        ));
    }

    let keys_dir = directory.join("keys");
    let mut file_names: Vec<String> = match fs::read_dir(&keys_dir) {
        Ok(entries) => {
            let mut names = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|e| ServiceError::Other(e.to_string()))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with('.') {
                    names.push(name);
                }
            }
            names.sort();
            names
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(ServiceError::Other(err.to_string())),
    };

    let mut keys = Vec::with_capacity(file_names.len());
    for file in file_names.drain(..) {
        let key_name = file.strip_suffix(".credential");
        let Some(name) = key_name.filter(|n| valid_name(n)) else {
            return Err(ServiceError::Other(format!(
                "{} is not named NAME.credential",
                keys_dir.join(&file).display()
            )));
        };
        let cred = read_file(&Path::new("keys").join(&file))?;
        keys.push((name.to_owned(), cred));
    }

    let certificate = read_file(Path::new("server.der"))?;

    Ok(Config {
        host: hp.host,
        port: hp.port,
        certificate,
        secret,
        keys,
    })
}

struct SelectedKey {
    name: String,
    device: String,
    credential: Vec<u8>,
}

fn assert_stdin(hash: &[u8], credential: &[u8]) -> String {
    format!(
        "{}\n{RELYING_PARTY}\n{}\n",
        base64_encode(hash),
        base64_encode(credential)
    )
}

fn find_security_key(
    tool: &ToolRunner,
    keys: &[(String, Vec<u8>)],
    cancel: &CancelToken,
) -> Result<SelectedKey, ServiceError> {
    if keys.is_empty() {
        return Err(ServiceError::Other(
            "no security key is registered with touch-gate".into(),
        ));
    }
    cancel.check().map_err(ServiceError::Aborted)?;
    let listed = tool("fido2-token", &["-L"], "", cancel)?;
    cancel.check().map_err(ServiceError::Aborted)?;
    if !listed.success {
        return Err(ServiceError::Other(describe_fido_failure(
            "fido2-token",
            &listed.stderr,
        )));
    }

    let devices: Vec<&str> = listed
        .stdout
        .split('\n')
        .filter_map(|line| line.split_once(": ").map(|(dev, _)| dev))
        .collect();

    let zero_hash = [0u8; 32];
    let mut first_failure: Option<ServiceError> = None;

    for device in devices {
        let mut device_failed = false;
        for (name, credential) in keys {
            cancel.check().map_err(ServiceError::Aborted)?;
            let result = tool(
                "fido2-assert",
                &["-G", "-t", "up=false", device],
                &assert_stdin(&zero_hash, credential),
                cancel,
            )?;
            cancel.check().map_err(ServiceError::Aborted)?;

            let stderr = result.stderr.trim();
            if result.success || stderr.ends_with("FIDO_ERR_USER_PRESENCE_REQUIRED") {
                return Ok(SelectedKey {
                    name: name.clone(),
                    device: device.to_owned(),
                    credential: credential.clone(),
                });
            }
            if stderr.ends_with("FIDO_ERR_NO_CREDENTIALS") {
                continue;
            }
            first_failure.get_or_insert_with(|| {
                ServiceError::Other(format!(
                    "cannot ask the security key {device}: {}",
                    describe_fido_failure("fido2-assert", stderr)
                ))
            });
            device_failed = true;
            break;
        }
        if device_failed {
            continue;
        }
    }

    if let Some(err) = first_failure {
        return Err(err);
    }
    Err(ServiceError::Other(
        "no connected security key holds a credential registered with touch-gate".into(),
    ))
}

fn sign_challenge(
    tool: &ToolRunner,
    device: &str,
    hash: &[u8],
    credential: &[u8],
    cancel: &CancelToken,
) -> Result<Vec<u8>, ServiceError> {
    cancel.check().map_err(ServiceError::Aborted)?;
    let result = tool(
        "fido2-assert",
        &["-G", "-p", device],
        &assert_stdin(hash, credential),
        cancel,
    )?;
    if !result.success {
        if cancel.is_cancelled() && result.stderr.trim().is_empty() {
            return Err(ServiceError::Aborted(cancel.reason_or_default()));
        }
        return Err(ServiceError::Other(describe_fido_failure(
            "fido2-assert",
            &result.stderr,
        )));
    }

    let lines: Vec<&str> = result.stdout.split('\n').collect();
    let raw_auth = base64_decode(lines.get(2).copied().unwrap_or(""))
        .map_err(ServiceError::Other)?;
    let auth_data = cbor_byte_string(&raw_auth).map_err(ServiceError::Other)?;
    let signature = base64_decode(lines.get(3).copied().unwrap_or(""))
        .map_err(ServiceError::Other)?;

    let mut out = Vec::with_capacity(8 + auth_data.len() + signature.len());
    out.extend_from_slice(&(auth_data.len() as u32).to_le_bytes());
    out.extend_from_slice(&auth_data);
    out.extend_from_slice(&(signature.len() as u32).to_le_bytes());
    out.extend_from_slice(&signature);
    Ok(out)
}

fn parse_server_refusal(message: &str) -> ServiceError {
    if let Some(rest) = message.strip_prefix("GitHub replied with status ")
        && rest.len() >= 5
        && rest.as_bytes()[3] == b':'
        && rest.as_bytes()[4] == b' '
        && let Ok(code) = rest[..3].parse::<u16>()
    {
        return ServiceError::Refusal(GitHubRefusal::new(code, &rest[5..]));
    }
    ServiceError::Other(format!("touch-gate refused: {message}"))
}

fn read_u32_le(conn: &mut dyn TouchGateConnection) -> Result<u32, ServiceError> {
    let bytes = conn.read(4)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u64_le(conn: &mut dyn TouchGateConnection) -> Result<u64, ServiceError> {
    let bytes = conn.read(8)?;
    Ok(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

struct ConnectionGuard(Box<dyn TouchGateConnection>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn send_request(
    io: &TouchGateIo,
    request_type: u32,
    fields: &[RequestField],
    action: TaskText,
    step: BeginStep<'_>,
    cancel: &CancelToken,
) -> Result<(String, u64), ServiceError> {
    cancel.check().map_err(ServiceError::Aborted)?;
    let config = read_config(&io.directory)?;
    let selected = find_security_key(&io.tool, &config.keys, cancel)?;
    let request =
        encode_request(request_type, &selected.name, fields).map_err(ServiceError::Other)?;

    let conn = (io.connect)(&config.host, config.port, &config.certificate, cancel)?;
    let mut guard = ConnectionGuard(conn);

    let mut initial = Vec::with_capacity(config.secret.len() + request.len());
    initial.extend_from_slice(&config.secret);
    initial.extend_from_slice(&request);
    guard.0.write(&initial)?;

    let mut status = read_u32_le(&mut *guard.0)?;
    if status == 0 {
        let challenge = guard.0.read(32)?;
        let cert_hash = sha256(&config.certificate);
        let hash = client_data_hash(&challenge, &cert_hash, &request);

        let mut prompt_parts = vec![
            TaskPart::Words("Touch the “".into()),
            TaskPart::Name(selected.name),
            TaskPart::Words("” security key to ".into()),
        ];
        prompt_parts.extend(action);
        prompt_parts.push(TaskPart::Words(".".into()));
        let touched = step(say(prompt_parts), StepKind::Touch);

        let approval = sign_challenge(
            &io.tool,
            &selected.device,
            &hash,
            &selected.credential,
            cancel,
        )?;
        touched();

        let sent = step(words("Sending the approval to touch-gate"), StepKind::Work);
        guard.0.write(&approval)?;
        status = read_u32_le(&mut *guard.0)?;
        sent();
    }

    let mut msg_bytes = Vec::new();
    loop {
        let b = guard.0.read(1)?;
        if b[0] == 0 {
            break;
        }
        if msg_bytes.len() == MESSAGE_LIMIT {
            return Err(ServiceError::Other(
                "the touch-gate server sent a message too long".into(),
            ));
        }
        msg_bytes.push(b[0]);
    }

    let message = String::from_utf8(msg_bytes).map_err(|_| {
        ServiceError::Other("the touch-gate server sent a message that is not UTF-8".into())
    })?;

    if status != 0 {
        return Err(parse_server_refusal(&message));
    }

    let number = if request_type == CREATE_PULL_REQUEST && !guard.0.ended()? {
        read_u64_le(&mut *guard.0)?
    } else {
        0
    };

    Ok((message, number))
}

/// `PullRequestService` implementation backed by a `touch-gate` server and FIDO2 security key.
pub struct TouchGateService {
    token: String,
    io: TouchGateIo,
}

impl TouchGateService {
    fn check_token(&self) -> Result<(), ServiceError> {
        if !valid_name(&self.token) {
            return Err(ServiceError::Other(if self.token.is_empty() {
                "no touch-gate token is set in the settings".into()
            } else {
                format!("“{}” cannot name a touch-gate token", self.token)
            }));
        }
        Ok(())
    }
}

impl PullRequestService for TouchGateService {
    fn create(
        &self,
        request: &CreateRequest,
        step: BeginStep<'_>,
        cancel: &CancelToken,
    ) -> Result<String, ServiceError> {
        self.check_token()?;
        let fields = [
            RequestField::from(self.token.as_str()),
            RequestField::from(request.repository.as_str()),
            RequestField::from(request.head.as_str()),
            RequestField::from(request.base.as_str()),
            RequestField::from(request.title.as_str()),
            RequestField::from(request.body.as_str()),
        ];
        let (message, number) = send_request(
            &self.io,
            CREATE_PULL_REQUEST,
            &fields,
            words("create a PR"),
            step,
            cancel,
        )?;
        Ok(if number > 0 {
            pull_request_url(&request.repository, number)
        } else {
            message
        })
    }

    fn merge(
        &self,
        request: &MergeRequest,
        step: BeginStep<'_>,
        cancel: &CancelToken,
    ) -> Result<(), ServiceError> {
        self.check_token()?;
        let fields = [
            RequestField::from(self.token.as_str()),
            RequestField::from(request.repository.as_str()),
            RequestField::from(request.number),
            RequestField::from(request.method.as_str()),
            RequestField::from(request.sha.as_str()),
        ];
        let _ = send_request(
            &self.io,
            MERGE_PULL_REQUEST,
            &fields,
            words("merge the PR"),
            step,
            cancel,
        )?;
        Ok(())
    }
}

/// Create a `touch-gate` pull request service using `token` and `io`.
pub fn touch_gate(token: impl Into<String>, io: TouchGateIo) -> TouchGateService {
    TouchGateService {
        token: token.into(),
        io,
    }
}

/// Run a `libfido2` CLI subprocess with `input` on stdin, terminating it immediately if
/// `cancel` triggers.
pub fn run_tool(
    program: &str,
    args: &[&str],
    input: &str,
    cancel: &CancelToken,
) -> Result<ToolResult, ServiceError> {
    cancel.check().map_err(ServiceError::Aborted)?;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ServiceError::Other(e.to_string()))?;

    let pid = child.id() as libc::pid_t;
    let pid_slot = Arc::new(Mutex::new(Some(pid)));
    let pid_for_cancel = Arc::clone(&pid_slot);
    let _kill_guard = cancel.on_cancel(move || {
        if let Ok(guard) = pid_for_cancel.lock()
            && let Some(active_pid) = *guard
        {
            unsafe {
                let _ = libc::kill(active_pid, libc::SIGKILL);
            }
        }
    });

    let mut stdin_pipe = child.stdin.take();
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let input_bytes = input.as_bytes().to_vec();

    let (stdout_res, stderr_res) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            if let Some(mut pipe) = stdin_pipe.take() {
                let _ = pipe.write_all(&input_bytes);
                let _ = pipe.flush();
            }
        });
        let out_reader = scope.spawn(move || {
            let mut buf = Vec::new();
            stdout_pipe.read_to_end(&mut buf).map(|_| buf)
        });
        let err_reader = scope.spawn(move || {
            let mut buf = Vec::new();
            stderr_pipe.read_to_end(&mut buf).map(|_| buf)
        });
        let _ = writer.join();
        (out_reader.join().unwrap(), err_reader.join().unwrap())
    });

    // Wait until the process exits while leaving the zombie unreaped (`WNOWAIT`), clear
    // `pid_slot` under the lock so no late cancel callback can signal a reused PID, then reap.
    unsafe {
        let mut siginfo: libc::siginfo_t = std::mem::zeroed();
        loop {
            let rc = libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &raw mut siginfo,
                libc::WEXITED | libc::WNOWAIT,
            );
            if rc == 0 {
                break;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }
    if let Ok(mut guard) = pid_slot.lock() {
        *guard = None;
    }

    let status = child
        .wait()
        .map_err(|e| ServiceError::Other(e.to_string()))?;
    cancel.check().map_err(ServiceError::Aborted)?;

    let stdout_bytes = stdout_res.map_err(|e| ServiceError::Other(e.to_string()))?;
    let stderr_bytes = stderr_res.map_err(|e| ServiceError::Other(e.to_string()))?;

    Ok(ToolResult {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}

/// Extract the `SubjectPublicKeyInfo` DER element from an X.509 `Certificate` DER encoding.
fn extract_spki_from_cert_der(cert_der: &[u8]) -> Result<SubjectPublicKeyInfoDer<'_>, rustls::Error> {
    let (_, cert_body, rest) = read_der_tlv(cert_der)?;
    if !rest.is_empty() {
        return Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::BadEncoding,
        ));
    }
    let (tbs_tag, mut tbs_body, _) = read_der_tlv(cert_body)?;
    if tbs_tag != 0x30 {
        return Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::BadEncoding,
        ));
    }

    // Optional [0] EXPLICIT Version (tag 0xA0).
    if tbs_body.first().copied() == Some(0xa0) {
        let (_, _, after_ver) = read_der_tlv(tbs_body)?;
        tbs_body = after_ver;
    }
    // Skip serialNumber, signature, issuer, validity, subject (5 DER elements).
    for _ in 0..5 {
        let (_, _, after_field) = read_der_tlv(tbs_body)?;
        tbs_body = after_field;
    }
    // Next element is SubjectPublicKeyInfo (SEQUENCE 0x30).
    let (spki_tag, _, after_spki) = read_der_tlv(tbs_body)?;
    if spki_tag != 0x30 {
        return Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::BadEncoding,
        ));
    }
    let spki_len = tbs_body.len() - after_spki.len();
    Ok(SubjectPublicKeyInfoDer::from(&tbs_body[..spki_len]))
}

fn read_der_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), rustls::Error> {
    let bad = || rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding);
    if input.len() < 2 {
        return Err(bad());
    }
    let tag = input[0];
    let len_byte = input[1];
    let (header_len, content_len) = if (len_byte & 0x80) == 0 {
        (2usize, usize::from(len_byte))
    } else {
        let count = usize::from(len_byte & 0x7f);
        if count == 0 || count > 4 || input.len() < 2 + count {
            return Err(bad());
        }
        let mut n = 0usize;
        for &b in &input[2..2 + count] {
            n = (n << 8) | usize::from(b);
        }
        (2 + count, n)
    };
    if input.len() < header_len + content_len {
        return Err(bad());
    }
    let body = &input[header_len..header_len + content_len];
    let rest = &input[header_len + content_len..];
    Ok((tag, body, rest))
}

#[derive(Debug)]
struct PinnedCertVerifier {
    expected_der: Vec<u8>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if end_entity.as_ref() != self.expected_der.as_slice() {
            return Err(rustls::Error::General(CERT_MISMATCH_MESSAGE.to_owned()));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(
            rustls::PeerIncompatible::Tls12NotOffered,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let spki = extract_spki_from_cert_der(cert.as_ref())?;
        rustls::crypto::verify_tls13_signature_with_raw_key(
            message,
            &spki,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

struct PinnedTlsConnection {
    frames: FrameReader<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>,
    tcp_close: TcpStream,
    cancel: CancelToken,
    _cancel_guard: crate::github_relay::CancelGuard,
}

impl TouchGateConnection for PinnedTlsConnection {
    fn write(&mut self, bytes: &[u8]) -> Result<(), ServiceError> {
        self.cancel.check().map_err(ServiceError::Aborted)?;
        let res = self
            .frames
            .inner_mut()
            .write_all(bytes)
            .and_then(|()| self.frames.inner_mut().flush());
        if let Err(err) = res {
            if self.cancel.is_cancelled() {
                return Err(ServiceError::Aborted(self.cancel.reason_or_default()));
            }
            return Err(ServiceError::Other(err.to_string()));
        }
        Ok(())
    }

    fn read(&mut self, length: usize) -> Result<Vec<u8>, ServiceError> {
        self.cancel.check().map_err(ServiceError::Aborted)?;
        match self.frames.read(length) {
            Ok(Some(bytes)) => {
                self.cancel.check().map_err(ServiceError::Aborted)?;
                Ok(bytes)
            }
            Ok(None) => {
                if self.cancel.is_cancelled() {
                    Err(ServiceError::Aborted(self.cancel.reason_or_default()))
                } else {
                    Err(ServiceError::Other(
                        "the server closed the connection".into(),
                    ))
                }
            }
            Err(err) => {
                if self.cancel.is_cancelled() {
                    Err(ServiceError::Aborted(self.cancel.reason_or_default()))
                } else if err.kind() == io::ErrorKind::UnexpectedEof {
                    Err(ServiceError::Other(
                        "the server closed the connection".into(),
                    ))
                } else {
                    Err(ServiceError::Other(err.to_string()))
                }
            }
        }
    }

    fn ended(&mut self) -> Result<bool, ServiceError> {
        self.cancel.check().map_err(ServiceError::Aborted)?;
        match self.frames.ended() {
            Ok(done) => {
                self.cancel.check().map_err(ServiceError::Aborted)?;
                Ok(done)
            }
            Err(err) => {
                if self.cancel.is_cancelled() {
                    Err(ServiceError::Aborted(self.cancel.reason_or_default()))
                } else if err.kind() == io::ErrorKind::UnexpectedEof {
                    Ok(true)
                } else {
                    Err(ServiceError::Other(err.to_string()))
                }
            }
        }
    }

    fn close(&mut self) {
        self.frames.cancel();
        let _ = self.tcp_close.shutdown(Shutdown::Both);
    }
}

impl Drop for PinnedTlsConnection {
    fn drop(&mut self) {
        self.close();
    }
}

/// Open a TLS 1.3 connection to `host:port` that accepts exclusively the server certificate
/// whose DER encoding matches `certificate` byte-for-byte.
pub fn connect_pinned(
    host: &str,
    port: u16,
    certificate: &[u8],
    cancel: &CancelToken,
) -> Result<Box<dyn TouchGateConnection>, ServiceError> {
    cancel.check().map_err(ServiceError::Aborted)?;

    let provider = crate::github::ring_crypto_provider();
    let verifier = Arc::new(PinnedCertVerifier {
        expected_der: certificate.to_vec(),
        provider: Arc::clone(&provider),
    });

    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| ServiceError::Other(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    let server_name = ServerName::try_from(host.to_owned()).unwrap_or_else(|_| {
        ServerName::IpAddress(IpAddr::V4(Ipv4Addr::UNSPECIFIED).into())
    });

    let mut tls_conn = rustls::ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| ServiceError::Other(e.to_string()))?;

    let mut tcp_stream = connect_tcp_stream(host, port, Some(cancel)).map_err(|e| {
        if cancel.is_cancelled() {
            ServiceError::Aborted(cancel.reason_or_default())
        } else {
            ServiceError::Other(e)
        }
    })?;

    let tcp_for_cancel = tcp_stream
        .try_clone()
        .map_err(|e| ServiceError::Other(e.to_string()))?;
    let tcp_close = tcp_stream
        .try_clone()
        .map_err(|e| ServiceError::Other(e.to_string()))?;
    let tcp_for_frames = tcp_stream
        .try_clone()
        .map_err(|e| ServiceError::Other(e.to_string()))?;

    let cancel_guard = cancel.on_cancel(move || {
        let _ = tcp_for_cancel.shutdown(Shutdown::Both);
    });

    while tls_conn.is_handshaking() {
        if let Err(err) = tls_conn.complete_io(&mut tcp_stream) {
            let _ = tcp_stream.shutdown(Shutdown::Both);
            if cancel.is_cancelled() {
                return Err(ServiceError::Aborted(cancel.reason_or_default()));
            }
            let msg = err.to_string();
            if msg.contains(CERT_MISMATCH_MESSAGE) {
                return Err(ServiceError::Other(CERT_MISMATCH_MESSAGE.to_owned()));
            }
            if err.kind() == io::ErrorKind::UnexpectedEof {
                return Err(ServiceError::Other(
                    "the server closed the connection".into(),
                ));
            }
            return Err(ServiceError::Other(msg));
        }
    }

    cancel.check().map_err(ServiceError::Aborted)?;

    let stream = rustls::StreamOwned::new(tls_conn, tcp_stream);
    let frames = FrameReader::with_canceller(
        stream,
        Arc::new(move || {
            let _ = tcp_for_frames.shutdown(Shutdown::Both);
        }),
    );

    Ok(Box::new(PinnedTlsConnection {
        frames,
        tcp_close,
        cancel: cancel.clone(),
        _cancel_guard: cancel_guard,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    use crate::github::MergeMethod;
    use crate::tasklog::{EndStep, plain_text};

    const SERVER_CERT_DER: &[u8] = &[
        48, 130, 1, 95, 48, 130, 1, 6, 160, 3, 2, 1, 2, 2, 20, 104,
        183, 217, 115, 113, 228, 127, 200, 255, 234, 127, 240, 181, 174, 223, 49, 28,
        34, 28, 221, 48, 10, 6, 8, 42, 134, 72, 206, 61, 4, 3, 2, 48,
        21, 49, 19, 48, 17, 6, 3, 85, 4, 3, 12, 10, 116, 111, 117, 99,
        104, 45, 103, 97, 116, 101, 48, 32, 23, 13, 50, 54, 49, 49, 49, 51,
        49, 57, 52, 51, 49, 51, 90, 24, 15, 50, 49, 50, 54, 49, 48, 50,
        48, 49, 57, 52, 51, 49, 51, 90, 48, 21, 49, 19, 48, 17, 6, 3,
        85, 4, 3, 12, 10, 116, 111, 117, 99, 104, 45, 103, 97, 116, 101, 48,
        89, 48, 19, 6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 8, 42, 134,
        72, 206, 61, 3, 1, 7, 3, 66, 0, 4, 115, 88, 231, 251, 177, 35,
        173, 68, 231, 4, 46, 178, 6, 201, 208, 158, 153, 133, 220, 61, 0, 247,
        153, 107, 76, 237, 41, 64, 227, 105, 89, 194, 118, 7, 19, 217, 51, 12,
        41, 193, 216, 125, 82, 7, 243, 215, 128, 244, 112, 111, 110, 200, 175, 49,
        104, 19, 176, 22, 7, 112, 75, 81, 144, 75, 163, 50, 48, 48, 48, 29,
        6, 3, 85, 29, 14, 4, 22, 4, 20, 210, 232, 47, 134, 63, 235, 237,
        84, 3, 162, 132, 1, 115, 16, 156, 210, 73, 131, 45, 247, 48, 15, 6,
        3, 85, 29, 19, 1, 1, 255, 4, 5, 48, 3, 1, 1, 255, 48, 10,
        6, 8, 42, 134, 72, 206, 61, 4, 3, 2, 3, 71, 0, 48, 68, 2,
        32, 40, 203, 130, 247, 98, 62, 104, 243, 70, 67, 48, 23, 68, 129, 56,
        243, 187, 13, 119, 236, 2, 115, 57, 22, 2, 176, 93, 103, 247, 131, 150,
        168, 2, 32, 36, 160, 251, 131, 122, 246, 125, 165, 160, 32, 87, 95, 145,
        218, 14, 124, 84, 19, 19, 163, 82, 0, 144, 58, 101, 28, 42, 58, 21,
        224, 79, 34,
    ];
    const SERVER_KEY_DER: &[u8] = &[
        48, 129, 135, 2, 1, 0, 48, 19, 6, 7, 42, 134, 72, 206, 61, 2,
        1, 6, 8, 42, 134, 72, 206, 61, 3, 1, 7, 4, 109, 48, 107, 2,
        1, 1, 4, 32, 103, 44, 93, 20, 110, 188, 32, 6, 74, 252, 126, 155,
        181, 109, 118, 137, 144, 129, 45, 172, 76, 43, 119, 42, 183, 215, 255, 64,
        35, 218, 122, 193, 161, 68, 3, 66, 0, 4, 115, 88, 231, 251, 177, 35,
        173, 68, 231, 4, 46, 178, 6, 201, 208, 158, 153, 133, 220, 61, 0, 247,
        153, 107, 76, 237, 41, 64, 227, 105, 89, 194, 118, 7, 19, 217, 51, 12,
        41, 193, 216, 125, 82, 7, 243, 215, 128, 244, 112, 111, 110, 200, 175, 49,
        104, 19, 176, 22, 7, 112, 75, 81, 144, 75,
    ];
    const OTHER_CERT_DER: &[u8] = &[
        48, 130, 1, 95, 48, 130, 1, 6, 160, 3, 2, 1, 2, 2, 20, 94,
        88, 30, 165, 67, 191, 110, 214, 24, 236, 146, 62, 43, 62, 240, 137, 204,
        178, 121, 9, 48, 10, 6, 8, 42, 134, 72, 206, 61, 4, 3, 2, 48,
        21, 49, 19, 48, 17, 6, 3, 85, 4, 3, 12, 10, 116, 111, 117, 99,
        104, 45, 103, 97, 116, 101, 48, 32, 23, 13, 50, 54, 49, 49, 49, 51,
        49, 57, 52, 51, 49, 51, 90, 24, 15, 50, 49, 50, 54, 49, 48, 50,
        48, 49, 57, 52, 51, 49, 51, 90, 48, 21, 49, 19, 48, 17, 6, 3,
        85, 4, 3, 12, 10, 116, 111, 117, 99, 104, 45, 103, 97, 116, 101, 48,
        89, 48, 19, 6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 8, 42, 134,
        72, 206, 61, 3, 1, 7, 3, 66, 0, 4, 210, 55, 60, 24, 102, 25,
        238, 16, 71, 95, 60, 118, 149, 35, 186, 231, 89, 105, 21, 93, 226, 108,
        186, 68, 0, 73, 21, 11, 98, 53, 90, 6, 238, 75, 73, 56, 87, 46,
        254, 164, 15, 225, 109, 87, 118, 64, 182, 112, 151, 101, 190, 194, 220, 227,
        176, 153, 194, 147, 118, 254, 79, 243, 115, 137, 163, 50, 48, 48, 48, 29,
        6, 3, 85, 29, 14, 4, 22, 4, 20, 53, 179, 124, 60, 184, 242, 163,
        165, 230, 36, 75, 240, 15, 20, 170, 182, 166, 237, 94, 7, 48, 15, 6,
        3, 85, 29, 19, 1, 1, 255, 4, 5, 48, 3, 1, 1, 255, 48, 10,
        6, 8, 42, 134, 72, 206, 61, 4, 3, 2, 3, 71, 0, 48, 68, 2,
        32, 13, 247, 35, 168, 182, 186, 133, 208, 218, 209, 236, 213, 232, 10, 41,
        209, 214, 240, 169, 224, 86, 185, 82, 14, 253, 187, 89, 237, 243, 141, 204,
        237, 2, 32, 121, 138, 25, 244, 55, 110, 14, 72, 202, 71, 183, 98, 175,
        126, 99, 214, 171, 172, 60, 162, 2, 232, 140, 31, 224, 157, 121, 77, 93,
        39, 248, 29,
    ];

    fn other_cert_der() -> Vec<u8> {
        OTHER_CERT_DER.to_vec()
    }

    fn server_cert_der() -> Vec<u8> {
        SERVER_CERT_DER.to_vec()
    }

    fn server_key_der() -> Vec<u8> {
        SERVER_KEY_DER.to_vec()
    }

    fn hex_bytes(s: &str) -> Vec<u8> {
        let clean: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        clean
            .chunks_exact(2)
            .map(|pair| {
                let text = std::str::from_utf8(pair).unwrap();
                u8::from_str_radix(text, 16).unwrap()
            })
            .collect()
    }

    fn create_fixture() -> CreateRequest {
        CreateRequest {
            repository: "octo/repo".into(),
            head: "fork:feature".into(),
            base: "main".into(),
            title: "Fix the frobnicator".into(),
            body: "It was broken.\nNow it is not.".into(),
        }
    }

    fn merge_fixture() -> MergeRequest {
        MergeRequest {
            repository: "octo/repo".into(),
            number: 12,
            method: MergeMethod::Squash,
            sha: "c0ffee".into(),
        }
    }

    fn spawn_tls13_server(
        script: impl FnOnce(&mut rustls::StreamOwned<rustls::ServerConnection, TcpStream>)
            + Send
            + 'static,
    ) -> (u16, std::thread::JoinHandle<()>) {
        let cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(crate::github::ring_crypto_provider())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(server_cert_der())],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(server_key_der())),
                )
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut tcp, _)) = listener.accept() {
                let mut conn = rustls::ServerConnection::new(cfg).unwrap();
                while conn.is_handshaking() {
                    if conn.complete_io(&mut tcp).is_err() {
                        let _ = tcp.shutdown(Shutdown::Both);
                        return;
                    }
                }
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                script(&mut tls);
                tls.conn.send_close_notify();
                let _ = tls.flush();
                let _ = tls.sock.shutdown(Shutdown::Both);
            }
        });
        (port, handle)
    }

    fn read_exact_or_short<R: Read>(r: &mut R, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut at = 0usize;
        while at < len {
            match r.read(&mut out[at..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => at += n,
            }
        }
        out.truncate(at);
        out
    }

    fn reply_bytes(status: u32, message: &str, rest: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&status.to_le_bytes());
        out.extend_from_slice(message.as_bytes());
        out.push(0);
        out.extend_from_slice(rest);
        out
    }

    struct TempConfigDir(PathBuf);

    impl TempConfigDir {
        fn new(port: u16, cert: &[u8]) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let dir = loop {
                let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let candidate = std::env::temp_dir().join(format!(
                    "hixide-tg-test-{}-{n}",
                    std::process::id()
                ));
                if fs::create_dir(&candidate).is_ok() {
                    break candidate;
                }
            };
            fs::create_dir_all(dir.join("keys")).unwrap();
            fs::write(dir.join("server"), format!("127.0.0.1:{port}\n")).unwrap();
            fs::write(dir.join("server.der"), cert).unwrap();
            fs::write(dir.join("secret"), [7u8; 32]).unwrap();
            fs::write(dir.join("keys/laptop.credential"), [1u8, 2, 3]).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempConfigDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    type RecordedToolCall = (String, Vec<String>, String);
    type RecordedToolCalls = Arc<Mutex<Vec<RecordedToolCall>>>;

    fn fake_tools(holder: &str) -> (ToolRunner, RecordedToolCalls) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let calls_ref = Arc::clone(&calls);
        let holder_owned = holder.to_owned();
        let runner: ToolRunner = Arc::new(move |prog, args, input, _cancel| {
            calls_ref.lock().unwrap().push((
                prog.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect(),
                input.to_owned(),
            ));
            if prog == "fido2-token" {
                return Ok(ToolResult {
                    success: true,
                    stdout: "dev0: one key\ndev1: another key\n".into(),
                    stderr: String::new(),
                });
            }
            if args.contains(&"up=false") {
                return Ok(if args.last() == Some(&holder_owned.as_str()) {
                    ToolResult {
                        success: true,
                        stdout: String::new(),
                        stderr: String::new(),
                    }
                } else {
                    ToolResult {
                        success: false,
                        stdout: String::new(),
                        stderr: "FIDO_ERR_NO_CREDENTIALS\n".into(),
                    }
                });
            }
            let mut wrapped = vec![0x58, 37];
            wrapped.extend_from_slice(&[5u8; 37]);
            let sig = [9u8; 70];
            let first_line = input.split('\n').next().unwrap_or("");
            Ok(ToolResult {
                success: true,
                stdout: format!(
                    "{first_line}\ntouch-gate\n{}\n{}\n",
                    base64_encode(&wrapped),
                    base64_encode(&sig)
                ),
                stderr: String::new(),
            })
        });
        (runner, calls)
    }

    #[test]
    fn encode_request_and_client_data_hash_match_protocol_specification_vectors() {
        let encoded = encode_request(
            2,
            "laptop",
            &[
                "work".into(),
                "octo/repo".into(),
                12u64.into(),
                "squash".into(),
                "".into(),
            ],
        )
        .unwrap();
        assert_eq!(
            encoded,
            hex_bytes(
                "02 00 00 00
                 6c 61 70 74 6f 70 00
                 77 6f 72 6b 00
                 6f 63 74 6f 2f 72 65 70 6f 00
                 0c 00 00 00 00 00 00 00
                 73 71 75 61 73 68 00
                 00"
            )
        );
        assert!(
            encode_request(1, "laptop", &["a\0b".into()])
                .unwrap_err()
                .contains("touch-gate cannot send")
        );

        let challenge: Vec<u8> = (0u8..32).collect();
        let cert_hash = hex_bytes(
            "f1 33 8f 1d ab a5 7a 8a 5f 1d dd 16 11 7b e4 98
             aa b4 39 ea f4 5e d3 e8 e5 ca 70 2d 71 f6 29 08",
        );
        assert_eq!(
            client_data_hash(&challenge, &cert_hash, &encoded).as_slice(),
            hex_bytes(
                "52 d2 04 3d 94 99 1e 07 f2 38 d0 23 cd c3 3e 42
                 09 43 7a 97 c0 e2 9a 62 07 2a de 2c 4d 3f 00 5c"
            )
            .as_slice()
        );
    }

    #[test]
    fn describe_fido_failure_maps_known_codes_and_preserves_unknown() {
        assert_eq!(
            describe_fido_failure(
                "fido2-assert",
                "fido2-assert: fido_dev_get_assert: FIDO_ERR_RX\n"
            ),
            "the security key stopped answering. It may have stopped waiting for a touch, \
             been unplugged, or been in use by another program (fido2-assert: FIDO_ERR_RX)"
        );
        assert_eq!(
            describe_fido_failure(
                "fido2-assert",
                "FIDO_ERR_RX then FIDO_ERR_USER_ACTION_TIMEOUT"
            ),
            "the security key was not touched in time (fido2-assert: FIDO_ERR_USER_ACTION_TIMEOUT)"
        );
        assert_eq!(
            describe_fido_failure("fido2-token", "no access\n"),
            "fido2-token failed: no access"
        );
    }

    #[test]
    fn touch_gate_creates_pull_request_over_pinned_tls13_and_verifies_assertion() {
        let expected_req = encode_request(
            1,
            "laptop",
            &[
                "work".into(),
                "octo/repo".into(),
                "fork:feature".into(),
                "main".into(),
                "Fix the frobnicator".into(),
                "It was broken.\nNow it is not.".into(),
            ],
        )
        .unwrap();
        let req_len = expected_req.len();
        let challenge: Vec<u8> = (0u8..32).map(|i| 0xa0 + (i % 16)).collect();
        let challenge_for_srv = challenge.clone();

        let mut expected_assertion = Vec::new();
        expected_assertion.extend_from_slice(&37u32.to_le_bytes());
        expected_assertion.extend_from_slice(&[5u8; 37]);
        expected_assertion.extend_from_slice(&70u32.to_le_bytes());
        expected_assertion.extend_from_slice(&[9u8; 70]);
        let assertion_len = expected_assertion.len();

        let seen = Arc::new(Mutex::new((Vec::new(), Vec::new())));
        let seen_srv = Arc::clone(&seen);
        let url = "https://github.com/octo/repo/pull/12";
        let srv_reply = reply_bytes(0, "created", &12u64.to_le_bytes());

        let (port, handle) = spawn_tls13_server(move |tls| {
            let req = read_exact_or_short(tls, 32 + req_len);
            let mut ch_msg = vec![0, 0, 0, 0];
            ch_msg.extend_from_slice(&challenge_for_srv);
            tls.write_all(&ch_msg).unwrap();
            tls.flush().unwrap();
            let assertion = read_exact_or_short(tls, assertion_len);
            tls.write_all(&srv_reply).unwrap();
            tls.flush().unwrap();
            *seen_srv.lock().unwrap() = (req, assertion);
        });

        let cfg_dir = TempConfigDir::new(port, &server_cert_der());
        let (tool, calls) = fake_tools("dev1");
        let io = TouchGateIo {
            directory: cfg_dir.0.clone(),
            tool,
            connect: Arc::new(connect_pinned),
        };
        let service = touch_gate("work", io);

        let steps_log = Arc::new(Mutex::new(String::new()));
        let kinds_log = Arc::new(Mutex::new(Vec::new()));
        let steps_ref = Arc::clone(&steps_log);
        let kinds_ref = Arc::clone(&kinds_log);

        let step_fn = move |text: TaskText, kind: StepKind| -> EndStep {
            kinds_ref.lock().unwrap().push(kind);
            let line = plain_text(&text);
            steps_ref.lock().unwrap().push_str(&format!("{line}…\n"));
            let done_ref = Arc::clone(&steps_ref);
            Box::new(move || {
                done_ref.lock().unwrap().push_str(&format!("{line} ✓\n"));
            })
        };

        let result = service
            .create(&create_fixture(), &step_fn, &CancelToken::new())
            .unwrap();
        handle.join().unwrap();

        assert_eq!(result, url);
        let (seen_req, seen_assert) = seen.lock().unwrap().clone();
        let mut full_expected = Vec::from([7u8; 32]);
        full_expected.extend_from_slice(&expected_req);
        assert_eq!(seen_req, full_expected);
        assert_eq!(seen_assert, expected_assertion);
        assert_eq!(*kinds_log.lock().unwrap(), vec![StepKind::Touch, StepKind::Work]);
        assert_eq!(
            *steps_log.lock().unwrap(),
            "Touch the “laptop” security key to create a PR.…\n\
             Touch the “laptop” security key to create a PR. ✓\n\
             Sending the approval to touch-gate…\n\
             Sending the approval to touch-gate ✓\n"
        );

        let expected_hash = client_data_hash(
            &challenge,
            &sha256(&server_cert_der()),
            &expected_req,
        );
        let last_call = calls.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last_call.1, vec!["-G", "-p", "dev1"]);
        assert_eq!(
            last_call.2,
            format!(
                "{}\ntouch-gate\n{}\n",
                base64_encode(&expected_hash),
                base64_encode(&[1, 2, 3])
            )
        );
    }

    #[test]
    fn touch_gate_rejects_mismatched_pinned_certificate_without_sending_secret() {
        let received = Arc::new(Mutex::new(Vec::new()));
        let rec_srv = Arc::clone(&received);
        let (port, handle) = spawn_tls13_server(move |tls| {
            *rec_srv.lock().unwrap() = read_exact_or_short(tls, 1);
        });

        let cfg_dir = TempConfigDir::new(port, &other_cert_der());
        let (tool, _) = fake_tools("dev0");
        let service = touch_gate(
            "work",
            TouchGateIo {
                directory: cfg_dir.0.clone(),
                tool,
                connect: Arc::new(connect_pinned),
            },
        );
        let step_fn = |_t: TaskText, _k: StepKind| -> EndStep { Box::new(|| {}) };
        let err = service
            .merge(&merge_fixture(), &step_fn, &CancelToken::new())
            .unwrap_err();
        handle.join().unwrap();

        assert_eq!(err.message(), CERT_MISMATCH_MESSAGE);
        assert!(received.lock().unwrap().is_empty());
    }

    #[test]
    fn touch_gate_propagates_github_refusals_and_validates_tokens_and_configs() {
        let srv_reply = reply_bytes(
            1,
            r#"GitHub replied with status 405: {"message":"Merge already in progress"}"#,
            &[],
        );
        let (port, handle) = spawn_tls13_server(move |tls| {
            let _ = read_exact_or_short(tls, 32);
            let _ = tls.write_all(&srv_reply);
            let _ = tls.flush();
        });

        let cfg_dir = TempConfigDir::new(port, &server_cert_der());
        let (tool, _) = fake_tools("dev0");
        let service = touch_gate(
            "work",
            TouchGateIo {
                directory: cfg_dir.0.clone(),
                tool: Arc::clone(&tool),
                connect: Arc::new(connect_pinned),
            },
        );
        let step_fn = |_t: TaskText, _k: StepKind| -> EndStep { Box::new(|| {}) };
        let err = service
            .merge(&merge_fixture(), &step_fn, &CancelToken::new())
            .unwrap_err();
        handle.join().unwrap();

        let refusal = err.as_refusal().expect("expected GitHubRefusal");
        assert_eq!(refusal.status(), 405);
        assert!(!refusal.retryable());
        assert_eq!(
            refusal.message(),
            "GitHub answered 405: Merge already in progress"
        );

        for (bad_token, msg) in [
            ("", "no touch-gate token is set in the settings"),
            ("a b", "“a b” cannot name a touch-gate token"),
            ("..", "“..” cannot name a touch-gate token"),
        ] {
            let bad_svc = touch_gate(
                bad_token,
                TouchGateIo {
                    directory: cfg_dir.0.clone(),
                    tool: Arc::clone(&tool),
                    connect: Arc::new(connect_pinned),
                },
            );
            assert_eq!(
                bad_svc
                    .create(&create_fixture(), &step_fn, &CancelToken::new())
                    .unwrap_err()
                    .message(),
                msg
            );
        }
    }

    #[test]
    fn run_tool_executes_subprocesses_and_respects_pre_aborted_and_live_cancellation() {
        static NEXT_RUNTOOL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = loop {
            let n = NEXT_RUNTOOL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = std::env::temp_dir().join(format!(
                "hixide-runtool-{}-{n}",
                std::process::id()
            ));
            if fs::create_dir(&candidate).is_ok() {
                break candidate;
            }
        };
        let marker = dir.join("ran");

        let aborted = CancelToken::cancelled();
        assert!(
            run_tool(
                "sh",
                &["-c", &format!("touch '{}'", marker.display())],
                "",
                &aborted
            )
            .is_err()
        );
        assert!(!marker.exists());

        let live = CancelToken::new();
        assert_eq!(
            run_tool("cat", &[], "hello\n", &live).unwrap(),
            ToolResult {
                success: true,
                stdout: "hello\n".into(),
                stderr: String::new(),
            }
        );
        assert_eq!(
            run_tool("sh", &["-c", "cat >&2; exit 3"], "oops", &live).unwrap(),
            ToolResult {
                success: false,
                stdout: String::new(),
                stderr: "oops".into(),
            }
        );

        // Cancel a blocked child process after it writes to a named pipe to report that it started.
        let fifo_ready = dir.join("ready_fifo");
        let fifo_block = dir.join("block_fifo");
        let c_ready = std::ffi::CString::new(fifo_ready.to_string_lossy().as_bytes()).unwrap();
        let c_block = std::ffi::CString::new(fifo_block.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_ready.as_ptr(), 0o600) }, 0);
        assert_eq!(unsafe { libc::mkfifo(c_block.as_ptr(), 0o600) }, 0);

        let token2 = CancelToken::new();
        let token2_child = token2.clone();
        let cmd_script = format!(
            "printf ok > '{}'; exec cat < '{}'",
            fifo_ready.display(),
            fifo_block.display()
        );
        let blocked_worker =
            std::thread::spawn(move || run_tool("sh", &["-c", &cmd_script], "", &token2_child));

        // Read from `fifo_ready` so cancellation runs once the child process is waiting.
        let ready_bytes = fs::read(&fifo_ready).unwrap();
        assert_eq!(ready_bytes, b"ok");
        token2.cancel_with("user cancelled key touch");

        let cancelled_res = blocked_worker.join().unwrap();
        assert_eq!(
            cancelled_res,
            Err(ServiceError::Aborted("user cancelled key touch".into()))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn touch_gate_handles_unnumbered_replies_truncated_streams_bad_utf8_oversized_messages_and_u2f_fallback() {
        let step_fn = |_t: TaskText, _k: StepKind| -> EndStep { Box::new(|| {}) };
        let create_req_len = encode_request(
            1,
            "laptop",
            &[
                "work".into(),
                "octo/repo".into(),
                "fork:feature".into(),
                "main".into(),
                "Fix the frobnicator".into(),
                "It was broken.\nNow it is not.".into(),
            ],
        )
        .unwrap()
        .len();
        let merge_req_len = encode_request(
            2,
            "laptop",
            &[
                "work".into(),
                "octo/repo".into(),
                12u64.into(),
                "squash".into(),
                "c0ffee".into(),
            ],
        )
        .unwrap()
        .len();

        // Create reply with no trailing u64 pull request number returns server message.
        let unnumbered_reply = reply_bytes(0, "a pull request was created", &[]);
        let (port_unnum, h_unnum) = spawn_tls13_server(move |tls| {
            let _ = read_exact_or_short(tls, 32 + create_req_len);
            let mut ch = vec![0, 0, 0, 0];
            ch.extend_from_slice(&[0xaa; 32]);
            tls.write_all(&ch).unwrap();
            tls.flush().unwrap();
            let _ = read_exact_or_short(tls, 8 + 37 + 70);
            tls.write_all(&unnumbered_reply).unwrap();
            tls.flush().unwrap();
        });
        let cfg_unnum = TempConfigDir::new(port_unnum, &server_cert_der());
        let (tool_unnum, _) = fake_tools("dev0");
        let res_unnum = touch_gate(
            "work",
            TouchGateIo {
                directory: cfg_unnum.0.clone(),
                tool: tool_unnum,
                connect: Arc::new(connect_pinned),
            },
        )
        .create(&create_fixture(), &step_fn, &CancelToken::new())
        .unwrap();
        h_unnum.join().unwrap();
        assert_eq!(res_unnum, "a pull request was created");

        // Create reply truncated partway through 8-byte pull request number fails loudly.
        let partial_num_reply = reply_bytes(0, "created", &[1, 2, 3]);
        let (port_part, h_part) = spawn_tls13_server(move |tls| {
            let _ = read_exact_or_short(tls, 32 + create_req_len);
            let mut ch = vec![0, 0, 0, 0];
            ch.extend_from_slice(&[0xbb; 32]);
            tls.write_all(&ch).unwrap();
            tls.flush().unwrap();
            let _ = read_exact_or_short(tls, 8 + 37 + 70);
            tls.write_all(&partial_num_reply).unwrap();
            tls.flush().unwrap();
        });
        let cfg_part = TempConfigDir::new(port_part, &server_cert_der());
        let (tool_part, _) = fake_tools("dev0");
        let err_part = touch_gate(
            "work",
            TouchGateIo {
                directory: cfg_part.0.clone(),
                tool: tool_part,
                connect: Arc::new(connect_pinned),
            },
        )
        .create(&create_fixture(), &step_fn, &CancelToken::new())
        .unwrap_err();
        h_part.join().unwrap();
        assert!(err_part.message().contains("closed the connection"));

        // Non-UTF-8 server refusal message is rejected.
        let (port_utf8, h_utf8) = spawn_tls13_server(move |tls| {
            let _ = read_exact_or_short(tls, 32);
            let mut raw = 1u32.to_le_bytes().to_vec();
            raw.extend_from_slice(&[0xff, 0x00]);
            let _ = tls.write_all(&raw);
            let _ = tls.flush();
        });
        let cfg_utf8 = TempConfigDir::new(port_utf8, &server_cert_der());
        let (tool_utf8, _) = fake_tools("dev0");
        let err_utf8 = touch_gate(
            "work",
            TouchGateIo {
                directory: cfg_utf8.0.clone(),
                tool: tool_utf8,
                connect: Arc::new(connect_pinned),
            },
        )
        .merge(&merge_fixture(), &step_fn, &CancelToken::new())
        .unwrap_err();
        h_utf8.join().unwrap();
        assert!(err_utf8.message().contains("not UTF-8"));

        // U2F key answering FIDO_ERR_USER_PRESENCE_REQUIRED on up=false probe is selected,
        // and malformed base64 or CBOR in fido2-assert stdout is rejected.
        for (bad_stdout, expected_err) in [
            ("h\nr\n!!!\nAAAA\n", "not base64"),
            ("h\nr\nQUJD\nAAAA\n", "not a CBOR byte string"),
        ] {
            let (port_bad, h_bad) = spawn_tls13_server(move |tls| {
                let _ = read_exact_or_short(tls, 32 + merge_req_len);
                let mut ch = vec![0, 0, 0, 0];
                ch.extend_from_slice(&[0xcc; 32]);
                let _ = tls.write_all(&ch);
                let _ = tls.flush();
                let _ = read_exact_or_short(tls, 1);
            });
            let cfg_bad = TempConfigDir::new(port_bad, &server_cert_der());
            let out_str = bad_stdout.to_owned();
            let custom_tool: ToolRunner = Arc::new(move |prog, args, _input, _c| {
                if prog == "fido2-token" {
                    return Ok(ToolResult {
                        success: true,
                        stdout: "dev0: u2f key\n".into(),
                        stderr: String::new(),
                    });
                }
                if args.contains(&"up=false") {
                    return Ok(ToolResult {
                        success: false,
                        stdout: String::new(),
                        stderr: "FIDO_ERR_USER_PRESENCE_REQUIRED\n".into(),
                    });
                }
                Ok(ToolResult {
                    success: true,
                    stdout: out_str.clone(),
                    stderr: String::new(),
                })
            });
            let err_bad = touch_gate(
                "work",
                TouchGateIo {
                    directory: cfg_bad.0.clone(),
                    tool: custom_tool,
                    connect: Arc::new(connect_pinned),
                },
            )
            .merge(&merge_fixture(), &step_fn, &CancelToken::new())
            .unwrap_err();
            h_bad.join().unwrap();
            assert!(
                err_bad.message().contains(expected_err),
                "got {}",
                err_bad.message()
            );
        }
    }
}
