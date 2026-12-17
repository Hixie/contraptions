use std::sync::OnceLock;

use regex::Regex;

use crate::github::github_repository_page;
use crate::github_relay::{
    CancelToken, GitHubDelivery, RelayConnection, RelayFrame, read_delivery,
};

/// Regex pattern matching canonical GitHub pull request page URLs.
pub const PULL_REQUEST_URL_PATTERN: &str =
    r"\Ahttps://github\.com/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+/pull/\d+\z";

fn pull_request_url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(PULL_REQUEST_URL_PATTERN).expect("pull request url regex"))
}

/// Whether `url` is a canonical GitHub pull request page URL.
pub fn is_pull_request_url(url: &str) -> bool {
    pull_request_url_regex().is_match(url)
}

/// Repository page, branch name, and commit hash identifying a pushed pull request head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestHead {
    pub repository: String,
    pub branch: String,
    pub commit: String,
}

/// Resolve the `PullRequestHead` that `HEAD`, pushed to `branch` on `origin`, produces on
/// GitHub, returning `None` if `origin` is missing, not on GitHub, or `HEAD` is unborn.
pub fn pushed_head(
    mut git: impl FnMut(&[&str]) -> Option<String>,
    branch: &str,
) -> Option<PullRequestHead> {
    let remote = git(&["remote", "get-url", "--push", "origin"]);
    let repository = remote
        .as_deref()
        .map(str::trim)
        .and_then(github_repository_page)?;
    let commit = git(&["rev-parse", "--verify", "--quiet", "HEAD"])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())?;
    Some(PullRequestHead {
        repository,
        branch: branch.to_owned(),
        commit,
    })
}

/// Return the pull request URL when `delivery` reports a newly opened pull request whose head
/// matches `head`, or `None` when it does not.
pub fn opened_pull_request(delivery: &GitHubDelivery, head: &PullRequestHead) -> Option<String> {
    if delivery.event != "pull_request" {
        return None;
    }
    let payload = delivery.payload.as_object()?;
    if payload.get("action").and_then(serde_json::Value::as_str) != Some("opened") {
        return None;
    }
    let pr = payload.get("pull_request")?.as_object()?;
    let opened = pr.get("head")?.as_object()?;
    let url = pr.get("html_url")?.as_str()?;
    let page = opened
        .get("repo")?
        .as_object()?
        .get("html_url")?
        .as_str()?;
    let opened_ref = opened.get("ref")?.as_str()?;
    let opened_sha = opened.get("sha")?.as_str()?;

    if page.eq_ignore_ascii_case(&head.repository)
        && opened_ref == head.branch
        && opened_sha == head.commit
        && is_pull_request_url(url)
    {
        Some(url.to_owned())
    } else {
        None
    }
}

/// Return the pull request URL when `delivery` reports that pull request `number` in
/// `repository` (`owner/name`) was closed by merging, or `None` when it does not.
pub fn merged_pull_request(
    delivery: &GitHubDelivery,
    repository: &str,
    number: u64,
) -> Option<String> {
    if delivery.event != "pull_request" {
        return None;
    }
    let payload = delivery.payload.as_object()?;
    if payload.get("action").and_then(serde_json::Value::as_str) != Some("closed") {
        return None;
    }
    let pr = payload.get("pull_request")?.as_object()?;
    if pr.get("merged").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    if pr.get("number").and_then(serde_json::Value::as_u64) != Some(number) {
        return None;
    }
    let full_name = pr
        .get("base")?
        .as_object()?
        .get("repo")?
        .as_object()?
        .get("full_name")?
        .as_str()?;
    let url = pr.get("html_url")?.as_str()?;

    if full_name.eq_ignore_ascii_case(repository) && is_pull_request_url(url) {
        Some(url.to_owned())
    } else {
        None
    }
}

/// Connect to the webhook relay with `connect`, invoke `connected` once the connection is open,
/// and return the first URL produced by `matcher` for an incoming delivery.
pub fn watch_for_pull_request(
    connect: &dyn Fn(Option<&CancelToken>) -> Result<RelayConnection, String>,
    mut matcher: impl FnMut(&GitHubDelivery) -> Option<String>,
    cancel: &CancelToken,
    connected: impl FnOnce(),
) -> Result<String, String> {
    cancel.check()?;
    let connection = connect(Some(cancel))?;
    let (mut frames, mut closer) = connection.into_frame_reader();
    let frame_cancel = frames.cancel_handle();
    let _cancel_guard = cancel.on_cancel(move || {
        frame_cancel.cancel();
    });

    let result = (|| {
        cancel.check()?;
        connected();
        loop {
            cancel.check()?;
            let Some(frame) = read_delivery(&mut frames)? else {
                cancel.check()?;
                return Err("the webhook relay closed the connection".to_owned());
            };
            if let RelayFrame::Delivery(delivery) = frame
                && let Some(url) = matcher(&delivery)
            {
                return Ok(url);
            }
        }
    })();

    let _ = closer.close();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::{self, Read};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    const URL: &str = "https://github.com/commonfabric/labs/pull/7";

    fn head_fixture() -> PullRequestHead {
        PullRequestHead {
            repository: "https://github.com/fork/repo".into(),
            branch: "feature".into(),
            commit: "c0ffee".into(),
        }
    }

    fn opened_payload(
        action: &str,
        repository: &str,
        branch: &str,
        commit: &str,
        url: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "action": action,
            "pull_request": {
                "html_url": url,
                "head": {
                    "ref": branch,
                    "sha": commit,
                    "repo": { "html_url": repository }
                }
            }
        })
    }

    fn merged_payload(
        action: &str,
        merged: bool,
        number: u64,
        repository: &str,
        url: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "action": action,
            "pull_request": {
                "html_url": url,
                "number": number,
                "merged": merged,
                "base": { "repo": { "full_name": repository } }
            }
        })
    }

    struct PipeState {
        buf: VecDeque<u8>,
        eof: bool,
    }

    struct InMemoryRelay {
        pipe: Arc<(Mutex<PipeState>, Condvar)>,
        connections: Arc<AtomicUsize>,
        closed: Arc<AtomicBool>,
    }

    struct PipeReader {
        pipe: Arc<(Mutex<PipeState>, Condvar)>,
    }

    impl Read for PipeReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let (lock, cv) = &*self.pipe;
            let mut st = lock.lock().unwrap();
            while st.buf.is_empty() && !st.eof {
                st = cv.wait(st).unwrap();
            }
            if st.buf.is_empty() {
                return Ok(0);
            }
            let take = out.len().min(st.buf.len());
            for slot in &mut out[..take] {
                *slot = st.buf.pop_front().unwrap();
            }
            Ok(take)
        }
    }

    impl InMemoryRelay {
        fn new() -> Self {
            Self {
                pipe: Arc::new((
                    Mutex::new(PipeState {
                        buf: VecDeque::new(),
                        eof: false,
                    }),
                    Condvar::new(),
                )),
                connections: Arc::new(AtomicUsize::new(0)),
                closed: Arc::new(AtomicBool::new(false)),
            }
        }

        fn connector(
            &self,
        ) -> impl Fn(Option<&CancelToken>) -> Result<RelayConnection, String> + use<> {
            let pipe = Arc::clone(&self.pipe);
            let conns = Arc::clone(&self.connections);
            let closed = Arc::clone(&self.closed);
            move |_cancel| {
                conns.fetch_add(1, Ordering::AcqRel);
                let pipe_for_reader = Arc::clone(&pipe);
                let pipe_for_cancel = Arc::clone(&pipe);
                let pipe_for_close = Arc::clone(&pipe);
                let closed_ref = Arc::clone(&closed);
                Ok(RelayConnection::new(
                    Box::new(PipeReader {
                        pipe: pipe_for_reader,
                    }),
                    Arc::new(move || {
                        let (lock, cv) = &*pipe_for_cancel;
                        lock.lock().unwrap().eof = true;
                        cv.notify_all();
                    }),
                    Box::new(move || {
                        let (lock, cv) = &*pipe_for_close;
                        lock.lock().unwrap().eof = true;
                        cv.notify_all();
                        closed_ref.store(true, Ordering::Release);
                        Ok(())
                    }),
                ))
            }
        }

        fn send_raw(&self, bytes: &[u8]) {
            let (lock, cv) = &*self.pipe;
            lock.lock().unwrap().buf.extend(bytes);
            cv.notify_all();
        }

        fn deliver(&self, event: &str, body_json: &str) {
            let raw = format!("POST /webhook HTTP/1.1\r\nX-GitHub-Event: {event}\r\n\r\n{body_json}");
            let mut frame = Vec::with_capacity(4 + raw.len());
            frame.extend_from_slice(&(raw.len() as u32).to_be_bytes());
            frame.extend_from_slice(raw.as_bytes());
            self.send_raw(&frame);
        }

        fn end(&self) {
            let (lock, cv) = &*self.pipe;
            lock.lock().unwrap().eof = true;
            cv.notify_all();
        }
    }

    #[test]
    fn pushed_head_resolves_github_remotes_and_rejects_non_github_or_unborn_head() {
        let head = pushed_head(
            |args| match args {
                ["remote", "get-url", "--push", "origin"] => {
                    Some("git@github.com:fork/repo.git\n".into())
                }
                ["rev-parse", "--verify", "--quiet", "HEAD"] => Some("c0ffee\n".into()),
                _ => None,
            },
            "feature",
        );
        assert_eq!(head, Some(head_fixture()));

        assert_eq!(
            pushed_head(
                |args| match args {
                    ["remote", "get-url", "--push", "origin"] => {
                        Some("https://gitlab.example.test/x.git".into())
                    }
                    ["rev-parse", "--verify", "--quiet", "HEAD"] => Some("c0ffee\n".into()),
                    _ => None,
                },
                "feature"
            ),
            None
        );
        assert_eq!(
            pushed_head(
                |args| match args {
                    ["remote", "get-url", "--push", "origin"] => {
                        Some("https://github.com/fork/repo\n".into())
                    }
                    _ => None,
                },
                "feature"
            ),
            None
        );
    }

    #[test]
    fn opened_and_merged_pull_request_match_deliveries_and_reject_spoofed_urls() {
        let head = head_fixture();
        let ok_delivery = GitHubDelivery {
            event: "pull_request".into(),
            payload: opened_payload(
                "opened",
                "https://github.com/Fork/Repo",
                "feature",
                "c0ffee",
                URL,
            ),
            made: None,
        };
        assert_eq!(opened_pull_request(&ok_delivery, &head).as_deref(), Some(URL));

        for bad in [
            opened_payload(
                "synchronize",
                "https://github.com/fork/repo",
                "feature",
                "c0ffee",
                URL,
            ),
            opened_payload(
                "opened",
                "https://github.com/other/repo",
                "feature",
                "c0ffee",
                URL,
            ),
            opened_payload(
                "opened",
                "https://github.com/fork/repo",
                "other",
                "c0ffee",
                URL,
            ),
            opened_payload(
                "opened",
                "https://github.com/fork/repo",
                "feature",
                "decade",
                URL,
            ),
            opened_payload(
                "opened",
                "https://github.com/fork/repo",
                "feature",
                "c0ffee",
                "https://github.com/x/y/pull/7\x1b[2J",
            ),
        ] {
            assert_eq!(
                opened_pull_request(
                    &GitHubDelivery {
                        event: "pull_request".into(),
                        payload: bad,
                        made: None,
                    },
                    &head
                ),
                None
            );
        }

        let merged_ok = GitHubDelivery {
            event: "pull_request".into(),
            payload: merged_payload("closed", true, 7, "CommonFabric/Labs", URL),
            made: None,
        };
        assert_eq!(
            merged_pull_request(&merged_ok, "commonfabric/labs", 7).as_deref(),
            Some(URL)
        );
        for bad_merged in [
            merged_payload("closed", false, 7, "commonfabric/labs", URL),
            merged_payload("opened", true, 7, "commonfabric/labs", URL),
            merged_payload("closed", true, 8, "commonfabric/labs", URL),
            merged_payload("closed", true, 7, "other/labs", URL),
            merged_payload(
                "closed",
                true,
                7,
                "commonfabric/labs",
                "https://github.com/x/y/pull/7\x1b[2J",
            ),
        ] {
            assert_eq!(
                merged_pull_request(
                    &GitHubDelivery {
                        event: "pull_request".into(),
                        payload: bad_merged,
                        made: None,
                    },
                    "commonfabric/labs",
                    7
                ),
                None
            );
        }
    }

    #[test]
    fn watch_for_pull_request_streams_skips_unreadable_and_handles_close_and_abort() {
        let relay = InMemoryRelay::new();
        let connect = relay.connector();
        let ready = Arc::new((Mutex::new(false), Condvar::new()));
        let ready_clone = Arc::clone(&ready);
        let cancel = CancelToken::new();
        let cancel_worker = cancel.clone();

        let watcher = std::thread::spawn(move || {
            let head = head_fixture();
            watch_for_pull_request(
                &connect,
                |d| opened_pull_request(d, &head),
                &cancel_worker,
                move || {
                    let (lock, cv) = &*ready_clone;
                    *lock.lock().unwrap() = true;
                    cv.notify_all();
                },
            )
        });

        {
            let (lock, cv) = &*ready;
            let mut r = lock.lock().unwrap();
            while !*r {
                r = cv.wait(r).unwrap();
            }
        }

        relay.deliver("push", r#"{"ref":"refs/heads/feature"}"#);
        relay.deliver("pull_request", "not-valid-json");
        relay.deliver(
            "pull_request",
            &opened_payload(
                "opened",
                "https://github.com/fork/repo",
                "other",
                "c0ffee",
                URL,
            )
            .to_string(),
        );
        relay.deliver(
            "pull_request",
            &opened_payload(
                "opened",
                "https://github.com/fork/repo",
                "feature",
                "c0ffee",
                URL,
            )
            .to_string(),
        );

        assert_eq!(watcher.join().unwrap().as_deref(), Ok(URL));
        assert!(relay.closed.load(Ordering::Acquire));

        // Premature EOF reports relay disconnect.
        let relay_eof = InMemoryRelay::new();
        relay_eof.end();
        assert_eq!(
            watch_for_pull_request(
                &relay_eof.connector(),
                |_| None,
                &CancelToken::new(),
                || {}
            )
            .err()
            .as_deref(),
            Some("the webhook relay closed the connection")
        );

        // Live cancellation while waiting on stream rejects with abort reason.
        let relay_abort = InMemoryRelay::new();
        let connect_abort = relay_abort.connector();
        let ready2 = Arc::new((Mutex::new(false), Condvar::new()));
        let ready2_clone = Arc::clone(&ready2);
        let tok = CancelToken::new();
        let tok_worker = tok.clone();

        let abort_watcher = std::thread::spawn(move || {
            watch_for_pull_request(&connect_abort, |_| None, &tok_worker, move || {
                let (lock, cv) = &*ready2_clone;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            })
        });
        {
            let (lock, cv) = &*ready2;
            let mut r = lock.lock().unwrap();
            while !*r {
                r = cv.wait(r).unwrap();
            }
        }
        tok.cancel_with("the dialog closed");
        assert_eq!(
            abort_watcher.join().unwrap().err().as_deref(),
            Some("the dialog closed")
        );
        assert!(relay_abort.closed.load(Ordering::Acquire));

        // Pre-aborted token never invokes connect.
        let relay_never = InMemoryRelay::new();
        assert!(
            watch_for_pull_request(
                &relay_never.connector(),
                |_| None,
                &CancelToken::cancelled(),
                || {}
            )
            .is_err()
        );
        assert_eq!(relay_never.connections.load(Ordering::Acquire), 0);

        // Oversized frame ("HTTP/1.1 400") fails loudly.
        let relay_bad = InMemoryRelay::new();
        relay_bad.send_raw(b"HTTP/1.1 400");
        assert!(
            watch_for_pull_request(
                &relay_bad.connector(),
                |_| None,
                &CancelToken::new(),
                || {}
            )
            .unwrap_err()
            .contains("longer than the relay sends")
        );
    }
}
