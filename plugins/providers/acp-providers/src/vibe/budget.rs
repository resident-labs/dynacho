use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};

pub const APP_SERVER_BINARY: &str = "vibe-app-server";
pub const DEFAULT_BUDGET_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VibeAccountBudget {
    pub plan: Option<String>,
    pub used_percent: f64,
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VibeBudgetError {
    Unsupported(String),
    ProbeFailed(String),
    TimedOut,
}

impl VibeBudgetError {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "unsupported",
            Self::ProbeFailed(_) | Self::TimedOut => "probe_failed",
        }
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Unsupported(msg) | Self::ProbeFailed(msg) => msg,
            Self::TimedOut => "Timed out waiting for vibe-app-server account/read.",
        }
    }
}

pub(crate) fn resolve_app_server_binary(vibe_acp_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(acp_path) = vibe_acp_path
        && let Some(dir) = acp_path.parent()
        && !dir.as_os_str().is_empty()
    {
        let sibling = dir.join(APP_SERVER_BINARY);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(APP_SERVER_BINARY);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) async fn fetch_vibe_budget(
    binary: &Path,
    account_dir: &Path,
    timeout: Duration,
) -> Result<VibeAccountBudget, VibeBudgetError> {
    let tmp_dir = account_dir.join("tmp");
    let _ = crate::vibe::config::ensure_private_dir(&tmp_dir);
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let env = crate::vibe::config::build_clean_env(&base_env, account_dir, &tmp_dir);
    let mut child = Command::new(binary)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| VibeBudgetError::ProbeFailed(format!("failed to start vibe-app-server: {err}")))?;

    let outcome = tokio::time::timeout(timeout, run_rpc_session(&mut child)).await;
    let _ = child.start_kill();
    let _ = child.wait().await;

    match outcome {
        Ok(res) => res,
        Err(_) => Err(VibeBudgetError::TimedOut),
    }
}

async fn run_rpc_session(
    child: &mut tokio::process::Child,
) -> Result<VibeAccountBudget, VibeBudgetError> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| VibeBudgetError::ProbeFailed("vibe-app-server stdin unavailable".to_owned()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| VibeBudgetError::ProbeFailed("vibe-app-server stdout unavailable".to_owned()))?;
    let mut reader = BufReader::new(stdout);

    let init_params = json!({ "clientInfo": { "name": "dynacho", "version": "0.1" } });
    let _ = rpc_call(&mut stdin, &mut reader, 1, "initialize", init_params).await?;
    send_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    )
    .await?;
    let started = rpc_call(&mut stdin, &mut reader, 2, "session/start", json!({})).await?;
    let session_id = started
        .pointer("/state/session/id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            VibeBudgetError::ProbeFailed("vibe-app-server session/start omitted session id".to_owned())
        })?
        .to_owned();
    let account_res = rpc_call(
        &mut stdin,
        &mut reader,
        3,
        "account/read",
        json!({ "sessionId": session_id }),
    )
    .await?;
    let account = account_res.get("account").ok_or_else(|| {
        VibeBudgetError::ProbeFailed("vibe-app-server account/read omitted account".to_owned())
    })?;
    parse_vibe_account(account)
}

async fn rpc_call(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, VibeBudgetError> {
    send_line(
        stdin,
        &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
    )
    .await?;
    read_response(reader, id).await
}

async fn send_line(stdin: &mut ChildStdin, payload: &Value) -> Result<(), VibeBudgetError> {
    let mut line = serde_json::to_string(payload)
        .map_err(|err| VibeBudgetError::ProbeFailed(err.to_string()))?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|err| VibeBudgetError::ProbeFailed(err.to_string()))?;
    stdin
        .flush()
        .await
        .map_err(|err| VibeBudgetError::ProbeFailed(err.to_string()))
}

async fn read_response(
    reader: &mut BufReader<ChildStdout>,
    expected_id: u64,
) -> Result<Value, VibeBudgetError> {
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .await
            .map_err(|err| VibeBudgetError::ProbeFailed(err.to_string()))?;
        if read == 0 {
            return Err(VibeBudgetError::ProbeFailed(
                "vibe-app-server exited before responding".to_owned(),
            ));
        }
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if msg.get("id").and_then(Value::as_u64) != Some(expected_id) {
            continue;
        }
        if let Some(err) = msg.get("error") {
            let detail = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("JSON-RPC error");
            return Err(VibeBudgetError::ProbeFailed(format!(
                "vibe-app-server error: {detail}"
            )));
        }
        return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
    }
}

pub(crate) fn parse_vibe_account(account: &Value) -> Result<VibeAccountBudget, VibeBudgetError> {
    let plan = non_empty_str(account.pointer("/plan/title"))
        .or_else(|| non_empty_str(account.pointer("/plan/name")));
    let Some(budget) = account.get("budget").and_then(Value::as_object) else {
        return Err(VibeBudgetError::Unsupported(
            "No Mistral Vibe plan budget is available for this account.".to_owned(),
        ));
    };
    let used_raw = budget
        .get("usagePercentage")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| {
            VibeBudgetError::ProbeFailed(
                "vibe-app-server account/read omitted usagePercentage".to_owned(),
            )
        })?;
    let resets_at = budget
        .get("resetAt")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_secs);
    Ok(VibeAccountBudget {
        plan,
        used_percent: used_raw.clamp(0.0, 100.0),
        resets_at,
    })
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn parse_rfc3339_secs(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if !trimmed.is_ascii() || trimmed.len() < 19 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = trimmed[0..4].parse().ok()?;
    let month: u32 = trimmed[5..7].parse().ok()?;
    let day: u32 = trimmed[8..10].parse().ok()?;
    let hour: i64 = trimmed[11..13].parse().ok()?;
    let minute: i64 = trimmed[14..16].parse().ok()?;
    let second: i64 = trimmed[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let offset_secs = parse_tz_offset(&trimmed[19..])?;
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs)
}

fn parse_tz_offset(rest: &str) -> Option<i64> {
    let tz = if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        &after_dot[digits..]
    } else {
        rest
    };
    if tz.is_empty() || tz.eq_ignore_ascii_case("Z") {
        return Some(0);
    }
    let sign = match tz.as_bytes().first()? {
        b'+' => 1_i64,
        b'-' => -1_i64,
        _ => return None,
    };
    let body = &tz[1..];
    let (h, m) = if let Some((hs, ms)) = body.split_once(':') {
        (hs.parse::<i64>().ok()?, ms.parse::<i64>().ok()?)
    } else if body.len() == 4 {
        (body[0..2].parse::<i64>().ok()?, body[2..4].parse::<i64>().ok()?)
    } else {
        return None;
    };
    if !(0..=23).contains(&h) || !(0..=59).contains(&m) {
        return None;
    }
    Some(sign * (h * 3600 + m * 60))
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
