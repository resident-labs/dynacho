use dyna_accounts_contracts::{
    ACCOUNT_REMOVE, IMPORT_ACCOUNTS, LIST_ACCOUNTS, ListAccountsRes, UPSERT_ACCOUNT,
};
use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;
use nacho_contracts::services;
use nacho_contracts::storage::KvListRes;
use nacho_kernel::{KernelError, Payload};
use serde_json::{Value, json};

use super::support::TestHost;
use crate::{SERVICE_NAME, store::NAMESPACE};

fn entry(id: &str) -> Value {
    json!({
        "id": id, "provider_id": "test", "label": "Test account", "identity": "fixture@example.test",
        "state": "active", "updated_at": 1
    })
}

async fn assert_reserved(host: &TestHost, method: &str, body: Value) {
    let error = host
        .kernel
        .call_service(SERVICE_NAME, method, Payload::json(&body).unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            KernelError::Plugin { code, message }
                if code == "reserved_account_id"
                    && message.contains(DEFAULT_ACCOUNT_ID)
                    && message.contains("'work'")
        ),
        "expected actionable reserved account ID error, got {error:?}"
    );
}

#[tokio::test]
async fn upsert_rejects_reserved_id_but_allows_case_and_prefix_variants() {
    let host = TestHost::new().await;
    let accounts = host.mount_accounts().await;
    let padded = format!(" \t{DEFAULT_ACCOUNT_ID} ");
    for id in [DEFAULT_ACCOUNT_ID, padded.as_str()] {
        assert_reserved(&host, UPSERT_ACCOUNT, entry(id)).await;
    }
    assert!(accounts.store().list_accounts(None).unwrap().is_empty());
    for id in ["Default", "provider_default"] {
        host.call(UPSERT_ACCOUNT, entry(id)).await;
        assert_eq!(accounts.store().get_account(id).unwrap().unwrap().id, id);
    }
}

#[tokio::test]
async fn import_checks_every_id_before_writing_accounts_or_preferences() {
    let host = TestHost::new().await;
    let accounts = host.mount_accounts().await;
    let padded = format!(" {DEFAULT_ACCOUNT_ID} ");
    let preferences = json!([{"provider_id":"test", "account_id":"work"}]);
    assert_reserved(
        &host,
        IMPORT_ACCOUNTS,
        json!({
            "accounts": [entry("work"), entry(&padded)], "preferences": preferences
        }),
    )
    .await;
    assert!(accounts.store().list_accounts(None).unwrap().is_empty());
    let stored: KvListRes = host
        .kernel
        .call_service(
            services::STORAGE,
            "kv_list",
            Payload::json(&json!({"namespace":NAMESPACE,"prefix":""})).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(stored.entries.is_empty());

    host.call(
        IMPORT_ACCOUNTS,
        json!({"accounts":[entry("work")],"preferences":preferences}),
    )
    .await;
    assert_eq!(
        accounts.store().get_preference("test").unwrap().as_deref(),
        Some("work")
    );
}

#[tokio::test]
async fn stored_legacy_default_is_visible_and_removable() {
    let host = TestHost::new().await;
    for (key, value) in [
        (
            format!("account:{DEFAULT_ACCOUNT_ID}"),
            json!({
                "id":DEFAULT_ACCOUNT_ID, "provider_id":"test", "label":"Legacy account",
                "identity":"legacy@example.test", "created_at":1
            }),
        ),
        (
            format!("state:{DEFAULT_ACCOUNT_ID}"),
            json!({"state":"active", "updated_at":1}),
        ),
    ] {
        host.kernel
            .call_service(
                services::STORAGE,
                "kv_put",
                Payload::json(&json!({"namespace":NAMESPACE,"key":key,"value":value})).unwrap(),
            )
            .await
            .unwrap();
    }
    let accounts = host.mount_accounts().await;
    let listed: ListAccountsRes = host
        .call(LIST_ACCOUNTS, json!({}))
        .await
        .parse_json()
        .unwrap();
    assert_eq!(listed.accounts.len(), 1);
    assert_eq!(listed.accounts[0].id, DEFAULT_ACCOUNT_ID);
    assert_eq!(listed.accounts[0].label, "Legacy account");
    assert_reserved(&host, UPSERT_ACCOUNT, entry(DEFAULT_ACCOUNT_ID)).await;
    assert_eq!(
        accounts
            .store()
            .get_account(DEFAULT_ACCOUNT_ID)
            .unwrap()
            .unwrap()
            .label,
        "Legacy account"
    );
    host.call(ACCOUNT_REMOVE, json!({"account_id":DEFAULT_ACCOUNT_ID}))
        .await;
    assert!(accounts.store().load().await.unwrap().is_empty());
    assert!(
        accounts
            .store()
            .get_account(DEFAULT_ACCOUNT_ID)
            .unwrap()
            .is_none()
    );
}
