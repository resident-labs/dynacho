use std::collections::BTreeMap;

use serde_json::Value;

use crate::host::Host;
use crate::model::{
    UsageAccountSnapshot, UsageProviderKind, UsageSourceConfig, UsageSourceSnapshot,
    UsageUnavailable, UsageUnavailableReason, UsageWindow, UsageWindowKind,
};
use crate::providers::{send_http, trimmed_secret};
use crate::time_parse::{clamp_percent, parse_number, parse_timestamp_secs};

pub const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

const SESSION_MINS: u64 = 5 * 60;
const WEEK_MINS: u64 = 7 * 24 * 60;
const MONTH_MINS: u64 = 30 * 24 * 60;

pub(crate) fn headers_for(token: &str, workspace_id: Option<&str>) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    headers.insert("OpenAI-Beta".to_owned(), "codex-1".to_owned());
    headers.insert("Originator".to_owned(), "Codex Desktop".to_owned());
    if let Some(id) = trimmed_secret(workspace_id) {
        headers.insert("Chatgpt-Account-Id".to_owned(), id.to_owned());
    }
    headers
}

pub(crate) async fn poll<H: Host>(
    host: &H,
    source: &UsageSourceConfig,
    now_secs: i64,
) -> UsageSourceSnapshot {
    let Some(token) = trimmed_secret(source.token.as_deref()) else {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::Unsupported,
            "Codex token is not configured.",
        );
    };
    let url = source
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(CODEX_USAGE_URL)
        .to_owned();
    let headers = headers_for(token, source.workspace_id.as_deref());
    let resp = match send_http(host, "GET", url, headers, None).await {
        Ok(resp) => resp,
        Err(_) => {
            return single_error(
                source,
                now_secs,
                UsageUnavailableReason::ProbeFailed,
                "Could not reach Codex usage endpoint.",
            );
        }
    };
    if !(200..300).contains(&resp.status) {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::ProbeFailed,
            &format!("Codex returned HTTP {}.", resp.status),
        );
    }
    match parse_codex_usage(
        &resp.body,
        source.id.clone(),
        source.label.clone(),
        source.plan.clone(),
        now_secs,
    ) {
        Ok(account) => UsageSourceSnapshot {
            source_id: source.id.clone(),
            label: source.label.clone(),
            kind: UsageProviderKind::Codex,
            checked_at: now_secs,
            accounts: vec![account],
            unread_providers: Vec::new(),
            error: None,
        },
        Err(msg) => single_error(source, now_secs, UsageUnavailableReason::ProbeFailed, &msg),
    }
}

pub(crate) fn parse_codex_usage(
    body: &str,
    account_id: String,
    label: String,
    fallback_plan: Option<String>,
    now_secs: i64,
) -> Result<UsageAccountSnapshot, String> {
    let root: Value = serde_json::from_str(body).map_err(|_| "Invalid Codex usage JSON.")?;
    let plan_raw = root
        .get("plan_type")
        .or_else(|| root.get("planType"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let plan = plan_raw.map(codex_plan_label).or(fallback_plan);
    let is_monthly_plan = matches!(plan_raw, Some("free" | "go"));
    let mut windows = Vec::new();
    let rate_limit = root.get("rate_limit").unwrap_or(&root);
    if let Some(primary) = rate_limit
        .get("primary_window")
        .or_else(|| rate_limit.get("primary"))
        .and_then(|w| {
            parse_codex_window(
                w,
                "primary",
                if is_monthly_plan {
                    MONTH_MINS
                } else {
                    SESSION_MINS
                },
            )
        })
    {
        windows.push(primary);
    }
    if let Some(secondary) = rate_limit
        .get("secondary_window")
        .or_else(|| rate_limit.get("secondary"))
        .and_then(|w| parse_codex_window(w, "secondary", WEEK_MINS))
    {
        windows.push(secondary);
    }
    if let Some(individual) = parse_individual_limit(&root) {
        windows.push(individual);
    }
    let mut snapshot = UsageAccountSnapshot {
        id: account_id,
        label,
        provider: UsageProviderKind::Codex,
        plan,
        email: None,
        checked_at: now_secs,
        windows,
        zero_spend_cap: false,
        unavailable: None,
    };
    snapshot.sort_windows();
    Ok(snapshot)
}

fn parse_codex_window(value: &Value, id: &str, fallback_mins: u64) -> Option<UsageWindow> {
    let used = parse_number(
        value
            .get("used_percent")
            .or_else(|| value.get("usedPercent")),
    )?;
    let duration_mins = value
        .get("limit_window_seconds")
        .and_then(Value::as_u64)
        .map(|s| s / 60)
        .or_else(|| value.get("windowDurationMins").and_then(Value::as_u64))
        .filter(|&m| m > 0)
        .unwrap_or(fallback_mins);
    let kind = kind_for_duration(duration_mins);
    let resets_at = parse_timestamp_secs(value.get("reset_at").or_else(|| value.get("resetsAt")));
    Some(UsageWindow {
        id: id.to_owned(),
        kind,
        label: label_for_kind(kind).to_owned(),
        used_percent: clamp_percent(used),
        resets_at,
        window_duration_mins: Some(duration_mins),
        model_ids: Vec::new(),
    })
}

fn parse_individual_limit(root: &Value) -> Option<UsageWindow> {
    let limit = root
        .get("individual_limit")
        .or_else(|| root.get("individualLimit"))?;
    let remaining = parse_number(
        limit
            .get("remaining_percent")
            .or_else(|| limit.get("remainingPercent")),
    )?;
    let resets_at = parse_timestamp_secs(limit.get("resets_at").or_else(|| limit.get("resetsAt")));
    Some(UsageWindow {
        id: "individual".to_owned(),
        kind: UsageWindowKind::Monthly,
        label: "Monthly credit limit".to_owned(),
        used_percent: clamp_percent(100.0 - remaining),
        resets_at,
        window_duration_mins: None,
        model_ids: Vec::new(),
    })
}

fn kind_for_duration(mins: u64) -> UsageWindowKind {
    if mins >= MONTH_MINS {
        UsageWindowKind::Monthly
    } else if mins >= WEEK_MINS {
        UsageWindowKind::Weekly
    } else {
        UsageWindowKind::Session
    }
}

fn label_for_kind(kind: UsageWindowKind) -> &'static str {
    match kind {
        UsageWindowKind::Session => "Session",
        UsageWindowKind::Weekly => "Weekly",
        UsageWindowKind::Monthly => "Monthly",
        UsageWindowKind::Other => "Usage",
    }
}

pub(crate) fn codex_plan_label(plan: &str) -> String {
    match plan.to_ascii_lowercase().as_str() {
        "plus" => "ChatGPT Plus".to_owned(),
        "pro" => "ChatGPT Pro".to_owned(),
        "team" | "business" => "ChatGPT Business".to_owned(),
        "enterprise" => "ChatGPT Enterprise".to_owned(),
        "free" => "ChatGPT Free".to_owned(),
        "go" => "ChatGPT Go".to_owned(),
        other => format!("ChatGPT {other}"),
    }
}

fn single_error(
    source: &UsageSourceConfig,
    now_secs: i64,
    reason: UsageUnavailableReason,
    message: &str,
) -> UsageSourceSnapshot {
    UsageSourceSnapshot {
        source_id: source.id.clone(),
        label: source.label.clone(),
        kind: UsageProviderKind::Codex,
        checked_at: now_secs,
        accounts: vec![UsageAccountSnapshot::unavailable(
            source.id.clone(),
            source.label.clone(),
            UsageProviderKind::Codex,
            now_secs,
            UsageUnavailable {
                reason,
                message: Some(message.to_owned()),
            },
        )],
        unread_providers: Vec::new(),
        error: Some(message.to_owned()),
    }
}
