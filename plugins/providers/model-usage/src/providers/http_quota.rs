use std::collections::BTreeMap;

use serde::Deserialize;

use crate::host::Host;
use crate::model::{
    UsageAccountSnapshot, UsageProviderKind, UsageSourceConfig, UsageSourceSnapshot, UsageWindow,
    UsageWindowKind,
};
use crate::providers::{is_http_url, send_http, trimmed_secret};
use crate::time_parse::{clamp_percent, parse_rfc3339_secs};

#[derive(Debug, Deserialize)]
struct HttpQuotaResponse {
    version: u32,
    accounts: Vec<HttpQuotaAccount>,
}

#[derive(Debug, Deserialize)]
struct HttpQuotaAccount {
    id: String,
    label: String,
    #[serde(default)]
    windows: Vec<HttpQuotaWindow>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HttpQuotaWindow {
    id: String,
    kind: UsageWindowKind,
    label: String,
    used_percent: f64,
    #[serde(default)]
    resets_at: Option<String>,
}

pub(crate) async fn poll<H: Host>(
    host: &H,
    source: &UsageSourceConfig,
    now_secs: i64,
) -> UsageSourceSnapshot {
    let Some(url) = source
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| is_http_url(s))
    else {
        return source_error(source, now_secs, "Invalid HTTP quota source URL.");
    };
    let mut headers = BTreeMap::new();
    headers.insert("Accept".to_owned(), "application/json".to_owned());
    if let Some(token) = trimmed_secret(source.token.as_deref().or(source.api_key.as_deref())) {
        headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    }
    let resp = match send_http(host, "GET", url.to_owned(), headers, None).await {
        Ok(resp) => resp,
        Err(_) => {
            return source_error(source, now_secs, "Could not read the HTTP quota source.");
        }
    };
    if !(200..300).contains(&resp.status) {
        return source_error(
            source,
            now_secs,
            &format!("HTTP quota source returned HTTP {}.", resp.status),
        );
    }
    match parse_http_quota(&resp.body, now_secs) {
        Ok(accounts) => UsageSourceSnapshot {
            source_id: source.id.clone(),
            label: source.label.clone(),
            kind: UsageProviderKind::Http,
            checked_at: now_secs,
            accounts,
            unread_providers: Vec::new(),
            error: None,
        },
        Err(msg) => source_error(source, now_secs, &msg),
    }
}

pub(crate) fn parse_http_quota(
    body: &str,
    now_secs: i64,
) -> Result<Vec<UsageAccountSnapshot>, String> {
    let parsed: HttpQuotaResponse = serde_json::from_str(body)
        .map_err(|_| "Could not decode HTTP quota source response.".to_owned())?;
    if parsed.version != 1 {
        return Err(format!("Unsupported HTTP quota version {}.", parsed.version));
    }
    let mut out = Vec::with_capacity(parsed.accounts.len());
    for account in parsed.accounts {
        let mut windows: Vec<UsageWindow> = account
            .windows
            .into_iter()
            .map(|w| UsageWindow {
                id: w.id,
                kind: w.kind,
                label: w.label,
                used_percent: clamp_percent(w.used_percent),
                resets_at: w.resets_at.as_deref().and_then(parse_rfc3339_secs),
                window_duration_mins: None,
                model_ids: Vec::new(),
            })
            .collect();
        windows.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.id.cmp(&b.id)));
        out.push(UsageAccountSnapshot {
            id: account.id,
            label: account.label,
            provider: UsageProviderKind::Http,
            plan: None,
            email: None,
            checked_at: now_secs,
            windows,
            zero_spend_cap: false,
            unavailable: None,
        });
    }
    Ok(out)
}

fn source_error(
    source: &UsageSourceConfig,
    now_secs: i64,
    message: &str,
) -> UsageSourceSnapshot {
    UsageSourceSnapshot {
        source_id: source.id.clone(),
        label: source.label.clone(),
        kind: UsageProviderKind::Http,
        checked_at: now_secs,
        accounts: Vec::new(),
        unread_providers: Vec::new(),
        error: Some(message.to_owned()),
    }
}
