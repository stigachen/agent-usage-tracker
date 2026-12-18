//! Google Antigravity usage via the official `agy` CLI (`agy login --status` and
//! `agy usage --json`). Credentials and token refresh remain owned by `agy`.

use super::{Credential, DeviceCode, Provider, UsageSnapshot, UsageWindow};
use async_trait::async_trait;
use serde::Deserialize;
use std::ffi::OsString;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const LOGIN_HINT: &str = "Run `agy login` in a terminal, then refresh.";
const API_KEY_NOTE: &str = "Antigravity quota isn't available when signed in with an API key.";
const NO_USAGE_NOTE: &str = "Antigravity didn't report usage for this account.";
const BAD_CUSTOM_BIN: &str = "Couldn't find Antigravity CLI at AGY_BIN. Check the path and permissions.";
const TIMEOUT_ERROR: &str = "Antigravity CLI timed out while loading usage.";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct Antigravity;

#[derive(Debug, PartialEq, Eq)]
enum CliPath {
    Found(PathBuf),
    NotInstalled,
    InvalidCustom,
}

struct CliOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

enum CliError {
    Spawn(std::io::Error),
    Timeout,
}

#[derive(Debug, PartialEq, Eq)]
enum LoginState {
    SignedIn { account: String, api_key: bool },
    SignedOut,
    Failed(String),
}

#[derive(Deserialize)]
struct UsageEnvelope {
    status: Option<String>,
    error: Option<String>,
    command: Option<UsageCommand>,
}

#[derive(Deserialize)]
struct UsageCommand {
    status: Option<String>,
    data: Option<UsageData>,
}

#[derive(Deserialize)]
struct UsageData {
    #[serde(default)]
    groups: Vec<QuotaGroup>,
}

#[derive(Deserialize)]
struct QuotaGroup {
    #[serde(default, alias = "displayName")]
    name: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    buckets: Vec<QuotaBucket>,
}

#[derive(Deserialize)]
struct QuotaBucket {
    #[serde(default, alias = "bucketId")]
    id: String,
    #[serde(default, alias = "displayName")]
    name: String,
    #[serde(default)]
    window: String,
    #[serde(default, alias = "remainingFraction")]
    remaining_fraction: Option<f64>,
    #[serde(default, alias = "resetTime")]
    reset_time: Option<String>,
}

struct KillOnDrop(Option<std::process::Child>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn resolve_cli_path() -> CliPath {
    resolve_cli_path_with(
        std::env::var_os("AGY_BIN"),
        std::env::var_os("PATH"),
        dirs::home_dir(),
        dirs::data_local_dir(),
        cfg!(windows),
    )
}

fn resolve_cli_path_with(
    custom: Option<OsString>,
    path_env: Option<OsString>,
    home: Option<PathBuf>,
    local_data: Option<PathBuf>,
    is_windows: bool,
) -> CliPath {
    if let Some(raw) = custom {
        let trimmed = raw.to_str().map(str::trim);
        if trimmed.is_none_or(|s| !s.is_empty()) {
            let path = match trimmed {
                Some(s) => PathBuf::from(s),
                None => PathBuf::from(raw),
            };
            return if path.is_file() { CliPath::Found(path) } else { CliPath::InvalidCustom };
        }
    }

    let mut candidates = Vec::new();
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(&paths) {
            if is_windows {
                candidates.push(dir.join("agy.exe"));
                candidates.push(dir.join("agy.cmd"));
                candidates.push(dir.join("agy"));
            } else {
                candidates.push(dir.join("agy"));
            }
        }
    }
    if is_windows {
        if let Some(local) = local_data {
            candidates.push(local.join("agy/bin/agy.exe"));
            candidates.push(local.join("Programs/Antigravity/bin/agy.exe"));
            candidates.push(local.join("Programs/agy/bin/agy.exe"));
        }
        if let Some(h) = home {
            candidates.push(h.join(".local/bin/agy.exe"));
            candidates.push(h.join(".gemini/antigravity-cli/bin/agy.exe"));
        }
    } else {
        if let Some(h) = home {
            candidates.push(h.join(".local/bin/agy"));
            candidates.push(h.join(".gemini/antigravity-cli/bin/agy"));
        }
        candidates.push(PathBuf::from("/opt/homebrew/bin/agy"));
        candidates.push(PathBuf::from("/usr/local/bin/agy"));
    }

    candidates
        .into_iter()
        .find(|p| p.is_file())
        .map_or(CliPath::NotInstalled, CliPath::Found)
}

async fn run_cli(bin: &Path, args: &[&str], timeout: Duration) -> Result<CliOutput, CliError> {
    let mut cmd = std::process::Command::new(bin);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().map_err(CliError::Spawn)?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stderr, &mut buf);
        buf
    });

    let mut guard = KillOnDrop(Some(child));
    tokio::time::timeout(timeout, async move {
        let mut delay = Duration::from_millis(10);
        let status = loop {
            match guard.0.as_mut().expect("active child").try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_millis(50));
                }
                Err(e) => return Err(CliError::Spawn(e)),
            }
        };
        // Disarm KillOnDrop once try_wait has reaped the child process.
        guard.0 = None;
        let (out, err) = tokio::task::spawn_blocking(move || {
            (
                out_reader.join().unwrap_or_default(),
                err_reader.join().unwrap_or_default(),
            )
        })
        .await
        .unwrap_or_default();
        Ok(CliOutput {
            success: status.success(),
            stdout: String::from_utf8_lossy(&out).into_owned(),
            stderr: String::from_utf8_lossy(&err).into_owned(),
        })
    })
    .await
    .unwrap_or(Err(CliError::Timeout))
}

fn is_signed_out_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("not signed in")
        || lower.contains("not logged in")
        || lower.contains("run 'agy login'")
        || lower.contains("run `agy login`")
        || lower.contains("unauthenticated")
}

fn is_api_key_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("api key") || lower.contains("api_key") || lower.contains("ai studio")
}

fn is_log_or_trace_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty()
        || trimmed.starts_with("| ")
        || trimmed.starts_with("-- stack trace")
        || trimmed.starts_with("Wraps:")
        || trimmed.starts_with("Error types:")
        || (trimmed.starts_with('(') && trimmed.contains("stack trace"))
    {
        return true;
    }
    // Go glog header, e.g. "I1218 08:30:57.553737 ..." or "ERROR: logging before google.Init: ..."
    if trimmed.starts_with("ERROR: logging before google.Init:") {
        return true;
    }
    let bytes = trimmed.as_bytes();
    bytes.len() > 5
        && matches!(bytes[0], b'I' | b'W' | b'E' | b'F')
        && bytes[1..5].iter().all(u8::is_ascii_digit)
        && bytes[5] == b' '
}

fn clean_cli_error(stdout: &str, stderr: &str) -> String {
    let all_lines = stderr.lines().chain(stdout.lines()).map(str::trim).filter(|l| !l.is_empty());
    let mut preferred = None;
    let mut fallback = None;
    for line in all_lines {
        if let Some(rest) = line.strip_prefix("Error:").or_else(|| line.strip_prefix("error:")) {
            let msg = rest.trim();
            if !msg.is_empty() {
                preferred = Some(msg.to_owned());
            }
            continue;
        }
        if line.starts_with("Failed to ") || line.starts_with("failed to ") {
            preferred = Some(line.to_owned());
            continue;
        }
        if fallback.is_none() && !is_log_or_trace_line(line) {
            fallback = Some(line.to_owned());
        }
    }
    preferred
        .or(fallback)
        .unwrap_or_else(|| "Antigravity CLI command failed.".into())
}

fn parse_login_status(out: &CliOutput) -> LoginState {
    if out.success {
        for line in out.stdout.lines().chain(out.stderr.lines()) {
            let trimmed = line.trim();
            let lower = trimmed.to_ascii_lowercase();
            let Some(idx) = lower.find("signed in as ") else { continue };
            let rest = trimmed[idx + "signed in as ".len()..].trim().trim_end_matches('.').trim();
            if let Some((acc, method_raw)) = rest.rsplit_once(" (") {
                let account = acc.trim();
                let method = method_raw.trim_end_matches(')').trim();
                return LoginState::SignedIn {
                    account: if account.is_empty() { "Antigravity".into() } else { account.to_owned() },
                    api_key: is_api_key_text(method),
                };
            }
            return LoginState::SignedIn {
                account: if rest.is_empty() { "Antigravity".into() } else { rest.to_owned() },
                api_key: false,
            };
        }
        return LoginState::SignedIn {
            account: "Antigravity".into(),
            api_key: is_api_key_text(&out.stdout) || is_api_key_text(&out.stderr),
        };
    }

    if is_signed_out_text(&out.stderr) || is_signed_out_text(&out.stdout) {
        return LoginState::SignedOut;
    }
    LoginState::Failed(clean_cli_error(&out.stdout, &out.stderr))
}

fn valid_reset_time(raw: Option<String>) -> Option<String> {
    let s = raw?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dt = chrono::DateTime::parse_from_rfc3339(trimmed).ok()?;
    (dt.timestamp() > 0).then(|| trimmed.to_owned())
}

fn group_prefix(group: &QuotaGroup) -> String {
    let raw = if !group.name.trim().is_empty() {
        group.name.trim()
    } else {
        group.id.trim()
    };
    match raw.to_ascii_lowercase().as_str() {
        "" => String::new(),
        "gemini models" | "gemini-models" | "gemini" => "Gemini".into(),
        "claude and gpt models" | "claude-gpt-models" | "claude & gpt models" | "claude & gpt" => {
            "Claude & GPT".into()
        }
        lower => {
            for suffix in [" models", "-models"] {
                if lower.ends_with(suffix) && raw.len() > suffix.len() {
                    return raw[..raw.len() - suffix.len()].trim().to_owned();
                }
            }
            raw.to_owned()
        }
    }
}

fn window_rank_and_suffix(bucket: &QuotaBucket) -> (u8, String) {
    let w = bucket.window.trim().to_ascii_lowercase();
    if w == "5h" {
        return (0, "5-hour limit".into());
    }
    if let Some(hours) = w.strip_suffix('h').and_then(|n| n.parse::<u64>().ok()).filter(|n| *n > 0) {
        return if hours == 24 {
            (1, "daily limit".into())
        } else {
            (0, format!("{hours}-hour limit"))
        };
    }
    if w == "daily" {
        return (1, "daily limit".into());
    }
    if w == "weekly" {
        return (2, "weekly limit".into());
    }
    if let Some(days) = w.strip_suffix('d').and_then(|n| n.parse::<u64>().ok()).filter(|n| *n > 0) {
        return if days == 7 {
            (2, "weekly limit".into())
        } else {
            (2, format!("{days}-day limit"))
        };
    }
    if w == "monthly" {
        return (3, "monthly limit".into());
    }

    let hint = format!("{} {}", bucket.name, bucket.id).to_ascii_lowercase();
    if hint.contains("five hour") || hint.contains("5-hour") || hint.contains("5h") {
        return (0, "5-hour limit".into());
    }
    if hint.contains("daily") {
        return (1, "daily limit".into());
    }
    if hint.contains("weekly") {
        return (2, "weekly limit".into());
    }
    if hint.contains("monthly") {
        return (3, "monthly limit".into());
    }

    let cleaned = bucket.name.trim();
    let cleaned = cleaned
        .strip_suffix(" Remaining")
        .or_else(|| cleaned.strip_suffix(" remaining"))
        .unwrap_or(cleaned)
        .trim();
    if cleaned.is_empty() {
        (4, "usage limit".into())
    } else {
        (4, cleaned.to_ascii_lowercase())
    }
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn parse_envelope(stdout: &str) -> Result<UsageEnvelope, serde_json::Error> {
    let trimmed = stdout.trim();
    if let Ok(env) = serde_json::from_str::<UsageEnvelope>(trimmed) {
        return Ok(env);
    }
    // Tolerate stray CLI log lines printed before the JSON object.
    for line in trimmed.lines().rev() {
        let candidate = line.trim();
        if candidate.starts_with('{') && candidate.ends_with('}') {
            if let Ok(env) = serde_json::from_str::<UsageEnvelope>(candidate) {
                return Ok(env);
            }
        }
    }
    serde_json::from_str::<UsageEnvelope>(trimmed)
}

fn parse_usage_json(stdout: &str) -> Result<Vec<UsageWindow>, String> {
    let envelope = parse_envelope(stdout).map_err(|e| format!("Bad response: {e}"))?;
    if let Some(status) = envelope.status.as_deref() {
        if !status.eq_ignore_ascii_case("success") {
            return Err(envelope
                .error
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| format!("Antigravity CLI returned status {status}.")));
        }
    }
    let Some(cmd) = envelope.command else {
        return Err("Bad response: missing command payload".into());
    };
    if let Some(status) = cmd.status.as_deref() {
        if !status.eq_ignore_ascii_case("success") {
            return Err(envelope
                .error
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| format!("Antigravity CLI returned status {status}.")));
        }
    }
    let Some(data) = cmd.data else {
        return Err("Bad response: missing usage data".into());
    };

    let mut windows = Vec::new();
    for group in data.groups {
        let prefix = group_prefix(&group);
        let mut group_windows: Vec<(u8, UsageWindow)> = group
            .buckets
            .into_iter()
            .filter_map(|bucket| {
                let rem = bucket.remaining_fraction.filter(|v| v.is_finite())?.clamp(0.0, 1.0);
                let (rank, suffix) = window_rank_and_suffix(&bucket);
                let label = if prefix.is_empty() {
                    capitalize_first(&suffix)
                } else {
                    format!("{prefix} {suffix}")
                };
                // Compute `100.0 - rem * 100.0` rather than `(1.0 - rem) * 100.0` so decimal
                // percentages like 0.72 map to exact 28.0 instead of 28.000000000000004.
                let used = (100.0 - rem * 100.0).clamp(0.0, 100.0);
                let resets_at = valid_reset_time(bucket.reset_time);
                Some((
                    rank,
                    UsageWindow {
                        label,
                        used,
                        limit: Some(100.0),
                        resets_at,
                    },
                ))
            })
            .collect();
        group_windows.sort_by_key(|(rank, _)| *rank);
        windows.extend(group_windows.into_iter().map(|(_, w)| w));
    }
    Ok(windows)
}

fn cached_oauth_usage(cached: &[UsageSnapshot], account: &str) -> Option<UsageSnapshot> {
    super::cached_account(cached, account).filter(|s| s.note.as_deref() != Some(API_KEY_NOTE))
}

impl Antigravity {
    fn invalid_custom_bin_snapshot(&self) -> UsageSnapshot {
        let mut snap = UsageSnapshot::empty(self, None);
        snap.managed = true;
        snap.error = Some(BAD_CUSTOM_BIN.into());
        snap.login_hint = Some(BAD_CUSTOM_BIN.into());
        snap
    }

    async fn fetch_with_binary(&self, bin: &Path, fallback_account: Option<&str>, cached: &[UsageSnapshot]) -> Option<UsageSnapshot> {
        let status_out = match run_cli(bin, &["login", "--status"], Duration::from_secs(5)).await {
            Ok(out) => out,
            Err(CliError::Spawn(e)) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(CliError::Spawn(e)) => {
                let mut snap = UsageSnapshot::empty(self, fallback_account);
                snap.managed = true;
                let msg = format!("Couldn't start Antigravity CLI: {e}");
                snap.error = Some(msg.clone());
                if snap.account_id.is_none() {
                    snap.login_hint = Some(msg);
                }
                return Some(snap);
            }
            Err(CliError::Timeout) => {
                let mut snap = UsageSnapshot::empty(self, fallback_account);
                snap.managed = true;
                snap.error = Some(TIMEOUT_ERROR.into());
                if snap.account_id.is_none() {
                    snap.login_hint = Some(TIMEOUT_ERROR.into());
                }
                return Some(snap);
            }
        };

        let (account, api_key) = match parse_login_status(&status_out) {
            LoginState::SignedIn { account, api_key } => (account, api_key),
            LoginState::SignedOut => return None,
            LoginState::Failed(err) => {
                let mut snap = UsageSnapshot::empty(self, fallback_account);
                snap.managed = true;
                snap.error = Some(err.clone());
                if snap.account_id.is_none() {
                    snap.login_hint = Some(err);
                }
                return Some(snap);
            }
        };

        let mut snap = UsageSnapshot::empty(self, Some(&account));
        snap.managed = true;
        if api_key {
            snap.note = Some(API_KEY_NOTE.into());
            return Some(snap);
        }
        if let Some(previous) = cached_oauth_usage(cached, &account) {
            return Some(previous);
        }

        let usage_out = match run_cli(bin, &["usage", "--json"], Duration::from_secs(15)).await {
            Ok(out) => out,
            Err(CliError::Timeout) => {
                snap.error = Some(TIMEOUT_ERROR.into());
                return Some(snap);
            }
            Err(CliError::Spawn(e)) => {
                snap.error = Some(format!("Couldn't start Antigravity CLI: {e}"));
                return Some(snap);
            }
        };

        if !usage_out.success {
            let combined = format!("{}\n{}", usage_out.stderr, usage_out.stdout);
            if is_signed_out_text(&combined) {
                snap.needs_auth = true;
            } else if is_api_key_text(&combined) {
                snap.note = Some(API_KEY_NOTE.into());
            } else {
                snap.error = Some(clean_cli_error(&usage_out.stdout, &usage_out.stderr));
            }
            return Some(snap);
        }

        match parse_usage_json(&usage_out.stdout) {
            Ok(windows) => {
                if windows.is_empty() {
                    snap.note = Some(NO_USAGE_NOTE.into());
                } else {
                    snap.windows = windows;
                }
            }
            Err(err) => {
                let combined = format!("{err}\n{}", usage_out.stderr);
                if is_api_key_text(&combined) {
                    snap.note = Some(API_KEY_NOTE.into());
                } else {
                    snap.error = Some(err);
                }
            }
        }
        Some(snap)
    }
}

#[async_trait]
impl Provider for Antigravity {
    fn id(&self) -> &'static str {
        "antigravity"
    }

    fn name(&self) -> &'static str {
        "Antigravity"
    }

    fn login_hint(&self) -> Option<&'static str> {
        Some(LOGIN_HINT)
    }

    async fn fetch_discovered(&self, _http: &reqwest::Client, cached: &[UsageSnapshot]) -> Option<Vec<UsageSnapshot>> {
        match resolve_cli_path() {
            CliPath::Found(bin) => self.fetch_with_binary(&bin, None, cached).await.map(|s| vec![s]),
            CliPath::NotInstalled => None,
            CliPath::InvalidCustom => Some(vec![self.invalid_custom_bin_snapshot()]),
        }
    }

    async fn fetch(&self, _http: &reqwest::Client, account_id: &str, _secret: &str) -> UsageSnapshot {
        let fallback = (!account_id.is_empty()).then_some(account_id);
        match resolve_cli_path() {
            CliPath::Found(bin) => self.fetch_with_binary(&bin, fallback, &[]).await.unwrap_or_else(|| {
                let mut snap = UsageSnapshot::empty(self, fallback);
                snap.managed = true;
                snap.needs_auth = true;
                snap
            }),
            CliPath::NotInstalled => {
                let mut snap = UsageSnapshot::empty(self, fallback);
                snap.managed = true;
                snap.needs_auth = true;
                snap
            }
            CliPath::InvalidCustom => self.invalid_custom_bin_snapshot(),
        }
    }

    async fn start_login(&self, _http: &reqwest::Client) -> Result<DeviceCode, String> {
        Err("Antigravity accounts come from the Antigravity CLI. Run `agy login`.".into())
    }

    async fn finish_login(&self, _http: &reqwest::Client, _code: DeviceCode) -> Result<Credential, String> {
        Err("unsupported".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_never_reuses_an_api_key_note_or_another_accounts_usage() {
        let mut cached = [UsageSnapshot::empty(&Antigravity, Some("alice"))];
        assert!(cached_oauth_usage(&cached, "alice").is_some());
        assert!(cached_oauth_usage(&cached, "bob").is_none());
        cached[0].note = Some(API_KEY_NOTE.into());
        assert!(cached_oauth_usage(&cached, "alice").is_none());
    }

    #[test]
    fn parses_real_agy_usage_json_and_orders_short_window_before_weekly() {
        let json = r#"{
            "conversation_id": "",
            "status": "SUCCESS",
            "duration_seconds": 0,
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.4684157967567444,
                                    "reset_time": "2026-12-22T11:11:17Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 0.72,
                                    "reset_time": "2026-12-18T04:55:33Z"
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {
                                    "id": "3p-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 1
                                },
                                {
                                    "id": "3p-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 1,
                                    "reset_time": "1970-01-01T00:00:00Z"
                                }
                            ]
                        }
                    ]
                }
            }
        }"#;

        let windows = parse_usage_json(json).unwrap();
        assert_eq!(windows.len(), 4);
        assert_eq!(windows[0].label, "Gemini 5-hour limit");
        assert_eq!(windows[0].used, 28.0);
        assert_eq!(windows[0].limit, Some(100.0));
        assert_eq!(windows[0].resets_at.as_deref(), Some("2026-12-18T04:55:33Z"));

        assert_eq!(windows[1].label, "Gemini weekly limit");
        assert_eq!(windows[1].resets_at.as_deref(), Some("2026-12-22T11:11:17Z"));

        assert_eq!(windows[2].label, "Claude & GPT 5-hour limit");
        assert_eq!(windows[2].used, 0.0);
        assert_eq!(windows[2].resets_at, None);

        assert_eq!(windows[3].label, "Claude & GPT weekly limit");
        assert_eq!(windows[3].used, 0.0);
        assert_eq!(windows[3].resets_at, None);

        let mut snap = UsageSnapshot::empty(&Antigravity, Some("alice@example.com"));
        snap.windows = windows;
        assert_eq!((snap.min_remaining().unwrap() * 100.0).floor() as i64, 46);
    }

    #[test]
    fn accepts_camel_case_aliases_future_groups_and_leading_log_noise() {
        let noisy = r#"W1218 08:30:00.000000 1 config.go:10] benign warning
{"command":{"status":"success","data":{"groups":[{"id":"imagen-models","displayName":"Imagen Models","buckets":[{"bucketId":"img-3h","window":"3h","remainingFraction":0.72,"resetTime":"0001-01-01T00:00:00Z"}]}]}}}"#;
        let windows = parse_usage_json(noisy).unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "Imagen 3-hour limit");
        assert_eq!(windows[0].used, 28.0);
        assert_eq!(windows[0].resets_at, None);

        let mut snap = UsageSnapshot::empty(&Antigravity, Some("alice@example.com"));
        snap.windows = windows;
        // 0.72 remaining must never drift down to 71% due to IEEE-754 (1.0 - 0.72) rounding.
        assert_eq!((snap.min_remaining().unwrap() * 100.0).floor() as i64, 72);
    }

    #[test]
    fn parses_google_oauth_api_key_and_signed_out_login_states() {
        let oauth = CliOutput {
            success: true,
            stdout: "Signed in as alice@example.com (Google OAuth).\n".into(),
            stderr: String::new(),
        };
        assert_eq!(
            parse_login_status(&oauth),
            LoginState::SignedIn { account: "alice@example.com".into(), api_key: false }
        );

        let api_key = CliOutput {
            success: true,
            stdout: "Signed in as dev@example.com (Gemini API key).\n".into(),
            stderr: String::new(),
        };
        assert_eq!(
            parse_login_status(&api_key),
            LoginState::SignedIn { account: "dev@example.com".into(), api_key: true }
        );

        let signed_out = CliOutput {
            success: false,
            stdout: String::new(),
            stderr: "W1218 08:31:42.074528 1 admin.go:17] warn\nError: not signed in; run 'agy login' to sign in\n".into(),
        };
        assert_eq!(parse_login_status(&signed_out), LoginState::SignedOut);

        let crashed = CliOutput {
            success: false,
            stdout: String::new(),
            stderr: "ERROR: logging before google.Init: E1218 ...\nE1218 08:30:57.554330 82 main.go:1111] CLI failed\n(1) attached stack trace\n  -- stack trace:\n  | pkg.fn\nWraps: (2) detail\nFailed to start: permission denied\n".into(),
        };
        assert_eq!(
            parse_login_status(&crashed),
            LoginState::Failed("Failed to start: permission denied".into())
        );
    }

    #[test]
    fn resolves_cli_from_override_path_and_os_defaults_without_unsafe_fallback() {
        let root = std::env::temp_dir().join(format!(
            "agent-usage-agy-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let unix_bin = root.join("home/.local/bin/agy");
        let win_bin = root.join("local/agy/bin/agy.exe");
        let custom_bin = root.join("custom/agy-custom");
        for file in [&unix_bin, &win_bin, &custom_bin] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"stub").unwrap();
        }

        // Custom AGY_BIN wins when valid, and never silently falls back when invalid.
        assert_eq!(
            resolve_cli_path_with(
                Some(custom_bin.clone().into_os_string()),
                None,
                Some(root.join("home")),
                None,
                false,
            ),
            CliPath::Found(custom_bin)
        );
        assert_eq!(
            resolve_cli_path_with(
                Some(root.join("missing/agy").into_os_string()),
                None,
                Some(root.join("home")),
                None,
                false,
            ),
            CliPath::InvalidCustom
        );

        // Empty AGY_BIN falls back to platform defaults even when PATH lacks user dirs (e.g. LaunchAgent).
        assert_eq!(
            resolve_cli_path_with(
                Some(OsString::from("  ")),
                Some(OsString::from("/nonexistent")),
                Some(root.join("home")),
                None,
                false,
            ),
            CliPath::Found(unix_bin)
        );
        assert_eq!(
            resolve_cli_path_with(
                None,
                None,
                Some(root.join("empty-home")),
                Some(root.join("local")),
                true,
            ),
            CliPath::Found(win_bin)
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn kills_and_times_out_slow_cli_subprocesses() {
        #[cfg(unix)]
        let (bin, args): (&Path, &[&str]) = (Path::new("/bin/sleep"), &["5"]);
        #[cfg(windows)]
        let (bin, args): (&Path, &[&str]) = (Path::new("ping"), &["-n", "6", "127.0.0.1"]);

        let started = std::time::Instant::now();
        let res = run_cli(bin, args, Duration::from_millis(80)).await;
        assert!(matches!(res, Err(CliError::Timeout)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
