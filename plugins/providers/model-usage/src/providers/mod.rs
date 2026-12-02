pub(crate) mod claude;
pub(crate) mod cliproxy;
pub(crate) mod codex;
pub(crate) mod cursor;
pub(crate) mod grok;
pub(crate) mod http_quota;
pub(crate) mod mistral_vibe;
pub(crate) mod opencode;

use std::collections::BTreeMap;

use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;

use crate::host::{Host, HostError, call_json};
use crate::manifest::MAX_HTTP_BODY_BYTES;
use crate::model::{
    UsageAccountSnapshot, UsageProviderKind, UsageSourceConfig, UsageSourceSnapshot,
    UsageUnavailable, UsageUnavailableReason,
};

pub(crate) async fn poll_source<H: Host>(
    host: &H,
    source: &UsageSourceConfig,
    now_secs: i64,
) -> UsageSourceSnapshot {
    match source.kind {
        UsageProviderKind::Codex => codex::poll(host, source, now_secs).await,
        UsageProviderKind::Claude => claude::poll(host, source, now_secs).await,
        UsageProviderKind::OpenCodeGo => opencode::poll_go(host, source, now_secs).await,
        UsageProviderKind::OpenCodeWorkspace => {
            opencode::poll_workspace(host, source, now_secs).await
        }
        UsageProviderKind::Grok => grok::poll(host, source, now_secs).await,
        UsageProviderKind::Cursor => cursor::poll(host, source, now_secs).await,
        UsageProviderKind::CliProxy => cliproxy::poll(host, source, now_secs).await,
        UsageProviderKind::MistralVibe => mistral_vibe::poll(host, source, now_secs).await,
        UsageProviderKind::Http => http_quota::poll(host, source, now_secs).await,
    }
}

pub(crate) async fn send_http<H: Host>(
    host: &H,
    method: &str,
    url: String,
    headers: BTreeMap<String, String>,
    body: Option<String>,
) -> Result<HttpResponse, HostError> {
    let req = HttpRequest {
        method: method.to_owned(),
        url,
        headers,
        body,
    };
    let resp: HttpResponse = call_json(host, services::HTTP, "request", &req).await?;
    if resp.body.len() > MAX_HTTP_BODY_BYTES {
        return Err(HostError::new(
            "response_too_large",
            "usage response exceeded 1 MiB limit",
        ));
    }
    Ok(resp)
}

pub(crate) fn trimmed_secret(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

pub(crate) fn is_http_url(url: &str) -> bool {
    let trimmed = url.trim();
    (trimmed.starts_with("https://") || trimmed.starts_with("http://")) && !trimmed.contains('@')
}

pub(crate) fn single_error(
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
