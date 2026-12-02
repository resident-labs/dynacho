use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use dyna_accounts_contracts::{
    AccountState, AccountSummary, LIST_ACCOUNTS, ListAccountsReq, ListAccountsRes,
};
use serde_json::{Value, json};

use crate::claude::PROVIDER_ID as CLAUDE_PROVIDER_ID;
use crate::claude::config::CREDENTIALS_FILE as CLAUDE_CREDENTIALS_FILE;
use crate::host::{Host, call_json};
use crate::manifest::ACCOUNTS_SERVICE;
use crate::vibe::PROVIDER_ID as VIBE_PROVIDER_ID;

pub(crate) const MODEL_USAGE_SERVICE: &str = "service.dyna_model_usage";

const VIBE_OAUTH_UNAVAILABLE_MSG: &str = "Mistral Vibe sign-in usage is not exposed by vibe-acp; add a Mistral Vibe API key in Settings > Usage to track budget.";

pub(crate) fn vibe_source_id(account_id: &str) -> String {
    format!("account:{VIBE_PROVIDER_ID}:{account_id}")
}

pub(crate) fn claude_source_id(account_id: &str) -> String {
    format!("account:{CLAUDE_PROVIDER_ID}:{account_id}")
}

pub(crate) async fn sync_all_accounts<H: Host + ?Sized>(host: &H, data_dir: &Path) {
    sync_all_vibe_accounts(host).await;
    sync_all_claude_accounts(host, data_dir).await;
}

pub(crate) async fn sync_account<H: Host + ?Sized>(
    host: &H,
    data_dir: &Path,
    provider_id: &str,
    account_id: &str,
) {
    match provider_id {
        VIBE_PROVIDER_ID => sync_vibe_account(host, account_id).await,
        CLAUDE_PROVIDER_ID => sync_claude_account(host, data_dir, account_id).await,
        _ => {}
    }
}

pub(crate) async fn remove_account<H: Host + ?Sized>(host: &H, account_id: &str) {
    for source_id in [vibe_source_id(account_id), claude_source_id(account_id)] {
        let body = json!({ "id": source_id });
        let _ = host
            .call(MODEL_USAGE_SERVICE, "remove_source", body)
            .await;
    }
}

pub(crate) async fn sync_all_vibe_accounts<H: Host + ?Sized>(host: &H) {
    for acct in list_provider_accounts(host, VIBE_PROVIDER_ID).await {
        sync_vibe_summary(host, &acct).await;
    }
}

pub(crate) async fn sync_vibe_account<H: Host + ?Sized>(host: &H, account_id: &str) {
    let accounts = list_provider_accounts(host, VIBE_PROVIDER_ID).await;
    if let Some(acct) = accounts.into_iter().find(|a| a.id == account_id) {
        sync_vibe_summary(host, &acct).await;
    }
}

pub(crate) async fn sync_all_claude_accounts<H: Host + ?Sized>(host: &H, data_dir: &Path) {
    for acct in list_provider_accounts(host, CLAUDE_PROVIDER_ID).await {
        sync_claude_summary(host, data_dir, &acct).await;
    }
}

pub(crate) async fn sync_claude_account<H: Host + ?Sized>(
    host: &H,
    data_dir: &Path,
    account_id: &str,
) {
    let accounts = list_provider_accounts(host, CLAUDE_PROVIDER_ID).await;
    if let Some(acct) = accounts.into_iter().find(|a| a.id == account_id) {
        sync_claude_summary(host, data_dir, &acct).await;
    }
}

async fn list_provider_accounts<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
) -> Vec<AccountSummary> {
    let req = ListAccountsReq {
        provider_id: Some(provider_id.to_owned()),
    };
    call_json::<_, _, ListAccountsRes>(host, ACCOUNTS_SERVICE, LIST_ACCOUNTS, &req)
        .await
        .map(|r| r.accounts)
        .unwrap_or_default()
}

async fn sync_claude_summary<H: Host + ?Sized>(
    host: &H,
    data_dir: &Path,
    acct: &AccountSummary,
) {
    let creds_path = data_dir
        .join(CLAUDE_PROVIDER_ID)
        .join("accounts")
        .join(&acct.id)
        .join(CLAUDE_CREDENTIALS_FILE);
    let Some((access_token, plan)) = read_claude_oauth(&creds_path) else {
        return;
    };
    let body = json!({
        "id": claude_source_id(&acct.id),
        "label": acct.label,
        "kind": "claude",
        "enabled": acct.state == AccountState::Active,
        "token": access_token,
        "plan": plan,
    });
    let _ = host
        .call(MODEL_USAGE_SERVICE, "update_source", body)
        .await;
}

fn read_claude_oauth(path: &Path) -> Option<(String, Option<String>)> {
    let bytes = std::fs::read(path).ok()?;
    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    let oauth = parsed.get("claudeAiOauth")?;
    let token = non_empty_str(oauth.get("accessToken"))?;
    let plan = non_empty_str(oauth.get("subscriptionType"))
        .map(|raw| format_claude_plan(&raw));
    Some((token, plan))
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn format_claude_plan(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "max" => "Claude Max".to_owned(),
        "pro" => "Claude Pro".to_owned(),
        "team" => "Claude Team".to_owned(),
        "enterprise" => "Claude Enterprise".to_owned(),
        _ => raw.to_owned(),
    }
}

async fn sync_vibe_summary<H: Host + ?Sized>(host: &H, acct: &AccountSummary) {
    let source_id = vibe_source_id(&acct.id);
    let enabled = acct.state == AccountState::Active;
    let source_body = json!({
        "id": source_id,
        "label": acct.label,
        "kind": "mistral_vibe",
        "enabled": enabled,
        "mode": "push",
    });
    if host
        .call(MODEL_USAGE_SERVICE, "update_source", source_body)
        .await
        .is_err()
    {
        return;
    }
    if !enabled {
        return;
    }
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0);
    let email = (!acct.identity.trim().is_empty()).then(|| acct.identity.clone());
    let snapshot_body = json!({
        "source_id": source_id,
        "label": acct.label,
        "kind": "mistral_vibe",
        "checked_at": now_secs,
        "accounts": [{
            "id": source_id,
            "label": acct.label,
            "provider": "mistral_vibe",
            "email": email,
            "checked_at": now_secs,
            "windows": [],
            "zero_spend_cap": false,
            "unavailable": {
                "reason": "unsupported",
                "message": VIBE_OAUTH_UNAVAILABLE_MSG,
            }
        }],
    });
    let _ = host
        .call(MODEL_USAGE_SERVICE, "report_snapshot", snapshot_body)
        .await;
}
