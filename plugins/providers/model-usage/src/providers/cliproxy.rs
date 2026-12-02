use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::json;

use crate::host::Host;
use crate::model::{
    UsageAccountSnapshot, UsageProviderKind, UsageSourceConfig, UsageSourceSnapshot,
    UsageUnavailable, UsageUnavailableReason,
};
use crate::providers::{claude, codex, grok, is_http_url, send_http, trimmed_secret};

#[derive(Debug, Deserialize)]
struct AuthFilesRes {
    #[serde(default)]
    files: Vec<AuthFile>,
}

#[derive(Debug, Deserialize)]
struct AuthFile {
    id: String,
    auth_index: String,
    provider: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    id_token: Option<IdTokenMeta>,
}

#[derive(Debug, Deserialize)]
struct IdTokenMeta {
    #[serde(default)]
    chatgpt_account_id: Option<String>,
    #[serde(default)]
    chatgpt_plan_type: Option<String>,
    #[serde(default)]
    plan_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiCallRes {
    status_code: u16,
    body: String,
}

pub(crate) async fn poll<H: Host>(
    host: &H,
    source: &UsageSourceConfig,
    now_secs: i64,
) -> UsageSourceSnapshot {
    let Some(base) = source
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| is_http_url(s))
    else {
        return source_error(source, now_secs, "The hub URL is not valid.");
    };
    let Some(management_key) = trimmed_secret(source.token.as_deref().or(source.api_key.as_deref()))
    else {
        return source_error(source, now_secs, "No management key configured.");
    };
    let root_url = normalize_hub_base(base);
    let auth_files = match fetch_auth_files(host, &root_url, management_key).await {
        Ok(files) => files,
        Err(msg) => return source_error(source, now_secs, &msg),
    };
    let mut accounts = Vec::new();
    let mut unread = BTreeSet::new();
    for file in auth_files {
        if file.disabled {
            continue;
        }
        if !matches!(file.provider.as_str(), "codex" | "claude" | "xai") {
            let trimmed = file.provider.trim();
            if !trimmed.is_empty() {
                unread.insert(trimmed.to_owned());
            }
            continue;
        }
        let account = poll_hub_account(host, &root_url, management_key, &file, now_secs).await;
        accounts.push(account);
    }
    UsageSourceSnapshot {
        source_id: source.id.clone(),
        label: source.label.clone(),
        kind: UsageProviderKind::CliProxy,
        checked_at: now_secs,
        accounts,
        unread_providers: unread.into_iter().collect(),
        error: None,
    }
}

async fn fetch_auth_files<H: Host>(
    host: &H,
    root_url: &str,
    management_key: &str,
) -> Result<Vec<AuthFile>, String> {
    let url = format!("{root_url}v0/management/auth-files");
    let mut headers = BTreeMap::new();
    headers.insert(
        "Authorization".to_owned(),
        format!("Bearer {management_key}"),
    );
    let resp = send_http(host, "GET", url, headers, None)
        .await
        .map_err(|_| "The hub management request failed.".to_owned())?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("The hub answered with HTTP {}.", resp.status));
    }
    let parsed: AuthFilesRes = serde_json::from_str(&resp.body)
        .map_err(|_| "The hub could not list accounts.".to_owned())?;
    Ok(parsed.files)
}

async fn poll_hub_account<H: Host>(
    host: &H,
    root_url: &str,
    management_key: &str,
    file: &AuthFile,
    now_secs: i64,
) -> UsageAccountSnapshot {
    let provider = match file.provider.as_str() {
        "codex" => UsageProviderKind::Codex,
        "claude" => UsageProviderKind::Claude,
        _ => UsageProviderKind::Grok,
    };
    let label = file
        .email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&file.id)
        .to_owned();
    let (url, req_headers) = match provider {
        UsageProviderKind::Codex => {
            let workspace = file
                .id_token
                .as_ref()
                .and_then(|t| t.chatgpt_account_id.as_deref());
            (codex::CODEX_USAGE_URL, codex::headers_for("$TOKEN$", workspace))
        }
        UsageProviderKind::Claude => (claude::CLAUDE_USAGE_URL, claude::headers_for("$TOKEN$")),
        _ => (grok::GROK_USAGE_URL, grok::headers_for("$TOKEN$")),
    };
    let body = match hub_api_call(
        host,
        HubTarget {
            root_url,
            management_key,
            auth_index: &file.auth_index,
            target_url: url,
        },
        req_headers,
    )
    .await
    {
        Ok(body) => body,
        Err(msg) => return hub_account_error(file, label, provider, now_secs, msg),
    };
    let parsed = parse_hub_body(provider, file, &label, &body, now_secs);
    match parsed {
        Ok(mut snapshot) => {
            snapshot.email = file.email.clone();
            snapshot
        }
        Err(msg) => hub_account_error(file, label, provider, now_secs, msg),
    }
}

fn parse_hub_body(
    provider: UsageProviderKind,
    file: &AuthFile,
    label: &str,
    body: &str,
    now_secs: i64,
) -> Result<UsageAccountSnapshot, String> {
    match provider {
        UsageProviderKind::Codex => {
            let fallback_plan = file
                .id_token
                .as_ref()
                .and_then(|t| t.plan_type.as_deref().or(t.chatgpt_plan_type.as_deref()))
                .map(codex::codex_plan_label);
            codex::parse_codex_usage(
                body,
                file.id.clone(),
                label.to_owned(),
                fallback_plan,
                now_secs,
            )
        }
        UsageProviderKind::Claude => {
            claude::parse_claude_usage(body, file.id.clone(), label.to_owned(), None, now_secs)
        }
        _ => grok::parse_grok_usage(body, file.id.clone(), label.to_owned(), now_secs),
    }
}

struct HubTarget<'a> {
    root_url: &'a str,
    management_key: &'a str,
    auth_index: &'a str,
    target_url: &'a str,
}

async fn hub_api_call<H: Host>(
    host: &H,
    target: HubTarget<'_>,
    target_headers: BTreeMap<String, String>,
) -> Result<String, String> {
    let url = format!("{}v0/management/api-call", target.root_url);
    let mut headers = BTreeMap::new();
    headers.insert(
        "Authorization".to_owned(),
        format!("Bearer {}", target.management_key),
    );
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    let payload = json!({
        "auth_index": target.auth_index,
        "method": "GET",
        "url": target.target_url,
        "header": target_headers,
    });
    let resp = send_http(host, "POST", url, headers, Some(payload.to_string()))
        .await
        .map_err(|_| "The hub management request failed.".to_owned())?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("The hub answered with HTTP {}.", resp.status));
    }
    let parsed: ApiCallRes = serde_json::from_str(&resp.body)
        .map_err(|_| "The hub could not read this account's usage.".to_owned())?;
    if !(200..300).contains(&parsed.status_code) {
        return Err(format!(
            "The provider refused the hub request (HTTP {}).",
            parsed.status_code
        ));
    }
    Ok(parsed.body)
}

fn hub_account_error(
    file: &AuthFile,
    label: String,
    provider: UsageProviderKind,
    now_secs: i64,
    message: String,
) -> UsageAccountSnapshot {
    let mut snapshot = UsageAccountSnapshot::unavailable(
        file.id.clone(),
        label,
        provider,
        now_secs,
        UsageUnavailable {
            reason: UsageUnavailableReason::ProbeFailed,
            message: Some(message),
        },
    );
    snapshot.email = file.email.clone();
    snapshot
}

fn normalize_hub_base(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let stripped = trimmed
        .strip_suffix("/management.html")
        .or_else(|| trimmed.strip_suffix("/MANAGEMENT.HTML"))
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    format!("{stripped}/")
}

fn source_error(
    source: &UsageSourceConfig,
    now_secs: i64,
    message: &str,
) -> UsageSourceSnapshot {
    UsageSourceSnapshot {
        source_id: source.id.clone(),
        label: source.label.clone(),
        kind: UsageProviderKind::CliProxy,
        checked_at: now_secs,
        accounts: Vec::new(),
        unread_providers: Vec::new(),
        error: Some(message.to_owned()),
    }
}
