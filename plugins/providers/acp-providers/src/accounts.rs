use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use dyna_accounts_contracts::{
    ACCOUNT_CLEAR_LIMIT, AccountIdReq, AccountState, AccountSummary, LIST_ACCOUNTS,
    ListAccountsReq, ListAccountsRes, ListModelsReq, ListModelsRes, SET_ACCOUNT_STATE,
    SetAccountStateReq, UPSERT_ACCOUNT, UpsertAccountReq,
};

use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::ACCOUNTS_SERVICE;
use crate::vendor::AcpVendor;

pub(crate) async fn reconcile_missing_credentials<H: Host + ?Sized>(
    host: &H,
    vendors: &HashMap<String, Arc<dyn AcpVendor>>,
    data_dir: &Path,
) {
    for (provider_id, vendor) in vendors {
        let req = ListAccountsReq {
            provider_id: Some(provider_id.clone()),
        };
        let Ok(res) =
            call_json::<_, _, ListAccountsRes>(host, ACCOUNTS_SERVICE, LIST_ACCOUNTS, &req).await
        else {
            continue;
        };
        for acct in res.accounts {
            let acct_dir = data_dir
                .join(&acct.provider_id)
                .join("accounts")
                .join(&acct.id);
            if acct.state == AccountState::Active && vendor.credentials_missing(&acct_dir) {
                let update = SetAccountStateReq {
                    account_id: acct.id,
                    state: AccountState::SignInExpired,
                    reason: acct.reason.or_else(|| Some("Sign-in missing".to_owned())),
                };
                let _ = call_void(host, ACCOUNTS_SERVICE, SET_ACCOUNT_STATE, &update).await;
            }
        }
    }
}

pub(crate) async fn record_signin_completed<H: Host + ?Sized>(
    host: &H,
    completed: &crate::vendor::SignInCompleted,
    default_prefix: &str,
) -> Result<(), HostError> {
    let existing = list_provider_accounts(host, &completed.provider_id).await?;
    let current = existing.iter().find(|a| a.id == completed.account_id);
    let prefix = if default_prefix.trim().is_empty() {
        completed.provider_id.as_str()
    } else {
        default_prefix
    };
    let label = completed
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            current
                .map(|a| a.label.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| next_default_label(&existing, prefix, &completed.account_id));
    let identity = if !completed.identity.is_empty() {
        completed.identity.clone()
    } else {
        current.map_or_else(String::new, |a| a.identity.clone())
    };
    let req = UpsertAccountReq {
        id: completed.account_id.clone(),
        provider_id: completed.provider_id.clone(),
        label,
        identity,
        state: AccountState::Active,
        reason: None,
    };
    call_void(host, ACCOUNTS_SERVICE, UPSERT_ACCOUNT, &req).await?;
    let _ = call_void(
        host,
        ACCOUNTS_SERVICE,
        ACCOUNT_CLEAR_LIMIT,
        &AccountIdReq {
            account_id: completed.account_id.clone(),
        },
    )
    .await;
    Ok(())
}

pub(crate) fn delete_credentials(
    vendors: &HashMap<String, Arc<dyn AcpVendor>>,
    data_dir: &Path,
    account_id: &str,
) {
    for provider_id in vendors.keys() {
        let dir = data_dir.join(provider_id).join("accounts").join(account_id);
        if dir.exists() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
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

async fn list_provider_accounts<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
) -> Result<Vec<AccountSummary>, HostError> {
    let req = ListAccountsReq {
        provider_id: Some(provider_id.to_owned()),
    };
    Ok(
        call_json::<_, _, ListAccountsRes>(host, ACCOUNTS_SERVICE, LIST_ACCOUNTS, &req)
            .await
            .map(|r| r.accounts)
            .unwrap_or_default(),
    )
}

fn next_default_label(
    existing: &[AccountSummary],
    prefix: &str,
    exclude_id: &str,
) -> String {
    let mut n = 1usize;
    loop {
        let candidate = format!("{prefix} {n}");
        if !existing
            .iter()
            .any(|a| a.id != exclude_id && a.label == candidate)
        {
            return candidate;
        }
        n += 1;
    }
}
