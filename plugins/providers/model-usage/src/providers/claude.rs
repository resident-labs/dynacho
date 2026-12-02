use std::collections::BTreeMap;

use serde_json::Value;

use crate::host::Host;
use crate::model::{
    UsageAccountSnapshot, UsageProviderKind, UsageSourceConfig, UsageSourceSnapshot,
    UsageUnavailable, UsageUnavailableReason, UsageWindow, UsageWindowKind,
};
use crate::providers::{send_http, trimmed_secret};
use crate::time_parse::{clamp_percent, parse_number, parse_timestamp_secs};

pub const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const CLAUDE_BETA_HEADER: &str = "oauth-2025-04-20";
pub const CLAUDE_USER_AGENT: &str = "claude-code/2.1.273";

const SESSION_MINS: u64 = 5 * 60;
const WEEK_MINS: u64 = 7 * 24 * 60;

pub(crate) fn headers_for(token: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    headers.insert("anthropic-beta".to_owned(), CLAUDE_BETA_HEADER.to_owned());
    headers.insert("User-Agent".to_owned(), CLAUDE_USER_AGENT.to_owned());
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
            "Claude OAuth token is not configured.",
        );
    };
    let url = source
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(CLAUDE_USAGE_URL)
        .to_owned();
    let resp = match send_http(host, "GET", url, headers_for(token), None).await {
        Ok(resp) => resp,
        Err(_) => {
            return single_error(
                source,
                now_secs,
                UsageUnavailableReason::ProbeFailed,
                "Could not reach Claude usage endpoint.",
            );
        }
    };
    if !(200..300).contains(&resp.status) {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::ProbeFailed,
            &format!("Claude returned HTTP {}.", resp.status),
        );
    }
    match parse_claude_usage(
        &resp.body,
        source.id.clone(),
        source.label.clone(),
        source.plan.clone(),
        now_secs,
    ) {
        Ok(account) => UsageSourceSnapshot {
            source_id: source.id.clone(),
            label: source.label.clone(),
            kind: UsageProviderKind::Claude,
            checked_at: now_secs,
            accounts: vec![account],
            unread_providers: Vec::new(),
            error: None,
        },
        Err(msg) => single_error(source, now_secs, UsageUnavailableReason::ProbeFailed, &msg),
    }
}

pub(crate) fn parse_claude_usage(
    body: &str,
    account_id: String,
    label: String,
    plan: Option<String>,
    now_secs: i64,
) -> Result<UsageAccountSnapshot, String> {
    let root: Value = serde_json::from_str(body).map_err(|_| "Invalid Claude usage JSON.")?;
    let mut windows = Vec::new();
    if let Some(win) = parse_standard_window(
        root.get("five_hour"),
        "five_hour",
        UsageWindowKind::Session,
        "Session",
        SESSION_MINS,
    ) {
        windows.push(win);
    }
    if let Some(win) = parse_standard_window(
        root.get("seven_day"),
        "seven_day",
        UsageWindowKind::Weekly,
        "Weekly",
        WEEK_MINS,
    ) {
        windows.push(win);
    }
    collect_scoped_windows(&root, &mut windows);
    if let Some(spend_percent) = read_spend_percent(&root) {
        windows.push(UsageWindow {
            id: "monthly_spend".to_owned(),
            kind: UsageWindowKind::Monthly,
            label: "Monthly spend".to_owned(),
            used_percent: spend_percent,
            resets_at: None,
            window_duration_mins: None,
            model_ids: Vec::new(),
        });
    }
    let zero_spend_cap = root
        .get("extra_usage")
        .is_some_and(|extra| {
            extra.get("is_enabled").and_then(Value::as_bool) == Some(true)
                && extra.get("monthly_limit").and_then(Value::as_f64) == Some(0.0)
        });
    let mut snapshot = UsageAccountSnapshot {
        id: account_id,
        label,
        provider: UsageProviderKind::Claude,
        plan: plan.or_else(|| Some("Claude Subscription".to_owned())),
        email: None,
        checked_at: now_secs,
        windows,
        zero_spend_cap,
        unavailable: None,
    };
    snapshot.sort_windows();
    Ok(snapshot)
}

fn parse_standard_window(
    value: Option<&Value>,
    id: &str,
    kind: UsageWindowKind,
    label: &str,
    duration_mins: u64,
) -> Option<UsageWindow> {
    let obj = value?.as_object()?;
    let used = parse_number(obj.get("utilization"))?;
    let resets_at = parse_timestamp_secs(obj.get("resets_at"));
    Some(UsageWindow {
        id: id.to_owned(),
        kind,
        label: label.to_owned(),
        used_percent: clamp_percent(used),
        resets_at,
        window_duration_mins: Some(duration_mins),
        model_ids: Vec::new(),
    })
}

fn collect_scoped_windows(root: &Value, windows: &mut Vec<UsageWindow>) {
    if let Some(items) = root.get("model_scoped").and_then(Value::as_array) {
        for item in items {
            let Some(name) = item.get("display_name").and_then(Value::as_str) else {
                continue;
            };
            let Some(used) = parse_number(item.get("utilization")) else {
                continue;
            };
            windows.push(scoped_window(
                name,
                used,
                parse_timestamp_secs(item.get("resets_at")),
            ));
        }
    }
    if let Some(items) = root.get("limits").and_then(Value::as_array) {
        for item in items {
            if item.get("kind").and_then(Value::as_str) != Some("weekly_scoped") {
                continue;
            }
            let Some(name) = item
                .get("scope")
                .and_then(|s| s.get("model"))
                .and_then(|m| m.get("display_name"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(used) = parse_number(item.get("percent")) else {
                continue;
            };
            windows.push(scoped_window(
                name,
                used,
                parse_timestamp_secs(item.get("resets_at")),
            ));
        }
    }
}

fn scoped_window(display_name: &str, used: f64, resets_at: Option<i64>) -> UsageWindow {
    let token: String = display_name
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let trimmed = token.trim_matches('_');
    UsageWindow {
        id: format!("seven_day_{trimmed}"),
        kind: UsageWindowKind::Weekly,
        label: format!("Weekly · {display_name}"),
        used_percent: clamp_percent(used),
        resets_at,
        window_duration_mins: Some(WEEK_MINS),
        model_ids: Vec::new(),
    }
}

fn read_spend_percent(root: &Value) -> Option<f64> {
    if let Some(percent) = read_spend_budget(root.get("spend")) {
        return Some(percent);
    }
    let extra = root.get("extra_usage")?.as_object()?;
    if extra.get("is_enabled").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let used = parse_number(extra.get("used_credits"));
    let limit = parse_number(extra.get("monthly_limit"));
    if let (Some(u), Some(l)) = (used, limit)
        && u >= 0.0
        && l > 0.0
    {
        return Some(clamp_percent((u / l) * 100.0));
    }
    parse_number(extra.get("utilization"))
        .filter(|&v| v >= 0.0)
        .map(clamp_percent)
}

fn read_spend_budget(spend: Option<&Value>) -> Option<f64> {
    let obj = spend?.as_object()?;
    if obj.get("enabled").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let used = obj.get("used")?.as_object()?;
    let limit = obj.get("limit")?.as_object()?;
    let used_currency = used.get("currency").and_then(Value::as_str)?.trim();
    let limit_currency = limit.get("currency").and_then(Value::as_str)?.trim();
    if used_currency.is_empty() || used_currency != limit_currency {
        return None;
    }
    let used_exp = used.get("exponent").and_then(Value::as_u64)?;
    let limit_exp = limit.get("exponent").and_then(Value::as_u64)?;
    if used_exp != limit_exp {
        return None;
    }
    let used_minor = parse_number(used.get("amount_minor"))?;
    let limit_minor = parse_number(limit.get("amount_minor"))?;
    if used_minor < 0.0 || limit_minor <= 0.0 {
        return None;
    }
    Some(clamp_percent((used_minor / limit_minor) * 100.0))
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
        kind: UsageProviderKind::Claude,
        checked_at: now_secs,
        accounts: vec![UsageAccountSnapshot::unavailable(
            source.id.clone(),
            source.label.clone(),
            UsageProviderKind::Claude,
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
