use std::fs;
use std::sync::Mutex;

use dyna_accounts_contracts::{
    AccountState, AccountSummary, LIST_ACCOUNTS, ListAccountsReq, ListAccountsRes,
};
use serde_json::{Value, json};

use crate::claude::config::CREDENTIALS_FILE;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::ACCOUNTS_SERVICE;
use crate::tests::temp_data_dir;
use crate::usage_sync::{
    MODEL_USAGE_SERVICE, claude_source_id, remove_account, sync_all_accounts,
    sync_all_vibe_accounts, vibe_source_id,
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
                let req: ListAccountsReq = serde_json::from_value(input).unwrap();
                let accounts = self
                    .accounts
                    .iter()
                    .filter(|a| {
                        req.provider_id
                            .as_deref()
                            .is_none_or(|p| p == a.provider_id)
                    })
                    .cloned()
                    .collect();
                return Ok(serde_json::to_value(ListAccountsRes { accounts }).unwrap());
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

fn sample_claude_account() -> AccountSummary {
    AccountSummary {
        id: "claude_acct_1".to_owned(),
        provider_id: "claude-code".to_owned(),
        label: "Claude 1".to_owned(),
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

    remove_account(&host, "vibe_acct_1").await;
    let calls = host.usage_calls.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|(m, v)| m == "remove_source" && v["id"] == vibe_source_id("vibe_acct_1"))
    );
}

#[tokio::test]
async fn claude_code_usage_sync_reads_credentials_json_and_removes_on_delete() {
    let data_dir = temp_data_dir("claude-usage-sync");
    let acct_dir = data_dir
        .join("claude-code")
        .join("accounts")
        .join("claude_acct_1");
    fs::create_dir_all(&acct_dir).unwrap();
    fs::write(
        acct_dir.join(CREDENTIALS_FILE),
        json!({
            "claudeAiOauth": {
                "accessToken": "sk-ant-oat01-test-token",
                "subscriptionType": "max"
            }
        })
        .to_string(),
    )
    .unwrap();

    let host = SyncMockHost {
        accounts: vec![sample_claude_account()],
        usage_mounted: true,
        usage_calls: Mutex::new(Vec::new()),
    };
    sync_all_accounts(&host, &data_dir).await;
    let calls = host.usage_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "update_source");
    assert_eq!(calls[0].1["id"], claude_source_id("claude_acct_1"));
    assert_eq!(calls[0].1["kind"], "claude");
    assert_eq!(calls[0].1["token"], "sk-ant-oat01-test-token");
    assert_eq!(calls[0].1["plan"], "Claude Max");
    assert_eq!(calls[0].1["enabled"], true);

    remove_account(&host, "claude_acct_1").await;
    let calls = host.usage_calls.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|(m, v)| m == "remove_source" && v["id"] == claude_source_id("claude_acct_1"))
    );
}

#[tokio::test]
async fn usage_sync_silently_noops_when_model_usage_unmounted() {
    let data_dir = temp_data_dir("claude-usage-unmounted");
    let host = SyncMockHost {
        accounts: vec![sample_vibe_account(), sample_claude_account()],
        usage_mounted: false,
        usage_calls: Mutex::new(Vec::new()),
    };
    sync_all_accounts(&host, &data_dir).await;
    remove_account(&host, "vibe_acct_1").await;
    assert!(host.usage_calls.lock().unwrap().is_empty());
}
