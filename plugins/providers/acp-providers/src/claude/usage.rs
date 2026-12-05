use std::path::{Path, PathBuf};
use std::time::Duration;

use runtime_process::{ProcessRuntime, ProcessSpawnSpec};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::claude::config::{build_clean_env, ensure_private_dir};
use crate::vibe::budget::parse_rfc3339_secs;

pub const DEFAULT_USAGE_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(60);
const CLAUDE_BINARY: &str = "claude";
const SESSION_MINS: u64 = 5 * 60;
const WEEK_MINS: u64 = 7 * 24 * 60;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClaudeUsageWindow {
    pub id: String,
    pub kind: &'static str,
    pub label: String,
    pub used_percent: f64,
    pub resets_at: Option<i64>,
    pub window_duration_mins: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClaudeAccountUsage {
    pub plan: Option<String>,
    pub windows: Vec<ClaudeUsageWindow>,
    pub zero_spend_cap: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaudeUsageError {
    Unsupported(String),
    ProbeFailed(String),
    TimedOut,
}

impl ClaudeUsageError {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "unsupported",
            Self::ProbeFailed(_) | Self::TimedOut => "probe_failed",
        }
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Unsupported(msg) | Self::ProbeFailed(msg) => msg,
            Self::TimedOut => "Timed out waiting for claude get_usage response.",
        }
    }
}

pub(crate) fn resolve_claude_binary(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = configured {
        if path.is_file() {
            return Some(path.to_path_buf());
        }
        if path.parent().is_some_and(|d| !d.as_os_str().is_empty()) {
            return None;
        }
        return find_on_path(path);
    }
    find_on_path(Path::new(CLAUDE_BINARY))
}

fn find_on_path(name: &Path) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn usage_probe_env(
    base_env: &[(String, String)],
    account_dir: &Path,
    tmp_dir: &Path,
) -> Vec<(String, String)> {
    let mut env = build_clean_env(base_env, account_dir, tmp_dir, true);
    env.retain(|(key, _)| !key.eq_ignore_ascii_case("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"));
    env
}

pub(crate) async fn fetch_claude_usage(
    runtime: &dyn ProcessRuntime,
    binary: &Path,
    account_dir: &Path,
    timeout: Duration,
) -> Result<ClaudeAccountUsage, ClaudeUsageError> {
    let tmp_dir = account_dir.join("tmp");
    let _ = ensure_private_dir(&tmp_dir);
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let env = usage_probe_env(&base_env, account_dir, &tmp_dir);
    let args = [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--tools",
        "",
        "--setting-sources",
        "",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let mut proc = runtime
        .spawn(ProcessSpawnSpec {
            program: binary.to_path_buf(),
            args,
            env,
            env_remove: Vec::new(),
            clear_env: true,
            cwd: None,
            capture_stderr: false,
        })
        .await
        .map_err(|err| {
            ClaudeUsageError::ProbeFailed(format!("failed to start claude CLI: {err}"))
        })?;

    let mut stdout = BufReader::new(proc.stdout);
    let outcome =
        tokio::time::timeout(timeout, run_control_probe(&mut proc.stdin, &mut stdout)).await;

    // Give Claude a chance to finish any in-flight credential refresh. Drain
    // stdout so a final write can't block its exit after stdin closes.
    drop(proc.stdin);
    let mut sink = tokio::io::sink();
    let waited = tokio::time::timeout(SHUTDOWN_GRACE, async {
        tokio::select! {
            res = proc.guard.wait() => res,
            _ = tokio::io::copy(&mut stdout, &mut sink) => proc.guard.wait().await,
        }
    })
    .await;
    if waited.is_err() {
        let _ = proc.guard.kill().await;
    }

    match outcome {
        Ok(res) => res,
        Err(_) => Err(ClaudeUsageError::TimedOut),
    }
}

async fn run_control_probe<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    stdin: &mut W,
    reader: &mut BufReader<R>,
) -> Result<ClaudeAccountUsage, ClaudeUsageError> {
    let _ = control_call(
        stdin,
        reader,
        "req_init",
        json!({ "subtype": "initialize" }),
    )
    .await?;
    let usage = control_call(
        stdin,
        reader,
        "req_usage",
        json!({ "subtype": "get_usage", "skipBehaviors": true }),
    )
    .await?;
    parse_claude_get_usage(&usage)
}

async fn control_call<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    stdin: &mut W,
    reader: &mut BufReader<R>,
    request_id: &str,
    request: Value,
) -> Result<Value, ClaudeUsageError> {
    send_line(
        stdin,
        &json!({
            "type": "control_request",
            "request_id": request_id,
            "request": request,
        }),
    )
    .await?;
    read_control_response(reader, request_id).await
}

async fn send_line<W: AsyncWrite + Unpin>(
    stdin: &mut W,
    payload: &Value,
) -> Result<(), ClaudeUsageError> {
    let mut line = serde_json::to_string(payload)
        .map_err(|err| ClaudeUsageError::ProbeFailed(err.to_string()))?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|err| ClaudeUsageError::ProbeFailed(err.to_string()))?;
    stdin
        .flush()
        .await
        .map_err(|err| ClaudeUsageError::ProbeFailed(err.to_string()))
}

async fn read_control_response<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    expected_id: &str,
) -> Result<Value, ClaudeUsageError> {
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .await
            .map_err(|err| ClaudeUsageError::ProbeFailed(err.to_string()))?;
        if read == 0 {
            return Err(ClaudeUsageError::ProbeFailed(
                "claude exited before responding to control_request".to_owned(),
            ));
        }
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if msg.get("type").and_then(Value::as_str) != Some("control_response") {
            continue;
        }
        let Some(resp) = msg.get("response") else {
            continue;
        };
        if resp.get("request_id").and_then(Value::as_str) != Some(expected_id) {
            continue;
        }
        if resp.get("subtype").and_then(Value::as_str) == Some("error") {
            let detail = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("control_request failed");
            return Err(ClaudeUsageError::ProbeFailed(format!(
                "claude control_request error: {detail}"
            )));
        }
        return Ok(resp.get("response").cloned().unwrap_or(Value::Null));
    }
}

pub(crate) fn parse_claude_get_usage(payload: &Value) -> Result<ClaudeAccountUsage, ClaudeUsageError> {
    let plan = non_empty_str(payload.get("subscription_type")).map(|raw| format_claude_plan(&raw));
    let available = payload
        .get("rate_limits_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !available {
        return Err(ClaudeUsageError::Unsupported(
            "Claude rate limits are not available for this account.".to_owned(),
        ));
    }
    let Some(limits) = payload.get("rate_limits").and_then(Value::as_object) else {
        return Err(ClaudeUsageError::ProbeFailed(
            "Claude get_usage response omitted rate_limits.".to_owned(),
        ));
    };
    let mut windows = Vec::new();
    for spec in [
        WindowSpec { id: "five_hour", kind: "session", label: "Session", duration_mins: SESSION_MINS },
        WindowSpec { id: "seven_day", kind: "weekly", label: "Weekly", duration_mins: WEEK_MINS },
        WindowSpec { id: "seven_day_opus", kind: "weekly", label: "Weekly \u{00b7} Opus", duration_mins: WEEK_MINS },
        WindowSpec { id: "seven_day_sonnet", kind: "weekly", label: "Weekly \u{00b7} Sonnet", duration_mins: WEEK_MINS },
    ] {
        push_named_window(&mut windows, limits.get(spec.id), spec);
    }
    push_model_scoped(&mut windows, limits.get("model_scoped"));
    if let Some(spend_percent) = read_spend_percent(limits) {
        windows.push(ClaudeUsageWindow {
            id: "monthly_spend".to_owned(),
            kind: "monthly",
            label: "Monthly spend".to_owned(),
            used_percent: spend_percent,
            resets_at: None,
            window_duration_mins: None,
        });
    }
    let extra = limits.get("extra_usage").and_then(Value::as_object);
    let zero_spend_cap = extra.is_some_and(|e| {
        e.get("is_enabled").and_then(Value::as_bool) == Some(true)
            && e.get("monthly_limit").and_then(Value::as_f64) == Some(0.0)
    });
    Ok(ClaudeAccountUsage {
        plan,
        windows,
        zero_spend_cap,
    })
}

struct WindowSpec {
    id: &'static str,
    kind: &'static str,
    label: &'static str,
    duration_mins: u64,
}

fn push_named_window(
    windows: &mut Vec<ClaudeUsageWindow>,
    entry: Option<&Value>,
    spec: WindowSpec,
) {
    let Some(obj) = entry.and_then(Value::as_object) else {
        return;
    };
    let Some(used) = read_utilization(obj) else {
        return;
    };
    let resets_at = obj
        .get("resets_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_secs);
    windows.push(ClaudeUsageWindow {
        id: spec.id.to_owned(),
        kind: spec.kind,
        label: spec.label.to_owned(),
        used_percent: used,
        resets_at,
        window_duration_mins: Some(spec.duration_mins),
    });
}

fn push_model_scoped(windows: &mut Vec<ClaudeUsageWindow>, raw: Option<&Value>) {
    let Some(list) = raw.and_then(Value::as_array) else {
        return;
    };
    for entry in list {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(name) = non_empty_str(obj.get("display_name")) else {
            continue;
        };
        let Some(used) = read_utilization(obj) else {
            continue;
        };
        let id = format!("seven_day_{}", scope_token(&name));
        if windows.iter().any(|w| w.id == id) {
            continue;
        }
        let resets_at = obj
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_secs);
        windows.push(ClaudeUsageWindow {
            id,
            kind: "weekly",
            label: format!("Weekly \u{00b7} {name}"),
            used_percent: used,
            resets_at,
            window_duration_mins: Some(WEEK_MINS),
        });
    }
}

fn read_utilization(obj: &serde_json::Map<String, Value>) -> Option<f64> {
    let raw = obj
        .get("utilization_precise")
        .and_then(Value::as_f64)
        .or_else(|| obj.get("utilization").and_then(Value::as_f64))?;
    raw.is_finite().then(|| raw.clamp(0.0, 100.0))
}

fn read_spend_percent(limits: &serde_json::Map<String, Value>) -> Option<f64> {
    if let Some(spend) = limits.get("spend").and_then(Value::as_object)
        && spend.get("enabled").and_then(Value::as_bool) == Some(true)
        && let (Some(used), Some(limit)) = (
            spend.get("used").and_then(Value::as_object),
            spend.get("limit").and_then(Value::as_object),
        )
    {
        let u_cur = non_empty_str(used.get("currency"));
        let l_cur = non_empty_str(limit.get("currency"));
        let u_exp = used.get("exponent").and_then(Value::as_u64);
        let l_exp = limit.get("exponent").and_then(Value::as_u64);
        if u_cur.is_some() && u_cur == l_cur && u_exp.is_some() && u_exp == l_exp
            && let Some(pct) = percent_from_amounts(
                used.get("amount_minor").and_then(Value::as_f64),
                limit.get("amount_minor").and_then(Value::as_f64),
            )
        {
            return Some(pct);
        }
    }
    let extra = limits.get("extra_usage").and_then(Value::as_object)?;
    if extra.get("is_enabled").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    percent_from_amounts(
        extra.get("used_credits").and_then(Value::as_f64),
        extra.get("monthly_limit").and_then(Value::as_f64),
    )
    .or_else(|| {
        extra
            .get("utilization")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.clamp(0.0, 100.0))
    })
}

fn percent_from_amounts(used: Option<f64>, limit: Option<f64>) -> Option<f64> {
    let (u, l) = (used?, limit?);
    if !u.is_finite() || !l.is_finite() || u < 0.0 || l <= 0.0 {
        return None;
    }
    let pct = (u / l) * 100.0;
    pct.is_finite().then(|| pct.clamp(0.0, 100.0))
}

fn scope_token(name: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
    }
    out.trim_end_matches('_').to_owned()
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn format_claude_plan(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "max" => "Claude Max".to_owned(),
        "pro" => "Claude Pro".to_owned(),
        "team" => "Claude Team".to_owned(),
        "enterprise" => "Claude Enterprise".to_owned(),
        _ => raw.to_owned(),
    }
}
