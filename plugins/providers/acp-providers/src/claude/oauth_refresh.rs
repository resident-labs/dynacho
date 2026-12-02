use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::claude::config::write_atomic_private;

pub const CLAUDE_OAUTH_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const CLAUDE_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const CLAUDE_OAUTH_SCOPE: &str =
    "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
pub const REFRESH_MARGIN_MS: i64 = 5 * 60 * 1000;
pub const BASE_BACKOFF_SECS: i64 = 30;
pub const MAX_BACKOFF_SECS: i64 = 3600;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const USER_AGENT: &str = "claude-code/2.1.321";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClaudeOAuthInfo {
    pub access_token: String,
    pub plan: Option<String>,
}

#[derive(Debug, Clone)]
struct ParsedCredentials {
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: Option<i64>,
    plan: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct BackoffEntry {
    failures: u32,
    next_allowed_secs: i64,
}

#[derive(Debug)]
struct TokenRefreshRes {
    access_token: String,
    refresh_token: Option<String>,
    expires_in_secs: Option<i64>,
}

pub struct ClaudeRefreshTracker {
    token_url: String,
    locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    backoff: StdMutex<HashMap<String, BackoffEntry>>,
}

impl Default for ClaudeRefreshTracker {
    fn default() -> Self {
        Self::new(CLAUDE_OAUTH_TOKEN_URL.to_owned())
    }
}

impl ClaudeRefreshTracker {
    pub fn new(token_url: String) -> Self {
        Self {
            token_url,
            locks: StdMutex::new(HashMap::new()),
            backoff: StdMutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn ensure_fresh(
        &self,
        account_id: &str,
        creds_path: &Path,
        force: bool,
        now_ms: i64,
    ) -> Option<ClaudeOAuthInfo> {
        let lock = self.account_lock(account_id);
        let _guard = lock.lock().await;
        let creds = read_credentials(creds_path)?;
        let fallback = ClaudeOAuthInfo {
            access_token: creds.access_token.clone(),
            plan: creds.plan.clone(),
        };
        if !needs_refresh(&creds, force, now_ms) {
            return Some(fallback);
        }
        let Some(refresh_token) = creds.refresh_token.as_deref() else {
            return Some(fallback);
        };
        let now_secs = now_ms / 1000;
        if self.is_backed_off(account_id, now_secs) {
            return Some(fallback);
        }
        match request_token_refresh(&self.token_url, refresh_token).await {
            Ok(refreshed) => {
                let new_expires_ms = refreshed
                    .expires_in_secs
                    .map(|secs| now_ms.saturating_add(secs.saturating_mul(1000)));
                let _ = persist_refreshed_credentials(
                    creds_path,
                    &refreshed.access_token,
                    refreshed.refresh_token.as_deref(),
                    new_expires_ms,
                );
                self.reset_backoff(account_id);
                Some(ClaudeOAuthInfo {
                    access_token: refreshed.access_token,
                    plan: creds.plan,
                })
            }
            Err(_) => {
                self.record_backoff(account_id, now_secs);
                Some(fallback)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn backoff_until_secs(&self, account_id: &str) -> Option<i64> {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account_id)
            .map(|e| e.next_allowed_secs)
    }

    fn account_lock(&self, account_id: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(account_id.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn is_backed_off(&self, account_id: &str, now_secs: i64) -> bool {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account_id)
            .is_some_and(|entry| now_secs < entry.next_allowed_secs)
    }

    fn reset_backoff(&self, account_id: &str) {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account_id);
    }

    fn record_backoff(&self, account_id: &str, now_secs: i64) {
        let mut guard = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(account_id.to_owned()).or_insert(BackoffEntry {
            failures: 0,
            next_allowed_secs: now_secs,
        });
        entry.failures = entry.failures.saturating_add(1);
        let shift = entry.failures.saturating_sub(1).min(16);
        let factor = 1_i64.checked_shl(shift).unwrap_or(i64::MAX);
        let delay = BASE_BACKOFF_SECS
            .saturating_mul(factor)
            .min(MAX_BACKOFF_SECS);
        entry.next_allowed_secs = now_secs.saturating_add(delay);
    }
}

pub(crate) fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn needs_refresh(creds: &ParsedCredentials, force: bool, now_ms: i64) -> bool {
    if force {
        return true;
    }
    match creds.expires_at_ms {
        Some(expires_at_ms) => expires_at_ms <= now_ms.saturating_add(REFRESH_MARGIN_MS),
        None => false,
    }
}

fn read_credentials(path: &Path) -> Option<ParsedCredentials> {
    let bytes = std::fs::read(path).ok()?;
    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    let oauth = parsed.get("claudeAiOauth")?;
    let access_token = non_empty_str(oauth.get("accessToken"))?;
    let refresh_token = non_empty_str(oauth.get("refreshToken"));
    let expires_at_ms = parse_epoch_ms(oauth.get("expiresAt"));
    let plan = non_empty_str(oauth.get("subscriptionType")).map(|raw| format_claude_plan(&raw));
    Some(ParsedCredentials {
        access_token,
        refresh_token,
        expires_at_ms,
        plan,
    })
}

fn parse_epoch_ms(value: Option<&Value>) -> Option<i64> {
    let raw = value.and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().map(|f| f as i64))
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })?;
    if raw <= 0 {
        return None;
    }
    if raw < 10_000_000_000 {
        Some(raw.saturating_mul(1000))
    } else {
        Some(raw)
    }
}

async fn request_token_refresh(
    token_url: &str,
    refresh_token: &str,
) -> Result<TokenRefreshRes, String> {
    let client = wreq::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|err| err.to_string())?;
    let body = json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLAUDE_OAUTH_CLIENT_ID,
        "scope": CLAUDE_OAUTH_SCOPE,
    });
    let encoded = serde_json::to_vec(&body).map_err(|err| err.to_string())?;
    let resp = client
        .post(token_url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .body(encoded)
        .send()
        .await
        .map_err(|err| err.to_string())?;
    let status = resp.status().as_u16();
    let text = resp.text().await.map_err(|err| err.to_string())?;
    if status != 200 {
        return Err(format!("token refresh returned HTTP {status}"));
    }
    let parsed: Value = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    let access_token = non_empty_str(parsed.get("access_token"))
        .ok_or_else(|| "missing access_token in refresh response".to_owned())?;
    let refresh_token = non_empty_str(parsed.get("refresh_token"));
    let expires_in_secs = parsed
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0);
    Ok(TokenRefreshRes {
        access_token,
        refresh_token,
        expires_in_secs,
    })
}

fn persist_refreshed_credentials(
    path: &Path,
    access_token: &str,
    refresh_token: Option<&str>,
    expires_at_ms: Option<i64>,
) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|err| err.to_string())?;
    let mut root: Value = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
    let obj = root
        .as_object_mut()
        .ok_or_else(|| "credentials root is not a JSON object".to_owned())?;
    let oauth_val = obj
        .entry("claudeAiOauth".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    let oauth = oauth_val
        .as_object_mut()
        .ok_or_else(|| "claudeAiOauth is not a JSON object".to_owned())?;
    oauth.insert(
        "accessToken".to_owned(),
        Value::String(access_token.to_owned()),
    );
    if let Some(rt) = refresh_token {
        oauth.insert("refreshToken".to_owned(), Value::String(rt.to_owned()));
    }
    if let Some(exp) = expires_at_ms {
        oauth.insert("expiresAt".to_owned(), json!(exp));
    }
    let encoded = serde_json::to_vec_pretty(&root).map_err(|err| err.to_string())?;
    write_atomic_private(path, &encoded).map_err(|err| err.message)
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
