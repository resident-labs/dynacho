use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use dyna_accounts_contracts::{
    AccountAction, AccountIdReq, AccountItem, AccountSetPreferredReq, AccountState,
    AccountsSnapshot, ListModelsReq, ListModelsRes,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::host::{Host, HostError, decode, kv_delete, kv_get, kv_list, kv_put};
use crate::manifest::{NS, TOPIC_UI_UPDATED};
use crate::vendor::AcpVendor;

const ACCT_PREFIX: &str = "acct:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAccount {
    pub id: String,
    pub provider_id: String,
    pub label: String,
    pub identity: String,
    pub state: AccountState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_detail: Option<String>,
    #[serde(default)]
    pub preferred: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccountChoice {
    Use(StoredAccount),
    Switch { from_account_id: String },
    Unavailable { message: String },
}

pub(crate) fn acct_key(id: &str) -> String {
    format!("{ACCT_PREFIX}{id}")
}

pub(crate) fn affinity_key(session_id: &str) -> String {
    format!("affinity:{session_id}")
}

pub(crate) fn avoid_key(account_id: &str) -> String {
    format!("avoid_until:{account_id}")
}

pub async fn put_account<H: Host + ?Sized>(
    host: &H,
    account: &StoredAccount,
) -> Result<(), HostError> {
    kv_put(host, NS, &acct_key(&account.id), account).await
}

pub(crate) async fn list_stored_accounts<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<StoredAccount>, HostError> {
    let entries = kv_list(host, NS, ACCT_PREFIX).await?;
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Ok(acct) = decode::<StoredAccount>(entry.value) {
            out.push(acct);
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

pub(crate) async fn accounts_snapshot<H: Host + ?Sized>(
    host: &H,
    vendors: &HashMap<String, Arc<dyn AcpVendor>>,
    data_dir: &Path,
) -> Result<AccountsSnapshot, HostError> {
    let mut providers: Vec<_> = vendors.values().map(|v| v.provider()).collect();
    providers.sort_by(|a, b| a.id.cmp(&b.id));
    let now = host.now_secs();
    let stored = list_stored_accounts(host).await?;
    let mut accounts = Vec::with_capacity(stored.len());
    for acct in stored {
        let avoid_until = kv_get::<H, i64>(host, NS, &avoid_key(&acct.id))
            .await?
            .filter(|ts| *ts > now);
        accounts.push(to_account_item(acct, avoid_until, data_dir));
    }
    let pending_signin = vendors.values().find_map(|v| v.pending_signin());
    Ok(AccountsSnapshot {
        providers,
        accounts,
        pending_signin,
        error: None,
    })
}

pub(crate) async fn record_signin_completed<H: Host + ?Sized>(
    host: &H,
    completed: &crate::vendor::SignInCompleted,
) -> Result<(), HostError> {
    let existing = kv_get::<H, StoredAccount>(host, NS, &acct_key(&completed.account_id)).await?;
    let preferred = existing.as_ref().is_some_and(|a| a.preferred);
    let label = match completed
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            existing
                .as_ref()
                .map(|a| a.label.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        }) {
        Some(label) => label,
        None => next_default_label(host, &completed.provider_id, &completed.account_id).await?,
    };
    let identity = if !completed.identity.is_empty() {
        completed.identity.clone()
    } else {
        existing.map_or_else(String::new, |a| a.identity)
    };
    let record = StoredAccount {
        id: completed.account_id.clone(),
        provider_id: completed.provider_id.clone(),
        label,
        identity,
        state: AccountState::Active,
        state_detail: None,
        preferred,
    };
    put_account(host, &record).await?;
    clear_limit(host, &completed.account_id).await?;
    let _ = host
        .emit(TOPIC_UI_UPDATED, json!({ "reason": "account_signed_in" }))
        .await;
    Ok(())
}

fn default_label_prefix(provider_id: &str) -> &str {
    match provider_id {
        crate::agy::PROVIDER_ID => "Antigravity",
        crate::vibe::PROVIDER_ID => "Mistral Vibe",
        other => other,
    }
}

async fn next_default_label<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
    exclude_id: &str,
) -> Result<String, HostError> {
    let prefix = default_label_prefix(provider_id);
    let used: Vec<String> = list_stored_accounts(host)
        .await?
        .into_iter()
        .filter(|a| a.provider_id == provider_id && a.id != exclude_id)
        .map(|a| a.label)
        .collect();
    let mut n = 1usize;
    loop {
        let candidate = format!("{prefix} {n}");
        if !used.iter().any(|label| label == &candidate) {
            return Ok(candidate);
        }
        n += 1;
    }
}

fn credentials_missing(data_dir: &Path, provider_id: &str, account_id: &str) -> bool {
    let path = match provider_id {
        crate::agy::PROVIDER_ID => data_dir
            .join(provider_id)
            .join("accounts")
            .join(account_id)
            .join(crate::agy::config::APP_DATA_DIR)
            .join(crate::agy::login::TOKEN_FILE),
        crate::vibe::PROVIDER_ID => data_dir
            .join(provider_id)
            .join("accounts")
            .join(account_id)
            .join(".env"),
        _ => return false,
    };
    !path.is_file()
}

fn to_account_item(acct: StoredAccount, avoid_until: Option<i64>, data_dir: &Path) -> AccountItem {
    let missing = credentials_missing(data_dir, &acct.provider_id, &acct.id);
    let (state, detail) = if missing && acct.state == AccountState::Active {
        (
            AccountState::SignInExpired,
            acct.state_detail
                .or_else(|| Some("Sign-in missing".to_owned())),
        )
    } else {
        (acct.state, acct.state_detail)
    };
    let mut actions = vec![AccountAction::Remove];
    if matches!(
        state,
        AccountState::SignInExpired | AccountState::Quarantined
    ) || missing
    {
        actions.push(AccountAction::Reconnect);
    }
    let state_detail = match (state, avoid_until) {
        (AccountState::Active, Some(until)) => {
            actions.push(AccountAction::ClearLimit);
            Some(format!("limit reached, resumes {}", format_hhmm(until)))
        }
        _ => detail,
    };
    AccountItem {
        id: acct.id,
        provider_id: acct.provider_id,
        label: acct.label,
        identity: acct.identity,
        state,
        state_detail,
        preferred: Some(acct.preferred),
        serves: None,
        actions,
        usage: None,
    }
}

pub(crate) async fn select_account<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
    session_id: &str,
) -> Result<AccountChoice, HostError> {
    let now = host.now_secs();
    let accounts: Vec<StoredAccount> = list_stored_accounts(host)
        .await?
        .into_iter()
        .filter(|a| a.provider_id == provider_id)
        .collect();
    if let Some(bound_id) = kv_get::<H, String>(host, NS, &affinity_key(session_id)).await? {
        return select_bound(host, &accounts, &bound_id, now).await;
    }
    if let Some(chosen) = pick_eligible(host, &accounts, None, now).await? {
        kv_put(host, NS, &affinity_key(session_id), &chosen.id).await?;
        return Ok(AccountChoice::Use(chosen));
    }
    Ok(AccountChoice::Unavailable {
        message: format!("no eligible {provider_id} account is available"),
    })
}

async fn select_bound<H: Host + ?Sized>(
    host: &H,
    accounts: &[StoredAccount],
    bound_id: &str,
    now: i64,
) -> Result<AccountChoice, HostError> {
    if let Some(acct) = accounts.iter().find(|a| a.id == bound_id)
        && is_eligible(host, acct, now).await?
    {
        return Ok(AccountChoice::Use(acct.clone()));
    }
    if pick_eligible(host, accounts, Some(bound_id), now)
        .await?
        .is_some()
    {
        return Ok(AccountChoice::Switch {
            from_account_id: bound_id.to_owned(),
        });
    }
    let detail = match kv_get::<H, i64>(host, NS, &avoid_key(bound_id)).await? {
        Some(ts) if ts > now => format!("account limit reached, resumes {}", format_hhmm(ts)),
        _ => "no eligible account is available".to_owned(),
    };
    Ok(AccountChoice::Unavailable { message: detail })
}

pub(crate) async fn has_other_eligible<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
    exclude_id: &str,
) -> Result<bool, HostError> {
    let now = host.now_secs();
    let accounts: Vec<StoredAccount> = list_stored_accounts(host)
        .await?
        .into_iter()
        .filter(|a| a.provider_id == provider_id)
        .collect();
    Ok(pick_eligible(host, &accounts, Some(exclude_id), now)
        .await?
        .is_some())
}

async fn pick_eligible<H: Host + ?Sized>(
    host: &H,
    accounts: &[StoredAccount],
    exclude_id: Option<&str>,
    now: i64,
) -> Result<Option<StoredAccount>, HostError> {
    let mut fallback = None;
    for acct in accounts {
        if exclude_id == Some(acct.id.as_str()) {
            continue;
        }
        if !is_eligible(host, acct, now).await? {
            continue;
        }
        if acct.preferred {
            return Ok(Some(acct.clone()));
        }
        if fallback.is_none() {
            fallback = Some(acct.clone());
        }
    }
    Ok(fallback)
}

async fn is_eligible<H: Host + ?Sized>(
    host: &H,
    acct: &StoredAccount,
    now: i64,
) -> Result<bool, HostError> {
    if acct.state != AccountState::Active {
        return Ok(false);
    }
    let avoided = kv_get::<H, i64>(host, NS, &avoid_key(&acct.id))
        .await?
        .is_some_and(|until| until > now);
    Ok(!avoided)
}

pub(crate) async fn record_usage_limit<H: Host + ?Sized>(
    host: &H,
    account_id: &str,
    reset_at: Option<i64>,
) -> Result<(), HostError> {
    if let Some(ts) = reset_at {
        kv_put(host, NS, &avoid_key(account_id), &ts).await?;
        let _ = host
            .emit(TOPIC_UI_UPDATED, json!({ "reason": "account_limit_set" }))
            .await;
    }
    Ok(())
}

pub(crate) async fn clear_limit<H: Host + ?Sized>(
    host: &H,
    account_id: &str,
) -> Result<(), HostError> {
    kv_delete(host, NS, &avoid_key(account_id)).await
}

pub(crate) async fn quarantine_account<H: Host + ?Sized>(
    host: &H,
    account_id: &str,
    detail: &str,
) -> Result<(), HostError> {
    if let Some(mut acct) = kv_get::<H, StoredAccount>(host, NS, &acct_key(account_id)).await? {
        acct.state = AccountState::Quarantined;
        acct.state_detail = Some(detail.to_owned());
        put_account(host, &acct).await?;
        let _ = host
            .emit(TOPIC_UI_UPDATED, json!({ "reason": "account_quarantined" }))
            .await;
    }
    Ok(())
}

pub(crate) async fn account_remove<H: Host + ?Sized>(
    host: &H,
    req: AccountIdReq,
) -> Result<(), HostError> {
    kv_delete(host, NS, &acct_key(&req.account_id)).await?;
    clear_limit(host, &req.account_id).await?;
    let _ = host
        .emit(TOPIC_UI_UPDATED, json!({ "reason": "account_removed" }))
        .await;
    Ok(())
}

pub(crate) async fn account_set_preferred<H: Host + ?Sized>(
    host: &H,
    req: AccountSetPreferredReq,
) -> Result<(), HostError> {
    let mut target = kv_get::<H, StoredAccount>(host, NS, &acct_key(&req.account_id))
        .await?
        .ok_or_else(|| {
            HostError::new("not_found", format!("account '{}' not found", req.account_id))
        })?;
    if req.preferred {
        for mut other in list_stored_accounts(host).await? {
            if other.provider_id == target.provider_id && other.id != target.id && other.preferred {
                other.preferred = false;
                put_account(host, &other).await?;
            }
        }
    }
    target.preferred = req.preferred;
    put_account(host, &target).await?;
    clear_limit(host, &req.account_id).await?;
    let _ = host
        .emit(TOPIC_UI_UPDATED, json!({ "reason": "account_preferred_changed" }))
        .await;
    Ok(())
}

pub(crate) async fn account_clear_limit<H: Host + ?Sized>(
    host: &H,
    req: AccountIdReq,
) -> Result<(), HostError> {
    clear_limit(host, &req.account_id).await?;
    let _ = host
        .emit(TOPIC_UI_UPDATED, json!({ "reason": "account_limit_cleared" }))
        .await;
    Ok(())
}

pub(crate) fn list_models(
    vendors: &HashMap<String, Arc<dyn AcpVendor>>,
    data_dir: &Path,
    req: &ListModelsReq,
) -> Result<ListModelsRes, HostError> {
    let vendor = vendors.get(&req.provider_id).ok_or_else(|| {
        HostError::new(
            "unknown_provider",
            format!("unknown provider '{}'", req.provider_id),
        )
    })?;
    let acct_root = data_dir.join(&req.provider_id).join("accounts");
    let dir = acct_root.exists().then_some(acct_root.as_path());
    Ok(ListModelsRes {
        models: vendor.list_models(dir),
    })
}

pub(crate) fn format_hhmm(unix_secs: i64) -> String {
    let secs = unix_secs.rem_euclid(86_400);
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    format!("{hours:02}:{mins:02}")
}
