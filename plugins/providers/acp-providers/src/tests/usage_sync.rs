use std::sync::Mutex;

use dyna_accounts_contracts::{AccountState, AccountSummary, LIST_ACCOUNTS, ListAccountsRes};
use serde_json::{Value, json};

use crate::host::{Host, HostError, HostFuture};
use crate::manifest::ACCOUNTS_SERVICE;
use crate::usage_sync::{
    MODEL_USAGE_SERVICE, remove_vibe_account, sync_all_vibe_accounts, vibe_source_id,
};

struct SyncMockHost {
    accounts: Vec<AccountSummary>,
    usage_mounted: bool,
    usage_calls: Mutex<Vec<(String, Value)>>,
}

impl Host for SyncMockHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let service = service.to_owned();
        let method = method.to_owned();
        Box::pin(async move {
            if service == ACCOUNTS_SERVICE && method == LIST_ACCOUNTS {
                return Ok(serde_json::to_value(ListAccountsRes {
                    accounts: self.accounts.clone(),
                })
                .unwrap());
            }
            if service == MODEL_USAGE_SERVICE {
                if !self.usage_mounted {
                    return Err(HostError::new("service_not_found", "not mounted"));
                }
                self.usage_calls.lock().unwrap().push((method, input));
                return Ok(json!({ "ok": true }));
            }
            Err(HostError::new("unknown_service", service))
        })
    }

    fn emit<'a>(
        &'a self,
        _topic: &'a str,
        _data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async { Ok(Value::Null) })
    }
}

fn sample_vibe_account() -> AccountSummary {
    AccountSummary {
        id: "vibe_acct_1".to_owned(),
        provider_id: "mistral-vibe".to_owned(),
        label: "Mistral Vibe 1".to_owned(),
        identity: "aria@example.com".to_owned(),
        state: AccountState::Active,
        reason: None,
        created_at: 1,
        updated_at: 1,
    }
}

#[tokio::test]
async fn vibe_usage_sync_uses_push_mode_without_credentials_and_removes_on_delete() {
    let host = SyncMockHost {
        accounts: vec![sample_vibe_account()],
        usage_mounted: true,
        usage_calls: Mutex::new(Vec::new()),
    };
    sync_all_vibe_accounts(&host).await;
    let calls = host.usage_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "update_source");
    assert_eq!(calls[0].1["id"], vibe_source_id("vibe_acct_1"));
    assert_eq!(calls[0].1["kind"], "mistral_vibe");
    assert_eq!(calls[0].1["mode"], "push");
    assert!(calls[0].1.get("token").is_none());
    assert!(calls[0].1.get("api_key").is_none());

    assert_eq!(calls[1].0, "report_snapshot");
    assert_eq!(calls[1].1["source_id"], vibe_source_id("vibe_acct_1"));
    assert_eq!(
        calls[1].1["accounts"][0]["unavailable"]["reason"],
        "unsupported"
    );

    remove_vibe_account(&host, "vibe_acct_1").await;
    let calls = host.usage_calls.lock().unwrap().clone();
    assert_eq!(calls.last().unwrap().0, "remove_source");
    assert_eq!(calls.last().unwrap().1["id"], vibe_source_id("vibe_acct_1"));
}

#[tokio::test]
async fn vibe_usage_sync_silently_noops_when_model_usage_unmounted() {
    let host = SyncMockHost {
        accounts: vec![sample_vibe_account()],
        usage_mounted: false,
        usage_calls: Mutex::new(Vec::new()),
    };
    sync_all_vibe_accounts(&host).await;
    remove_vibe_account(&host, "vibe_acct_1").await;
    assert!(host.usage_calls.lock().unwrap().is_empty());
}
