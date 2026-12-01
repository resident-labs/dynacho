use std::sync::Arc;

use dyna_accounts_contracts::AccountState;
use serde_json::json;

use crate::DynaAccountsPlugin;
use crate::migration::{ACP_AGENT_NAMESPACE, MODEL_POOL_NAMESPACE};
use crate::quota::now_unix_secs;
use crate::store::NAMESPACE;
use crate::tests::support::{FakeStorage, TestHost};

fn seed_pool_account(storage: &FakeStorage, id: &str, vendor: &str, state: &str, with_grant: bool) {
    let reason = (state == "quarantined").then_some("403 refused");
    storage.seed(
        MODEL_POOL_NAMESPACE,
        &format!("account:{id}"),
        json!({ "id": id, "vendor": vendor, "label": id, "identity": format!("{id}@test"), "created_at": 100 }),
    );
    storage.seed(
        MODEL_POOL_NAMESPACE,
        &format!("state:{id}"),
        json!({ "state": state, "reason": reason, "updated_at": 150 }),
    );
    if with_grant {
        storage.seed(
            MODEL_POOL_NAMESPACE,
            &format!("grant:{id}"),
            json!({ "access_token": "tok", "refresh_token": "ref", "expires_at": 9999 }),
        );
    }
}

fn seed_demo_model_pool(storage: &FakeStorage) {
    seed_pool_account(storage, "claude-1", "claude", "active", true);
    seed_pool_account(storage, "codex-1", "codex", "quarantined", true);
    seed_pool_account(storage, "go-1", "opencode-go", "active", true);
    seed_pool_account(storage, "orphan-no-grant", "claude", "active", false);
    storage.seed(MODEL_POOL_NAMESPACE, "meta:claude-1", json!("{\"plan\":\"max\"}"));
    storage.seed(MODEL_POOL_NAMESPACE, "preferred:claude", json!("claude-1"));
    storage.seed(
        MODEL_POOL_NAMESPACE,
        "affinity:ses-room-1:claude",
        json!({ "account_id": "claude-1", "pinned_at": 400 }),
    );
    storage.seed(MODEL_POOL_NAMESPACE, "meta:imported", json!({ "imported_at": 350 }));
}

fn seed_demo_acp_agent(storage: &FakeStorage, now: i64) {
    storage.seed(
        ACP_AGENT_NAMESPACE,
        "acct:agy-1",
        json!({
            "id": "agy-1", "provider_id": "antigravity", "label": "Antigravity 1",
            "identity": "aria@google.test", "state": "active", "preferred": true
        }),
    );
    storage.seed(
        ACP_AGENT_NAMESPACE,
        "acct:vibe-1",
        json!({
            "id": "vibe-1", "provider_id": "mistral-vibe", "label": "Mistral Vibe 1",
            "identity": "aria@mistral.test", "state": "active", "preferred": false
        }),
    );
    storage.seed(ACP_AGENT_NAMESPACE, "avoid_until:agy-1", json!(now + 3600));
    storage.seed(ACP_AGENT_NAMESPACE, "avoid_until:vibe-1", json!(now - 60));
    storage.seed(ACP_AGENT_NAMESPACE, "affinity:ses-acp-1", json!("agy-1"));
    storage.seed(ACP_AGENT_NAMESPACE, "acp_sid:ses-acp-1", json!("acp-session-xyz"));
}

fn assert_migrated_accounts(plugin: &DynaAccountsPlugin) {
    let store = plugin.store();
    assert_eq!(store.list_accounts(None).unwrap().len(), 5);
    assert_eq!(store.get_account("claude-1").unwrap().unwrap().provider_id, "anthropic");
    let codex = store.get_account("codex-1").unwrap().unwrap();
    assert_eq!(codex.provider_id, "openai");
    assert_eq!(codex.state, AccountState::Quarantined);
    assert_eq!(codex.reason.as_deref(), Some("403 refused"));
    assert_eq!(store.get_account("go-1").unwrap().unwrap().provider_id, "opencode-go");
    assert!(store.get_account("orphan-no-grant").unwrap().is_none());
    assert_eq!(store.get_preference("anthropic").unwrap().as_deref(), Some("claude-1"));
    assert_eq!(store.get_preference("antigravity").unwrap().as_deref(), Some("agy-1"));
    assert_eq!(
        store.get_session_affinity("ses-room-1", "anthropic").unwrap().as_deref(),
        Some("claude-1")
    );
    assert_eq!(
        store.get_session_affinity("ses-acp-1", "antigravity").unwrap().as_deref(),
        Some("agy-1")
    );
    assert!(store.get_limit("agy-1").unwrap().is_some());
    assert!(store.get_limit("vibe-1").unwrap().is_none());
}

fn assert_deleted_legacy_keys(storage: &FakeStorage) {
    let pool_keys = storage.keys_in(MODEL_POOL_NAMESPACE);
    for kept in ["grant:claude-1", "grant:codex-1", "grant:go-1", "meta:claude-1", "meta:imported"] {
        assert!(pool_keys.contains(&kept.to_owned()), "missing kept key {kept}");
    }
    for removed in [
        "account:claude-1",
        "state:claude-1",
        "preferred:claude",
        "affinity:ses-room-1:claude",
    ] {
        assert!(!pool_keys.contains(&removed.to_owned()), "stale key {removed} left behind");
    }
    assert_eq!(storage.keys_in(ACP_AGENT_NAMESPACE), vec!["acp_sid:ses-acp-1".to_owned()]);
    assert_eq!(storage.get(NAMESPACE, "meta:migrated_model_pool"), Some(json!(true)));
    assert_eq!(storage.get(NAMESPACE, "meta:migrated_acp_agent"), Some(json!(true)));
}

#[tokio::test]
async fn migrates_demo_accounts_deletes_non_secrets_and_is_idempotent() {
    let storage = Arc::new(FakeStorage::new());
    seed_demo_model_pool(&storage);
    seed_demo_acp_agent(&storage, now_unix_secs());

    let host = TestHost::with_storage(Arc::clone(&storage)).await;
    let plugin = host.mount_accounts().await;
    assert_migrated_accounts(&plugin);
    assert_deleted_legacy_keys(&storage);

    // Re-mounting is idempotent even if stale keys appear later.
    storage.seed(
        ACP_AGENT_NAMESPACE,
        "acct:should-not-run",
        json!({
            "id": "should-not-run", "provider_id": "antigravity", "label": "Ghost",
            "identity": "ghost@test", "state": "active", "preferred": false
        }),
    );
    let host2 = TestHost::with_storage(Arc::clone(&storage)).await;
    let plugin2 = host2.mount_accounts().await;
    assert_eq!(plugin2.store().list_accounts(None).unwrap().len(), 5);
    assert!(plugin2.store().get_account("should-not-run").unwrap().is_none());
}
