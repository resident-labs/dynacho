use std::collections::BTreeMap;

use serde_json::Value;

use crate::host::Host;
use crate::model::{
    UsageAccountSnapshot, UsageProviderKind, UsageSourceConfig, UsageSourceSnapshot,
    UsageUnavailable, UsageUnavailableReason, UsageWindow, UsageWindowKind,
};
use crate::providers::{send_http, trimmed_secret};
use crate::time_parse::{clamp_percent, parse_number, parse_timestamp_secs};

pub const DEFAULT_CURSOR_API_ENDPOINT: &str = "https://api2.cursor.sh";

const CURSOR_WINDOWS: [(&str, &str); 3] = [
    ("totalPercentUsed", "Overall"),
    ("autoPercentUsed", "Cursor Models"),
    ("apiPercentUsed", "Other Models"),
];

pub(crate) async fn poll<H: Host>(
    host: &H,
    source: &UsageSourceConfig,
    now_secs: i64,
) -> UsageSourceSnapshot {
    let endpoint = source
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_CURSOR_API_ENDPOINT)
        .trim_end_matches('/');
    let token = match resolve_cursor_token(host, source, endpoint).await {
        Ok(Some(token)) => token,
        Ok(None) => {
            return single_error(
                source,
                now_secs,
                UsageUnavailableReason::Unsupported,
                "Cursor token or API key is not configured.",
            );
        }
        Err((reason, msg)) => return single_error(source, now_secs, reason, &msg),
    };
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    headers.insert("connect-protocol-version".to_owned(), "1".to_owned());
    headers.insert("x-cursor-client-type".to_owned(), "cli".to_owned());
    let url = format!("{endpoint}/aiserver.v1.DashboardService/GetCurrentPeriodUsage");
    let resp = match send_http(host, "POST", url, headers, Some("{}".to_owned())).await {
        Ok(resp) => resp,
        Err(_) => {
            return single_error(
                source,
                now_secs,
                UsageUnavailableReason::ProbeFailed,
                "Cursor could not read usage limits.",
            );
        }
    };
    if !(200..300).contains(&resp.status) {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::ProbeFailed,
            &format!("Cursor returned HTTP {}.", resp.status),
        );
    }
    match parse_cursor_usage(&resp.body, source.id.clone(), source.label.clone(), now_secs) {
        Ok(account) => UsageSourceSnapshot {
            source_id: source.id.clone(),
            label: source.label.clone(),
            kind: UsageProviderKind::Cursor,
            checked_at: now_secs,
            accounts: vec![account],
            unread_providers: Vec::new(),
            error: None,
        },
        Err(msg) => single_error(source, now_secs, UsageUnavailableReason::ProbeFailed, &msg),
    }
}

async fn resolve_cursor_token<H: Host>(
    host: &H,
    source: &UsageSourceConfig,
    endpoint: &str,
) -> Result<Option<String>, (UsageUnavailableReason, String)> {
    if let Some(token) = trimmed_secret(source.token.as_deref()) {
        return Ok(Some(token.to_owned()));
    }
    let Some(api_key) = trimmed_secret(source.api_key.as_deref()) else {
        return Ok(None);
    };
    if endpoint != DEFAULT_CURSOR_API_ENDPOINT {
        return Err((
            UsageUnavailableReason::Unsupported,
            "Cursor usage for an API key requires the default Cursor endpoint.".to_owned(),
        ));
    }
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    let url = format!("{DEFAULT_CURSOR_API_ENDPOINT}/auth/exchange_user_api_key");
    let resp = send_http(host, "POST", url, headers, Some("{}".to_owned()))
        .await
        .map_err(|_| {
            (
                UsageUnavailableReason::ProbeFailed,
                "Cursor could not exchange API key.".to_owned(),
            )
        })?;
    if !(200..300).contains(&resp.status) {
        return Err((
            UsageUnavailableReason::ProbeFailed,
            format!("Cursor API key exchange returned HTTP {}.", resp.status),
        ));
    }
    let body: Value = serde_json::from_str(&resp.body).map_err(|_| {
        (
            UsageUnavailableReason::ProbeFailed,
            "Invalid Cursor API key exchange response.".to_owned(),
        )
    })?;
    let token = body
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            (
                UsageUnavailableReason::ProbeFailed,
                "Cursor API key exchange returned no accessToken.".to_owned(),
            )
        })?;
    Ok(Some(token.to_owned()))
}

pub(crate) fn parse_cursor_usage(
    body: &str,
    account_id: String,
    label: String,
    now_secs: i64,
) -> Result<UsageAccountSnapshot, String> {
    let root: Value = serde_json::from_str(body).map_err(|_| "Invalid Cursor usage JSON.")?;
    let cycle_start = parse_timestamp_secs(root.get("billingCycleStart"));
    let cycle_end = parse_timestamp_secs(root.get("billingCycleEnd"));
    let duration_mins = match (cycle_start, cycle_end) {
        (Some(start), Some(end)) if end > start => Some(((end - start + 30) / 60) as u64),
        _ => None,
    };
    let mut windows = Vec::new();
    if let Some(plan_usage) = root.get("planUsage") {
        for (id, title) in CURSOR_WINDOWS {
            let Some(used) = parse_number(plan_usage.get(id)) else {
                continue;
            };
            windows.push(UsageWindow {
                id: id.to_owned(),
                kind: UsageWindowKind::Monthly,
                label: title.to_owned(),
                used_percent: clamp_percent(used),
                resets_at: cycle_end,
                window_duration_mins: duration_mins,
                model_ids: Vec::new(),
            });
        }
    }
    if windows.is_empty() {
        return Ok(UsageAccountSnapshot::unavailable(
            account_id,
            label,
            UsageProviderKind::Cursor,
            now_secs,
            UsageUnavailable {
                reason: UsageUnavailableReason::Unsupported,
                message: None,
            },
        ));
    }
    Ok(UsageAccountSnapshot {
        id: account_id,
        label,
        provider: UsageProviderKind::Cursor,
        plan: None,
        email: None,
        checked_at: now_secs,
        windows,
        zero_spend_cap: false,
        unavailable: None,
    })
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
        kind: UsageProviderKind::Cursor,
        checked_at: now_secs,
        accounts: vec![UsageAccountSnapshot::unavailable(
            source.id.clone(),
            source.label.clone(),
            UsageProviderKind::Cursor,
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
