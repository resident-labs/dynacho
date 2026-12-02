use std::time::{SystemTime, UNIX_EPOCH};

use dyna_accounts_contracts::{
    AccountState, AccountSummary, LIST_ACCOUNTS, ListAccountsReq, ListAccountsRes,
};
use serde_json::json;

use crate::host::{Host, call_json};
use crate::manifest::ACCOUNTS_SERVICE;
use crate::vibe::PROVIDER_ID as VIBE_PROVIDER_ID;

pub(crate) const MODEL_USAGE_SERVICE: &str = "service.dyna_model_usage";

const VIBE_OAUTH_UNAVAILABLE_MSG: &str = "Mistral Vibe sign-in usage is not exposed by vibe-acp; add a Mistral Vibe API key in Settings > Usage to track budget.";

pub(crate) fn vibe_source_id(account_id: &str) -> String {
    format!("account:{VIBE_PROVIDER_ID}:{account_id}")
}

pub(crate) async fn sync_all_vibe_accounts<H: Host + ?Sized>(host: &H) {
    let req = ListAccountsReq {
        provider_id: Some(VIBE_PROVIDER_ID.to_owned()),
    };
    let Ok(res) =
        call_json::<_, _, ListAccountsRes>(host, ACCOUNTS_SERVICE, LIST_ACCOUNTS, &req).await
    else {
        return;
    };
    for acct in res.accounts {
        sync_vibe_summary(host, &acct).await;
    }
}

pub(crate) async fn sync_vibe_account<H: Host + ?Sized>(host: &H, account_id: &str) {
    let req = ListAccountsReq {
        provider_id: Some(VIBE_PROVIDER_ID.to_owned()),
    };
    let Ok(res) =
        call_json::<_, _, ListAccountsRes>(host, ACCOUNTS_SERVICE, LIST_ACCOUNTS, &req).await
    else {
        return;
    };
    if let Some(acct) = res.accounts.into_iter().find(|a| a.id == account_id) {
        sync_vibe_summary(host, &acct).await;
    }
}

pub(crate) async fn remove_vibe_account<H: Host + ?Sized>(host: &H, account_id: &str) {
    let body = json!({ "id": vibe_source_id(account_id) });
    let _ = host
        .call(MODEL_USAGE_SERVICE, "remove_source", body)
        .await;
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
