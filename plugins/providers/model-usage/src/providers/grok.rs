use std::collections::BTreeMap;

use serde_json::Value;

use crate::host::Host;
use crate::model::{
    UsageAccountSnapshot, UsageProviderKind, UsageSourceConfig, UsageSourceSnapshot,
    UsageUnavailable, UsageUnavailableReason, UsageWindow, UsageWindowKind,
};
use crate::providers::{send_http, trimmed_secret};
use crate::time_parse::{clamp_percent, parse_number, parse_rfc3339_secs};

pub const GROK_USAGE_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
pub const GROK_CLI_VERSION: &str = "1.0.77";

pub(crate) fn headers_for(token: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    headers.insert("x-xai-token-auth".to_owned(), "xai-grok-cli".to_owned());
    headers.insert(
        "x-grok-client-version".to_owned(),
        GROK_CLI_VERSION.to_owned(),
    );
    headers.insert(
        "User-Agent".to_owned(),
        format!("grok-cli/{GROK_CLI_VERSION}"),
    );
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
            "Grok token is not configured.",
        );
    };
    let url = source
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(GROK_USAGE_URL)
        .to_owned();
    let resp = match send_http(host, "GET", url, headers_for(token), None).await {
        Ok(resp) => resp,
        Err(_) => {
            return single_error(
                source,
                now_secs,
                UsageUnavailableReason::ProbeFailed,
                "Could not reach Grok usage endpoint.",
            );
        }
    };
    if !(200..300).contains(&resp.status) {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::ProbeFailed,
            &format!("Grok returned HTTP {}.", resp.status),
        );
    }
    match parse_grok_usage(&resp.body, source.id.clone(), source.label.clone(), now_secs) {
        Ok(account) => UsageSourceSnapshot {
            source_id: source.id.clone(),
            label: source.label.clone(),
            kind: UsageProviderKind::Grok,
            checked_at: now_secs,
            accounts: vec![account],
            unread_providers: Vec::new(),
            error: None,
        },
        Err(msg) => single_error(source, now_secs, UsageUnavailableReason::ProbeFailed, &msg),
    }
}

pub(crate) fn parse_grok_usage(
    body: &str,
    account_id: String,
    label: String,
    now_secs: i64,
) -> Result<UsageAccountSnapshot, String> {
    let root: Value = serde_json::from_str(body).map_err(|_| "Invalid Grok usage JSON.")?;
    let config = root.get("config");
    let period = config.and_then(|c| c.get("currentPeriod"));
    let period_type = period
        .and_then(|p| p.get("type"))
        .and_then(Value::as_str)
        .map(|t| t.strip_prefix("USAGE_PERIOD_TYPE_").unwrap_or(t));
    let kind = match period_type {
        Some("WEEKLY") => UsageWindowKind::Weekly,
        Some("MONTHLY") => UsageWindowKind::Monthly,
        _ => UsageWindowKind::Other,
    };
    let start = period
        .and_then(|p| p.get("start"))
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_secs);
    let end = period
        .and_then(|p| p.get("end"))
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_secs);
    let duration_mins = match (start, end) {
        (Some(s), Some(e)) if e > s => Some(((e - s + 30) / 60) as u64),
        _ => None,
    };
    let used_percent = parse_number(config.and_then(|c| c.get("creditUsagePercent"))).or_else(|| {
        let known_period = matches!(kind, UsageWindowKind::Weekly | UsageWindowKind::Monthly);
        if known_period && duration_mins.is_some() {
            Some(0.0)
        } else {
            None
        }
    });
    let windows = match used_percent {
        Some(percent) => vec![UsageWindow {
            id: "subscription".to_owned(),
            kind,
            label: match kind {
                UsageWindowKind::Weekly => "Weekly",
                UsageWindowKind::Monthly => "Monthly",
                _ => "Subscription",
            }
            .to_owned(),
            used_percent: clamp_percent(percent),
            resets_at: end,
            window_duration_mins: duration_mins,
            model_ids: Vec::new(),
        }],
        None => Vec::new(),
    };
    Ok(UsageAccountSnapshot {
        id: account_id,
        label,
        provider: UsageProviderKind::Grok,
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
        kind: UsageProviderKind::Grok,
        checked_at: now_secs,
        accounts: vec![UsageAccountSnapshot::unavailable(
            source.id.clone(),
            source.label.clone(),
            UsageProviderKind::Grok,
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
