use std::path::{Path, PathBuf};

/// How the viewer handles a pushed branch's pull request on `P` and `L`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PullRequestTool {
    Link,
    Api,
    #[default]
    Browser,
    TouchGate,
}

impl PullRequestTool {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Link => "link",
            Self::Api => "api",
            Self::Browser => "browser",
            Self::TouchGate => "touch-gate",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        PULL_REQUEST_TOOLS
            .iter()
            .copied()
            .find(|tool| tool.as_str() == name)
    }
}

impl std::fmt::Display for PullRequestTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Every pull request tool in the order the settings dialog lists them.
pub const PULL_REQUEST_TOOLS: [PullRequestTool; 4] = [
    PullRequestTool::Link,
    PullRequestTool::Api,
    PullRequestTool::Browser,
    PullRequestTool::TouchGate,
];

/// Logarithmic slider stops for the delay before quitting, in milliseconds:
/// `10 ** ((i + 12) / 10)` rounded to two significant digits for `i` in `0..29`.
pub const QUIT_DELAYS: [u64; 29] = [
    16, 20, 25, 32, 40, 50, 63, 79, 100, 130, 160, 200, 250, 320, 400, 500, 630, 790, 1000, 1300,
    1600, 2000, 2500, 3200, 4000, 5000, 6300, 7900, 10000,
];

/// Delay value that quits immediately without waiting.
pub const NO_QUIT_DELAY: u64 = QUIT_DELAYS[0];

/// Delay in milliseconds when git's configuration sets none.
pub const DEFAULT_QUIT_DELAY: u64 = 2000;

const PULL_REQUEST_TOOL_KEY: &str = "hixide.pullRequestTool";
const TOUCH_GATE_TOKEN_KEY: &str = "hixide.touchGateToken";
const QUIT_ON_PULL_REQUEST_KEY: &str = "hixide.quitOnPullRequest";
const QUIT_DELAY_KEY: &str = "hixide.quitDelay";
const WEBHOOK_RELAY_KEY: &str = "hixide.webhookRelay";

/// Viewer settings stored in git's configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewSettings {
    pub pull_request_tool: PullRequestTool,
    pub touch_gate_token: String,
    pub quit_on_pull_request: bool,
    pub quit_delay: u64,
    pub webhook_relay: String,
}

impl Default for ViewSettings {
    fn default() -> Self {
        Self {
            pull_request_tool: PullRequestTool::Browser,
            touch_gate_token: String::new(),
            quit_on_pull_request: false,
            quit_delay: DEFAULT_QUIT_DELAY,
            webhook_relay: String::new(),
        }
    }
}

/// Read the viewer's settings from git's configuration as the repository sees them.
pub fn read_settings(mut git: impl FnMut(&[&str]) -> Option<String>) -> ViewSettings {
    let pull_request_tool = git(&["config", "--get", PULL_REQUEST_TOOL_KEY])
        .and_then(|s| PullRequestTool::from_name(s.trim()))
        .unwrap_or(PullRequestTool::Browser);

    let touch_gate_token = git(&["config", "--get", TOUCH_GATE_TOKEN_KEY])
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();

    let quit_on_pull_request = git(&["config", "--type=bool", "--get", QUIT_ON_PULL_REQUEST_KEY])
        .is_some_and(|s| s.trim() == "true");

    let quit_delay = git(&["config", "--type=int", "--get", QUIT_DELAY_KEY])
        .and_then(|s| s.trim().parse::<i128>().ok())
        .map(|n| {
            let lo = i128::from(QUIT_DELAYS[0]);
            let hi = i128::from(QUIT_DELAYS[QUIT_DELAYS.len() - 1]);
            n.clamp(lo, hi) as u64
        })
        .unwrap_or(DEFAULT_QUIT_DELAY);

    let webhook_relay = git(&["config", "--get", WEBHOOK_RELAY_KEY])
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();

    ViewSettings {
        pull_request_tool,
        touch_gate_token,
        quit_on_pull_request,
        quit_delay,
        webhook_relay,
    }
}

/// Save every setting in `settings` that differs from `shown`, writing each back to the
/// non-system file git read it from, or to the user's global configuration.
pub fn save_settings(
    mut git: impl FnMut(&[&str]) -> Option<String>,
    shown: &ViewSettings,
    settings: &ViewSettings,
) -> bool {
    let entries: [(&str, String, String); 5] = [
        (
            PULL_REQUEST_TOOL_KEY,
            shown.pull_request_tool.as_str().to_owned(),
            settings.pull_request_tool.as_str().to_owned(),
        ),
        (
            TOUCH_GATE_TOKEN_KEY,
            shown.touch_gate_token.clone(),
            settings.touch_gate_token.clone(),
        ),
        (
            QUIT_ON_PULL_REQUEST_KEY,
            shown.quit_on_pull_request.to_string(),
            settings.quit_on_pull_request.to_string(),
        ),
        (
            QUIT_DELAY_KEY,
            shown.quit_delay.to_string(),
            settings.quit_delay.to_string(),
        ),
        (
            WEBHOOK_RELAY_KEY,
            shown.webhook_relay.clone(),
            settings.webhook_relay.clone(),
        ),
    ];

    let mut all_ok = true;
    for (variable, old_value, new_value) in entries {
        if new_value == old_value {
            continue;
        }
        let origin_info = git(&[
            "config",
            "-z",
            "--show-scope",
            "--show-origin",
            "--get",
            variable,
        ]);
        let mut parts = origin_info.as_deref().map(|s| s.split('\0'));
        let scope = parts.as_mut().and_then(Iterator::next);
        let origin = parts.as_mut().and_then(Iterator::next);
        let raw_path = origin.and_then(|o| o.strip_prefix("file:"));
        let resolved_path: Option<PathBuf> = match raw_path {
            Some(p) if !Path::new(p).is_absolute() => {
                let top = git(&["rev-parse", "--show-toplevel"]).map(|s| s.trim().to_owned());
                Some(match top {
                    Some(t) if !t.is_empty() => Path::new(&t).join(p),
                    _ => PathBuf::from(p),
                })
            }
            Some(p) => Some(PathBuf::from(p)),
            None => None,
        };

        let ok = match (scope, resolved_path) {
            (s, Some(file_path)) if s != Some("system") => {
                let path_str = file_path.to_string_lossy();
                git(&["config", "--file", &path_str, variable, &new_value]).is_some()
            }
            _ => git(&["config", "--global", variable, &new_value]).is_some(),
        };
        if !ok {
            all_ok = false;
        }
    }
    all_ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    const RELAY: &str = "github-webhooks.example.test:8081";

    fn off_settings() -> ViewSettings {
        ViewSettings::default()
    }

    fn on_settings() -> ViewSettings {
        ViewSettings {
            pull_request_tool: PullRequestTool::TouchGate,
            touch_gate_token: "mine".to_owned(),
            quit_on_pull_request: true,
            quit_delay: 250,
            webhook_relay: RELAY.to_owned(),
        }
    }

    struct TempRepo {
        root: PathBuf,
        work: PathBuf,
        global_config: PathBuf,
    }

    impl TempRepo {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let raw_root = loop {
                let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let candidate = std::env::temp_dir().join(format!(
                    "hixide-settings-test-{}-{n}",
                    std::process::id()
                ));
                if fs::create_dir(&candidate).is_ok() {
                    break candidate;
                }
            };
            let root = fs::canonicalize(&raw_root).expect("canonicalize temp root");
            let global_config = root.join("gitconfig");
            fs::write(&global_config, "").expect("write empty global config");
            let work = root.join("work");
            let status = Command::new("git")
                .args(["init", "--quiet"])
                .arg(&work)
                .env_clear()
                .env("PATH", std::env::var("PATH").unwrap_or_default())
                .env("HOME", &root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", &global_config)
                .status()
                .expect("git init");
            assert!(status.success());
            fs::create_dir_all(work.join("sub")).expect("create sub dir");
            Self {
                root,
                work,
                global_config,
            }
        }

        fn query_in(&self, cwd: &Path, args: &[&str]) -> Option<String> {
            let output = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env_clear()
                .env("PATH", std::env::var("PATH").unwrap_or_default())
                .env("HOME", &self.root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", &self.global_config)
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
        }

        fn query(&self, args: &[&str]) -> Option<String> {
            self.query_in(&self.work, args)
        }

        fn list_scope(&self, scope: &str) -> String {
            self.query(&["config", &format!("--{scope}"), "--list"])
                .unwrap_or_default()
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn js_two_sig_digits(x: f64) -> u64 {
        let exp = x.log10().floor() as i32;
        let scale = 10f64.powi(exp - 1);
        ((x / scale).round() * scale).round() as u64
    }

    #[test]
    fn quit_delays_matches_logarithmic_two_significant_digit_stops() {
        let computed: Vec<u64> = (0..29)
            .map(|i| js_two_sig_digits(10f64.powf(f64::from(i + 12) / 10.0)))
            .collect();
        assert_eq!(QUIT_DELAYS.as_slice(), computed.as_slice());
        assert_eq!(
            &QUIT_DELAYS[..9],
            &[16, 20, 25, 32, 40, 50, 63, 79, 100]
        );
        assert_eq!(
            &QUIT_DELAYS[QUIT_DELAYS.len() - 11..],
            &[1000, 1300, 1600, 2000, 2500, 3200, 4000, 5000, 6300, 7900, 10000]
        );
        assert_eq!(QUIT_DELAYS.len(), 29);
        assert_eq!(NO_QUIT_DELAY, QUIT_DELAYS[0]);
        assert!(QUIT_DELAYS.windows(2).all(|w| w[1] > w[0]));
        assert!(QUIT_DELAYS.contains(&DEFAULT_QUIT_DELAY));
    }

    #[test]
    fn read_settings_returns_defaults_when_unset() {
        let repo = TempRepo::new();
        assert_eq!(read_settings(|args| repo.query(args)), off_settings());
    }

    #[test]
    fn read_settings_parses_configured_values_and_clamps_delays() {
        let repo = TempRepo::new();
        repo.query(&["config", "--global", "hixide.pullRequestTool", "touch-gate"]);
        repo.query(&["config", "--global", "hixide.touchGateToken", " mine "]);
        repo.query(&["config", "--global", "hixide.quitOnPullRequest", "yes"]);
        repo.query(&["config", "--global", "hixide.quitDelay", "250"]);
        repo.query(&["config", "--global", "hixide.webhookRelay", &format!(" {RELAY} ")]);
        assert_eq!(read_settings(|args| repo.query(args)), on_settings());

        let read_tool = |tool: &str| {
            read_settings(|args| {
                (args.last() == Some(&"hixide.pullRequestTool")).then(|| format!("{tool}\n"))
            })
            .pull_request_tool
        };
        assert_eq!(read_tool("link"), PullRequestTool::Link);
        assert_eq!(read_tool("api"), PullRequestTool::Api);
        assert_eq!(read_tool("browser"), PullRequestTool::Browser);
        assert_eq!(read_tool("touch-gate"), PullRequestTool::TouchGate);
        assert_eq!(read_tool("API"), PullRequestTool::Browser);
        assert_eq!(read_tool("ssh"), PullRequestTool::Browser);

        let read_delay = |value: &str| {
            repo.query(&["config", "--global", "hixide.quitDelay", value]);
            read_settings(|args| repo.query(args)).quit_delay
        };
        assert_eq!(
            ["16", "250", "1500", "10000", "2k"].map(read_delay),
            [16, 250, 1500, 10000, 2048]
        );
        assert_eq!(
            ["15", "1", "0", "-5", "10001", "1m"].map(read_delay),
            [16, 16, 16, 16, 10000, 10000]
        );
        assert_eq!(
            ["", "soon", "1.5", "1e3", "2s", " 250 "].map(read_delay),
            [2000; 6]
        );
    }

    #[test]
    fn save_settings_preserves_scope_and_origin_files() {
        let repo = TempRepo::new();
        assert!(save_settings(
            |args| repo.query(args),
            &off_settings(),
            &on_settings()
        ));
        assert_eq!(read_settings(|args| repo.query(args)), on_settings());
        assert_eq!(
            repo.list_scope("global"),
            format!(
                "hixide.pullrequesttool=touch-gate\n\
                 hixide.touchgatetoken=mine\n\
                 hixide.quitonpullrequest=true\n\
                 hixide.quitdelay=250\n\
                 hixide.webhookrelay={RELAY}\n"
            )
        );

        let repo2 = TempRepo::new();
        repo2.query(&["config", "--local", "hixide.webhookRelay", "old.test:1"]);
        let sub = repo2.work.join("sub");
        let mut updated = off_settings();
        updated.webhook_relay = RELAY.to_owned();
        assert!(save_settings(
            |args| repo2.query_in(&sub, args),
            &off_settings(),
            &updated
        ));
        assert!(repo2.list_scope("local").contains(&format!("hixide.webhookrelay={RELAY}\n")));
        assert_eq!(repo2.list_scope("global"), "");

        let repo3 = TempRepo::new();
        let included = repo3.root.join("included settings");
        fs::write(&included, "[hixide]\n\twebhookRelay = old.test:1\n").expect("write included");
        repo3.query(&[
            "config",
            "--local",
            "include.path",
            &included.to_string_lossy(),
        ]);
        assert!(save_settings(
            |args| repo3.query(args),
            &off_settings(),
            &updated
        ));
        assert_eq!(
            read_settings(|args| repo3.query(args)).webhook_relay,
            RELAY
        );
        assert!(fs::read_to_string(&included).expect("read included").contains(RELAY));
    }

    #[test]
    fn save_settings_routes_system_and_non_file_origins_to_global_and_reports_failures() {
        let mut updated = off_settings();
        updated.webhook_relay = RELAY.to_owned();

        for origin in [
            "system\0file:/etc/gitconfig\0old\0",
            "command\0command line:\0old\0",
        ] {
            let mut ran = Vec::new();
            let ok = save_settings(
                |args| {
                    ran.push(args.join(" "));
                    Some(if args.contains(&"--show-origin") {
                        origin.to_owned()
                    } else {
                        String::new()
                    })
                },
                &off_settings(),
                &updated,
            );
            assert!(ok);
            assert_eq!(
                ran.last().map(String::as_str),
                Some(format!("config --global hixide.webhookRelay {RELAY}").as_str())
            );
        }

        let mut unchanged_calls = 0usize;
        assert!(save_settings(
            |_| {
                unchanged_calls += 1;
                None
            },
            &on_settings(),
            &on_settings()
        ));
        assert_eq!(unchanged_calls, 0);

        let mut failed_ran = Vec::new();
        assert!(!save_settings(
            |args| {
                failed_ran.push(args.join(" "));
                None
            },
            &off_settings(),
            &on_settings()
        ));
        let globals: Vec<&str> = failed_ran
            .iter()
            .map(String::as_str)
            .filter(|cmd| cmd.starts_with("config --global"))
            .collect();
        assert_eq!(
            globals,
            vec![
                "config --global hixide.pullRequestTool touch-gate",
                "config --global hixide.touchGateToken mine",
                "config --global hixide.quitOnPullRequest true",
                "config --global hixide.quitDelay 250",
                &format!("config --global hixide.webhookRelay {RELAY}"),
            ]
        );
    }
}
