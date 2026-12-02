use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, AccountState, AccountSummary, LIST_ACCOUNTS, ListAccountsReq, ListAccountsRes,
};
use nacho_kernel::{Context, Payload};
use serde_json::{Value, json};

use crate::store::{AccountRecord, PoolStore, Vendor};

pub(crate) const MODEL_USAGE_SERVICE: &str = "service.dyna_model_usage";

pub(crate) fn source_id(vendor: Vendor, account_id: &str) -> String {
    format!("account:{}:{account_id}", vendor.provider_id())
}

pub(crate) async fn sync_all_accounts(ctx: &Context, store: &PoolStore) {
    for vendor in [Vendor::Codex, Vendor::OpenCodeGo] {
        let req = ListAccountsReq {
            provider_id: Some(vendor.provider_id().to_owned()),
        };
        let Ok(payload) = Payload::json(&req) else {
            continue;
        };
        let Ok(out) = ctx
            .call_service(ACCOUNTS_SERVICE, LIST_ACCOUNTS, payload)
            .await
        else {
            continue;
        };
        let Ok(res) = out.parse_json::<ListAccountsRes>() else {
            continue;
        };
        for acct in res.accounts {
            if let Ok(Some(record)) = store.get_account(&acct.id) {
                sync_account(ctx, vendor, &acct, &record).await;
            }
        }
    }
}

pub(crate) async fn sync_account_by_id(ctx: &Context, store: &PoolStore, account_id: &str) {
    let Ok(Some(record)) = store.get_account(account_id) else {
        return;
    };
    let req = ListAccountsReq { provider_id: None };
    let Ok(payload) = Payload::json(&req) else {
        return;
    };
    let Ok(out) = ctx
        .call_service(ACCOUNTS_SERVICE, LIST_ACCOUNTS, payload)
        .await
    else {
        return;
    };
    let Ok(res) = out.parse_json::<ListAccountsRes>() else {
        return;
    };
    let Some(acct) = res.accounts.into_iter().find(|a| a.id == account_id) else {
        return;
    };
    let Ok(vendor) = Vendor::parse(&acct.provider_id) else {
        return;
    };
    sync_account(ctx, vendor, &acct, &record).await;
}

pub(crate) async fn sync_account(
    ctx: &Context,
    vendor: Vendor,
    acct: &AccountSummary,
    record: &AccountRecord,
) {
    let secret = record.grant.access_token.expose().trim();
    if secret.is_empty() {
        return;
    }
    let enabled = acct.state == AccountState::Active;
    let body = match vendor {
        Vendor::Codex => json!({
            "id": source_id(vendor, &acct.id),
            "label": acct.label,
            "kind": "codex",
            "enabled": enabled,
            "token": secret,
            "workspace_id": meta_str(&record.vendor_meta_json, "chatgpt_account_id"),
            "plan": meta_str(&record.vendor_meta_json, "plan_type"),
        }),
        Vendor::OpenCodeGo => json!({
            "id": source_id(vendor, &acct.id),
            "label": acct.label,
            "kind": "open_code_go",
            "enabled": enabled,
            "api_key": secret,
        }),
    };
    if let Ok(payload) = Payload::json(&body) {
        let _ = ctx
            .call_service(MODEL_USAGE_SERVICE, "update_source", payload)
            .await;
    }
}

pub(crate) async fn remove_account(ctx: &Context, account_id: &str) {
    for vendor in [Vendor::Codex, Vendor::OpenCodeGo] {
        let body = json!({ "id": source_id(vendor, account_id) });
        if let Ok(payload) = Payload::json(&body) {
            let _ = ctx
                .call_service(MODEL_USAGE_SERVICE, "remove_source", payload)
                .await;
        }
    }
}

fn meta_str(meta_json: &str, key: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(meta_json).ok()?;
    parsed
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}
