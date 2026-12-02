use std::collections::BTreeMap;

use serde_json::Value;

use crate::host::Host;
use crate::model::{
    UsageAccountSnapshot, UsageProviderKind, UsageSourceConfig, UsageSourceSnapshot,
    UsageUnavailable, UsageUnavailableReason, UsageWindow, UsageWindowKind,
};
use crate::providers::{send_http, trimmed_secret};
use crate::time_parse::{clamp_percent, parse_number, parse_timestamp_secs};

pub const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";

const GO_WINDOWS: [(&str, &str, UsageWindowKind, &str, Option<u64>); 3] = [
    (
        "rolling",
        "go_rolling",
        UsageWindowKind::Session,
        "Go · Session",
        Some(5 * 60),
    ),
    (
        "weekly",
        "go_weekly",
        UsageWindowKind::Weekly,
        "Go · Weekly",
        Some(7 * 24 * 60),
    ),
    (
        "monthly",
        "go_monthly",
        UsageWindowKind::Monthly,
        "Go · Monthly",
        None,
    ),
];

pub(crate) async fn poll_go<H: Host>(
    host: &H,
    source: &UsageSourceConfig,
    now_secs: i64,
) -> UsageSourceSnapshot {
    let Some(key) = trimmed_secret(source.api_key.as_deref().or(source.token.as_deref())) else {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::Unsupported,
            "OpenCode Go API key is not configured.",
        );
    };
    let url = source
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(OPENCODE_GO_USAGE_URL)
        .to_owned();
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {key}"));
    headers.insert("Accept".to_owned(), "application/json".to_owned());
    let resp = match send_http(host, "GET", url, headers, None).await {
        Ok(resp) => resp,
        Err(_) => {
            return single_error(
                source,
                now_secs,
                UsageUnavailableReason::ProbeFailed,
                "OpenCode Go could not read usage.",
            );
        }
    };
    if resp.status == 403 {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::Unsupported,
            "No active OpenCode Go subscription for this key.",
        );
    }
    if !(200..300).contains(&resp.status) {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::ProbeFailed,
            &format!("OpenCode Go returned HTTP {}.", resp.status),
        );
    }
    match parse_opencode_go_usage(&resp.body, source.id.clone(), source.label.clone(), now_secs) {
        Ok(account) => UsageSourceSnapshot {
            source_id: source.id.clone(),
            label: source.label.clone(),
            kind: UsageProviderKind::OpenCodeGo,
            checked_at: now_secs,
            accounts: vec![account],
            unread_providers: Vec::new(),
            error: None,
        },
        Err(msg) => single_error(source, now_secs, UsageUnavailableReason::ProbeFailed, &msg),
    }
}

pub(crate) fn parse_opencode_go_usage(
    body: &str,
    account_id: String,
    label: String,
    now_secs: i64,
) -> Result<UsageAccountSnapshot, String> {
    let root: Value = serde_json::from_str(body).map_err(|_| "Invalid OpenCode Go usage JSON.")?;
    let usage = root
        .get("usage")
        .ok_or("Missing usage field in OpenCode Go response.")?;
    let mut windows = Vec::new();
    collect_go_windows(usage, &mut windows);
    let mut snapshot = UsageAccountSnapshot {
        id: account_id,
        label,
        provider: UsageProviderKind::OpenCodeGo,
        plan: Some("OpenCode Go".to_owned()),
        email: None,
        checked_at: now_secs,
        windows,
        zero_spend_cap: false,
        unavailable: None,
    };
    snapshot.sort_windows();
    Ok(snapshot)
}

pub(crate) async fn poll_workspace<H: Host>(
    host: &H,
    source: &UsageSourceConfig,
    now_secs: i64,
) -> UsageSourceSnapshot {
    let Some(url) = workspace_url(source) else {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::Unsupported,
            "OpenCode workspace endpoint is not configured.",
        );
    };
    let mut headers = BTreeMap::new();
    headers.insert("Accept".to_owned(), "application/json".to_owned());
    if let Some(token) = trimmed_secret(source.token.as_deref()) {
        headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    }
    let resp = match send_http(host, "GET", url, headers, None).await {
        Ok(resp) => resp,
        Err(_) => {
            return single_error(
                source,
                now_secs,
                UsageUnavailableReason::ProbeFailed,
                "OpenCode could not read workspace usage.",
            );
        }
    };
    if resp.status == 404 || resp.status == 405 {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::Unsupported,
            "OpenCode server does not support usage limits.",
        );
    }
    if !(200..300).contains(&resp.status) {
        let detail = workspace_error_message(&resp.body);
        return single_error(source, now_secs, UsageUnavailableReason::ProbeFailed, &detail);
    }
    match parse_workspace_usage(&resp.body, source.id.clone(), source.label.clone(), now_secs) {
        Ok(account) => UsageSourceSnapshot {
            source_id: source.id.clone(),
            label: source.label.clone(),
            kind: UsageProviderKind::OpenCodeWorkspace,
            checked_at: now_secs,
            accounts: vec![account],
            unread_providers: Vec::new(),
            error: None,
        },
        Err(msg) => single_error(source, now_secs, UsageUnavailableReason::ProbeFailed, &msg),
    }
}

pub(crate) fn parse_workspace_usage(
    body: &str,
    account_id: String,
    label: String,
    now_secs: i64,
) -> Result<UsageAccountSnapshot, String> {
    let root: Value =
        serde_json::from_str(body).map_err(|_| "Invalid OpenCode workspace usage JSON.")?;
    let Some(data) = root.get("data").and_then(Value::as_object) else {
        return Ok(unsupported_workspace(account_id, label, now_secs));
    };
    let mut windows = Vec::new();
    if let Some(go) = data.get("go") {
        collect_go_windows(go, &mut windows);
    }
    if let Some(budgets) = data.get("budgets").and_then(Value::as_array) {
        for budget in budgets {
            append_budget_windows(budget, &mut windows);
        }
    }
    if windows.is_empty() {
        return Ok(unsupported_workspace(account_id, label, now_secs));
    }
    let workspace_name = data
        .get("workspace")
        .and_then(|w| w.get("name").or_else(|| w.get("id")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut snapshot = UsageAccountSnapshot {
        id: account_id,
        label,
        provider: UsageProviderKind::OpenCodeWorkspace,
        plan: workspace_name,
        email: None,
        checked_at: now_secs,
        windows,
        zero_spend_cap: false,
        unavailable: None,
    };
    snapshot.sort_windows();
    Ok(snapshot)
}

fn collect_go_windows(parent: &Value, windows: &mut Vec<UsageWindow>) {
    for (field, id, kind, title, duration_mins) in GO_WINDOWS {
        let Some(meter) = parent.get(field) else {
            continue;
        };
        let limited = meter.get("status").and_then(Value::as_str) == Some("rate-limited")
            || meter.get("limited").and_then(Value::as_bool) == Some(true);
        let used = if limited {
            100.0
        } else {
            let Some(p) = parse_number(meter.get("percent")) else {
                continue;
            };
            clamp_percent(p)
        };
        windows.push(UsageWindow {
            id: id.to_owned(),
            kind,
            label: title.to_owned(),
            used_percent: used,
            resets_at: parse_timestamp_secs(meter.get("resetsAt")),
            window_duration_mins: duration_mins,
            model_ids: Vec::new(),
        });
    }
}

fn append_budget_windows(budget: &Value, windows: &mut Vec<UsageWindow>) {
    let Some(id) = budget.get("id").and_then(Value::as_str) else {
        return;
    };
    let (Some(limit), Some(spent)) = (
        parse_number(budget.get("limit")),
        parse_number(budget.get("spent")),
    ) else {
        return;
    };
    let shared = budget.get("shared").and_then(Value::as_bool) == Some(true)
        || budget.get("scope").and_then(Value::as_str) == Some("combined");
    let scope = if shared { "Shared" } else { "Individual" };
    let per_model = budget.get("per").and_then(Value::as_str) == Some("model");
    let coverage = budget
        .get("coverage")
        .and_then(Value::as_str)
        .unwrap_or("all");
    let resets_at = parse_timestamp_secs(budget.get("resetsAt"));
    let models = budget
        .get("models")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if per_model
        && coverage == "models"
        && !models.is_empty()
        && models.iter().all(|m| parse_number(m.get("spent")).is_some())
    {
        append_per_model_budgets(
            BudgetMeta {
                id,
                scope,
                limit,
                resets_at,
            },
            models,
            windows,
        );
        return;
    }
    let covered = covered_label(coverage, models);
    let suffix = if per_model { " · Most used model" } else { "" };
    let model_ids = if !per_model && coverage == "models" {
        collect_model_ids(models)
    } else {
        Vec::new()
    };
    windows.push(UsageWindow {
        id: format!("budget_{id}"),
        kind: UsageWindowKind::Other,
        label: format!("Console · {scope} · {covered}{suffix}"),
        used_percent: budget_percent(spent, limit),
        resets_at,
        window_duration_mins: None,
        model_ids,
    });
}

struct BudgetMeta<'a> {
    id: &'a str,
    scope: &'a str,
    limit: f64,
    resets_at: Option<i64>,
}

fn append_per_model_budgets(meta: BudgetMeta<'_>, models: &[Value], windows: &mut Vec<UsageWindow>) {
    for model in models {
        let pid = model.get("providerID").and_then(Value::as_str).unwrap_or("");
        let mid = model.get("modelID").and_then(Value::as_str).unwrap_or("");
        let name = model.get("name").and_then(Value::as_str).unwrap_or(mid);
        let m_spent = parse_number(model.get("spent")).unwrap_or(0.0);
        windows.push(UsageWindow {
            id: format!("budget_{}_{pid}_{mid}", meta.id),
            kind: UsageWindowKind::Other,
            label: format!("Console · {} · {name}", meta.scope),
            used_percent: budget_percent(m_spent, meta.limit),
            resets_at: meta.resets_at,
            window_duration_mins: None,
            model_ids: vec![format!("{pid}/{mid}")],
        });
    }
}

fn covered_label(coverage: &str, models: &[Value]) -> String {
    if coverage == "all" {
        return "All spend".to_owned();
    }
    let names: Vec<&str> = models
        .iter()
        .filter_map(|m| m.get("name").and_then(Value::as_str))
        .collect();
    if names.is_empty() {
        "Models".to_owned()
    } else {
        names.join(", ")
    }
}

fn collect_model_ids(models: &[Value]) -> Vec<String> {
    models
        .iter()
        .filter_map(|m| {
            let p = m.get("providerID").and_then(Value::as_str)?;
            let id = m.get("modelID").and_then(Value::as_str)?;
            Some(format!("{p}/{id}"))
        })
        .collect()
}

fn workspace_url(source: &UsageSourceConfig) -> Option<String> {
    let base = source
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let mut url = format!("{}/api/experimental/usage/limits", base.trim_end_matches('/'));
    if let Some(dir) = trimmed_secret(source.directory.as_deref()) {
        url.push_str("?location[directory]=");
        url.push_str(&percent_encode(dir));
    }
    Some(url)
}

fn workspace_error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_owned)
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "OpenCode could not read workspace usage.".to_owned())
}

fn unsupported_workspace(
    account_id: String,
    label: String,
    now_secs: i64,
) -> UsageAccountSnapshot {
    UsageAccountSnapshot::unavailable(
        account_id,
        label,
        UsageProviderKind::OpenCodeWorkspace,
        now_secs,
        UsageUnavailable {
            reason: UsageUnavailableReason::Unsupported,
            message: None,
        },
    )
}

fn budget_percent(spent: f64, limit: f64) -> f64 {
    if limit <= 0.0 {
        100.0
    } else {
        clamp_percent((spent / limit) * 100.0)
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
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
        kind: source.kind,
        checked_at: now_secs,
        accounts: vec![UsageAccountSnapshot::unavailable(
            source.id.clone(),
            source.label.clone(),
            source.kind,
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
