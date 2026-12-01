use std::sync::Arc;

use nacho_kernel::Payload;
use serde_json::json;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::TOPIC_SESSION_CLOSED;
use crate::oauth::{OAuthManager, SignInStatus, StartSignInReq, SubmitCallbackReq};
use crate::oauth_tests::MockOAuthAdapter;
use crate::refresh::{RefreshConfig, RefreshError, RefreshManager, RefreshMode};
use crate::store::{
    AccountRecord, AccountState, ImportAccount, ImportBatch, ImportPreference, NAMESPACE,
    PoolStore, QuarantineRequest, ReconnectRequest, SecretString, StoreError, Vendor,
};
use crate::test_support::{TestHost, new_account, stage_and_activate};
use crate::tests::{MockAdapter, grant};

#[tokio::test]
async fn staging_an_account_writes_its_account_grant_meta_and_state_keys() {
    let host = TestHost::new().await;
    let store = host.store().await;
    store
        .stage_account(
            new_account("acc-1", Vendor::Claude, "aria@example.com", 1_500),
            1_000,
        )
        .await
        .unwrap();
    assert_eq!(
        host.storage.entries_in(NAMESPACE),
        vec![
            (
                "account:acc-1".to_owned(),
                json!({
                    "id": "acc-1", "vendor": "claude", "label": "acc-1-label",
                    "identity": "aria@example.com", "created_at": 1_000,
                })
            ),
            (
                "grant:acc-1".to_owned(),
                json!({
                    "access_token": "access-acc-1-v1", "refresh_token": "refresh-acc-1-v1",
                    "expires_at": 1_500,
                })
            ),
            ("meta:acc-1".to_owned(), json!("{}")),
            (
                "state:acc-1".to_owned(),
                json!({
                    "state": "staged", "reason": null, "updated_at": 1_000,
                })
            ),
        ]
    );
}

#[tokio::test]
async fn activation_grant_meta_and_quarantine_each_rewrite_their_own_key() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-1", Vendor::Claude, "aria@example.com", 1_500).await;
    assert_eq!(
        host.value("state:acc-1"),
        json!({ "state": "active", "reason": null, "updated_at": 1_001 })
    );
    store
        .save_grant("acc-1", grant("access-acc-1-v2", "refresh-acc-1-v2", 5_000))
        .await
        .unwrap();
    assert_eq!(
        host.value("grant:acc-1"),
        json!({ "access_token": "access-acc-1-v2", "refresh_token": "refresh-acc-1-v2", "expires_at": 5_000 })
    );
    store
        .update_vendor_meta("acc-1", json!({ "plan": "max" }).to_string())
        .await
        .unwrap();
    assert_eq!(
        host.value("meta:acc-1"),
        json!({ "plan": "max" }).to_string()
    );
    store
        .quarantine_account(QuarantineRequest {
            id: "acc-1".to_owned(),
            failed_access_token: SecretString::new("access-acc-1-v2"),
            state: AccountState::Quarantined,
            reason: "invalid_grant".to_owned(),
            now: 1_200,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        host.value("state:acc-1"),
        json!({ "state": "quarantined", "reason": "invalid_grant", "updated_at": 1_200 })
    );
    assert_eq!(
        store.get_account("acc-1").unwrap().unwrap().state,
        AccountState::Quarantined
    );
}

async fn two_accounts_with_preference_and_affinity(host: &TestHost) -> Arc<PoolStore> {
    let store = host.store().await;
    stage_and_activate(&store, "acc-a", Vendor::Claude, "a@example.com", 9_000).await;
    stage_and_activate(&store, "acc-b", Vendor::Codex, "b@example.com", 9_000).await;
    store.set_preference(Vendor::Claude, "acc-a").await.unwrap();
    store
        .set_session_affinity("sess-1", Vendor::Claude, "acc-a", 2_000)
        .await
        .unwrap();
    store
        .set_session_affinity("sess-1", Vendor::Codex, "acc-b", 2_000)
        .await
        .unwrap();
    store
}

#[tokio::test]
async fn preference_and_affinity_are_their_own_keys() {
    let host = TestHost::new().await;
    two_accounts_with_preference_and_affinity(&host).await;
    assert_eq!(
        host.keys(),
        vec![
            "account:acc-a",
            "account:acc-b",
            "affinity:sess-1:claude",
            "affinity:sess-1:codex",
            "grant:acc-a",
            "grant:acc-b",
            "meta:acc-a",
            "meta:acc-b",
            "preferred:claude",
            "state:acc-a",
            "state:acc-b",
        ]
    );
    assert_eq!(host.value("preferred:claude"), json!("acc-a"));
    assert_eq!(
        host.value("affinity:sess-1:claude"),
        json!({ "account_id": "acc-a", "pinned_at": 2_000 })
    );
    assert_eq!(
        host.value("affinity:sess-1:codex"),
        json!({ "account_id": "acc-b", "pinned_at": 2_000 })
    );
    assert_eq!(
        host.value("account:acc-b"),
        json!({ "id": "acc-b", "vendor": "codex", "label": "acc-b-label", "identity": "b@example.com", "created_at": 1_000 })
    );
}

#[tokio::test]
async fn a_new_store_loads_accounts_preferences_and_affinity_back() {
    let host = TestHost::new().await;
    let store = two_accounts_with_preference_and_affinity(&host).await;
    let reloaded = Arc::new(PoolStore::new(host.capture_context()));
    reloaded.load().await.unwrap();
    let accounts = reloaded.list_accounts(None).unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0], store.get_account("acc-a").unwrap().unwrap());
    assert_eq!(accounts[1].vendor, Vendor::Codex);
    assert_eq!(accounts[0].created_at, 1_000);
    assert_eq!(
        reloaded.get_preference(Vendor::Claude).unwrap().as_deref(),
        Some("acc-a")
    );
    assert_eq!(
        reloaded
            .get_session_affinity("sess-1", Vendor::Codex)
            .unwrap()
            .as_deref(),
        Some("acc-b")
    );
    assert!(host.log.deletes().is_empty());
}

fn seed_leftovers(host: &TestHost) {
    for (key, value) in [
        (
            "account:acc-ok",
            json!({ "id": "acc-ok", "vendor": "claude", "label": "Ok", "identity": "ok@example.com", "created_at": 1 }),
        ),
        (
            "grant:acc-ok",
            json!({ "access_token": "a", "refresh_token": "r", "expires_at": 9 }),
        ),
        (
            "state:acc-ok",
            json!({ "state": "active", "reason": null, "updated_at": 2 }),
        ),
        (
            "account:acc-bad",
            json!({ "id": "acc-bad", "vendor": "claude", "label": "Bad", "identity": "bad@example.com", "created_at": 1 }),
        ),
        (
            "grant:acc-bad",
            json!({ "access_token": "b", "refresh_token": "b", "expires_at": 9 }),
        ),
        (
            "state:acc-bad",
            json!({ "state": "teleported", "reason": null, "updated_at": 2 }),
        ),
        ("preferred:claude", json!("acc-bad")),
        (
            "grant:ghost",
            json!({ "access_token": "g", "refresh_token": "g", "expires_at": 9 }),
        ),
        (
            "state:ghost",
            json!({ "state": "active", "reason": null, "updated_at": 2 }),
        ),
        (
            "account:acc-torn",
            json!({ "id": "acc-torn", "vendor": "codex", "label": "Torn", "identity": "", "created_at": 1 }),
        ),
        ("meta:acc-torn", json!("{}")),
        ("preferred:codex", json!("acc-missing")),
        (
            "affinity:sess-9:claude",
            json!({ "account_id": "acc-missing", "pinned_at": 3 }),
        ),
        ("meta:imported", json!({ "imported_at": 7 })),
        ("stray", json!(1)),
    ] {
        host.seed(key, value);
    }
}

#[tokio::test]
async fn load_sweeps_leftovers_but_keeps_what_it_cannot_read() {
    let host = TestHost::new().await;
    seed_leftovers(&host);
    let store = Arc::new(PoolStore::new(host.capture_context()));
    assert_eq!(store.load().await.unwrap(), vec!["acc-bad".to_owned()]);
    assert_eq!(store.list_accounts(None).unwrap().len(), 1);
    assert_eq!(store.get_preference(Vendor::Codex).unwrap(), None);
    assert_eq!(store.get_preference(Vendor::Claude).unwrap(), None);
    assert_eq!(
        store
            .get_session_affinity("sess-9", Vendor::Claude)
            .unwrap(),
        None
    );
    assert_eq!(
        host.keys(),
        vec![
            "account:acc-bad",
            "account:acc-ok",
            "grant:acc-bad",
            "grant:acc-ok",
            "meta:imported",
            "preferred:claude",
            "state:acc-bad",
            "state:acc-ok",
        ]
    );
    assert_eq!(
        host.deleted_keys(),
        vec![
            "account:acc-torn",
            "affinity:sess-9:claude",
            "grant:ghost",
            "meta:acc-torn",
            "preferred:codex",
            "state:ghost",
            "stray",
        ]
    );
}

#[tokio::test]
async fn load_keeps_the_import_marker_so_a_second_import_is_refused() {
    let host = TestHost::new().await;
    host.seed("meta:imported", json!({ "imported_at": 7 }));
    let store = Arc::new(PoolStore::new(host.capture_context()));
    assert_eq!(store.load().await.unwrap(), Vec::<String>::new());
    assert_eq!(host.keys(), vec!["meta:imported"]);
    assert_eq!(
        store.import(ImportBatch::default()).await,
        Err(StoreError::AlreadyImported)
    );
}

fn legacy_batch() -> ImportBatch {
    ImportBatch {
        accounts: vec![
            ImportAccount {
                id: "legacy-1".to_owned(),
                vendor: Vendor::Claude,
                label: "Claude Main".to_owned(),
                identity: "aria@example.com".to_owned(),
                state: AccountState::Active,
                grant: grant("legacy-access", "legacy-refresh", 1_700_000_000),
                vendor_meta_json: "{}".to_owned(),
                quarantine_reason: None,
                updated_at: 1_700_000_000,
            },
            ImportAccount {
                id: "legacy-2".to_owned(),
                vendor: Vendor::Claude,
                label: "Claude Paused".to_owned(),
                identity: "aria@example.com".to_owned(),
                state: AccountState::Quarantined,
                grant: grant("paused-access", "paused-refresh", 1),
                vendor_meta_json: "{}".to_owned(),
                quarantine_reason: Some("invalid_grant".to_owned()),
                updated_at: 1_650_000_000,
            },
        ],
        preferences: vec![
            ImportPreference {
                vendor: Vendor::Claude,
                account_id: "legacy-2".to_owned(),
            },
            ImportPreference {
                vendor: Vendor::Codex,
                account_id: "legacy-1".to_owned(),
            },
        ],
    }
}

#[tokio::test]
async fn import_writes_the_legacy_accounts_once_and_refuses_a_second_time() {
    let host = TestHost::new().await;
    let store = host.store().await;
    let batch = legacy_batch();
    store.import(batch.clone()).await.unwrap();
    let accounts = store.list_accounts(None).unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0].grant.access_token.expose(), "legacy-access");
    assert_eq!(accounts[0].created_at, 1_700_000_000);
    assert_eq!(accounts[1].state, AccountState::Quarantined);
    assert_eq!(
        store.get_preference(Vendor::Claude).unwrap().as_deref(),
        Some("legacy-2")
    );
    assert_eq!(store.get_preference(Vendor::Codex).unwrap(), None);
    assert_eq!(
        host.value("meta:imported"),
        json!({ "imported_at": 1_700_000_000 })
    );
    assert_eq!(store.import(batch).await, Err(StoreError::AlreadyImported));
    assert_eq!(host.log.puts_in(NAMESPACE).len(), 10);

    let reloaded = Arc::new(PoolStore::new(host.capture_context()));
    reloaded.load().await.unwrap();
    assert_eq!(reloaded.list_accounts(None).unwrap().len(), 2);
    assert_eq!(
        reloaded.import(ImportBatch::default()).await,
        Err(StoreError::AlreadyImported)
    );
}

#[tokio::test]
async fn deleting_an_account_removes_its_keys_first_and_cascades_preference_and_affinity() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-a", Vendor::Claude, "a@example.com", 9_000).await;
    stage_and_activate(&store, "acc-b", Vendor::Claude, "b@example.com", 9_000).await;
    store.set_preference(Vendor::Claude, "acc-a").await.unwrap();
    store
        .set_session_affinity("sess-1", Vendor::Claude, "acc-a", 2_000)
        .await
        .unwrap();
    store
        .set_session_affinity("sess-2", Vendor::Claude, "acc-b", 2_000)
        .await
        .unwrap();
    store.delete_account("acc-a").await.unwrap();
    let mut deleted = host.log.deletes();
    assert_eq!(
        deleted.remove(0),
        (NAMESPACE.to_owned(), "account:acc-a".to_owned())
    );
    deleted.sort();
    assert_eq!(
        deleted,
        vec![
            (NAMESPACE.to_owned(), "affinity:sess-1:claude".to_owned()),
            (NAMESPACE.to_owned(), "grant:acc-a".to_owned()),
            (NAMESPACE.to_owned(), "meta:acc-a".to_owned()),
            (NAMESPACE.to_owned(), "preferred:claude".to_owned()),
            (NAMESPACE.to_owned(), "state:acc-a".to_owned()),
        ]
    );
    assert!(store.get_account("acc-a").unwrap().is_none());
    assert_eq!(store.get_preference(Vendor::Claude).unwrap(), None);
    assert_eq!(
        store
            .get_session_affinity("sess-1", Vendor::Claude)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .get_session_affinity("sess-2", Vendor::Claude)
            .unwrap()
            .as_deref(),
        Some("acc-b")
    );
    assert_eq!(
        store.delete_account("acc-a").await,
        Err(StoreError::NotFound("acc-a".to_owned()))
    );
}

#[tokio::test]
async fn closing_a_session_deletes_its_affinity_keys() {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    let store = plugin.store();
    stage_and_activate(store, "acc-a", Vendor::Claude, "a@example.com", 9_000).await;
    stage_and_activate(store, "acc-b", Vendor::Codex, "b@example.com", 9_000).await;
    plugin
        .quota()
        .bind_session_affinity("sess-1", Vendor::Claude, "acc-a", 2_000)
        .await
        .unwrap();
    plugin
        .quota()
        .bind_session_affinity("sess-1", Vendor::Codex, "acc-b", 2_000)
        .await
        .unwrap();
    plugin
        .quota()
        .bind_session_affinity("sess-2", Vendor::Claude, "acc-a", 2_000)
        .await
        .unwrap();

    host.kernel
        .emit(
            TOPIC_SESSION_CLOSED,
            Payload::json(&json!({ "room_id": "room-1", "closed": ["sess-1"] })).unwrap(),
        )
        .await
        .unwrap();
    let mut deleted = host.log.deletes();
    deleted.sort();
    assert_eq!(
        deleted,
        vec![
            (NAMESPACE.to_owned(), "affinity:sess-1:claude".to_owned()),
            (NAMESPACE.to_owned(), "affinity:sess-1:codex".to_owned()),
        ]
    );
    assert_eq!(
        store
            .get_session_affinity("sess-1", Vendor::Claude)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .get_session_affinity("sess-2", Vendor::Claude)
            .unwrap()
            .as_deref(),
        Some("acc-a")
    );
}

async fn start_gated_refresh(
    store: &Arc<PoolStore>,
) -> (
    Arc<MockAdapter>,
    JoinHandle<Result<AccountRecord, RefreshError>>,
) {
    let adapter = Arc::new(MockAdapter::gated(
        Vendor::Claude,
        "refreshed-access",
        "refreshed-refresh",
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
    ));
    let manager = Arc::new(RefreshManager::new(
        Arc::clone(store),
        RefreshConfig::default(),
    ));
    let (m1, a1) = (Arc::clone(&manager), Arc::clone(&adapter));
    let refresh = tokio::spawn(async move {
        m1.refresh_account("acc-1", a1.as_ref(), RefreshMode::Force, 1_400)
            .await
    });
    adapter.entered().notified().await;
    (adapter, refresh)
}

async fn reconnect_sign_in(oauth: &Arc<OAuthManager>, vendor: &MockOAuthAdapter) -> String {
    oauth
        .start_sign_in(
            StartSignInReq {
                vendor: Vendor::Claude,
                label: String::new(),
                reconnect_account_id: Some("acc-1".to_owned()),
                redirect_uri: None,
                loopback_callback_id: None,
            },
            vendor,
            1_450,
        )
        .await
        .unwrap()
        .attempt_id
}

#[tokio::test]
async fn reconnect_waits_for_a_refresh_in_flight_and_its_grant_is_the_one_kept() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-1", Vendor::Claude, "aria@example.com", 1_500).await;
    let (adapter, refresh) = start_gated_refresh(&store).await;
    assert_eq!(
        store
            .get_account("acc-1")
            .unwrap()
            .unwrap()
            .grant
            .access_token
            .expose(),
        "access-acc-1-v1"
    );

    let vendor = MockOAuthAdapter::new(Vendor::Claude, "aria@example.com");
    let oauth = Arc::new(OAuthManager::new(Arc::clone(&store)));
    let attempt_id = reconnect_sign_in(&oauth, &vendor).await;
    let (o2, v2) = (Arc::clone(&oauth), vendor);
    let reconnect = tokio::spawn(async move {
        o2.submit_callback(
            SubmitCallbackReq {
                attempt_id,
                input: "code".to_owned(),
            },
            &v2,
            1_455,
        )
        .await
    });
    tokio::task::yield_now().await;
    assert!(!reconnect.is_finished());

    adapter.release().notify_one();
    let refreshed = refresh.await.unwrap().unwrap();
    assert_eq!(refreshed.grant.access_token.expose(), "refreshed-access");
    let reconnected = reconnect.await.unwrap().unwrap();
    assert_eq!(reconnected.status, SignInStatus::Connected);
    let kept = store.get_account("acc-1").unwrap().unwrap();
    assert_eq!(
        kept.grant.access_token.expose(),
        "sk-ant-oat01-top-secret-access"
    );
    assert_eq!(
        host.value("grant:acc-1")["access_token"],
        json!("sk-ant-oat01-top-secret-access")
    );
}

#[tokio::test]
async fn a_stale_failure_leaves_the_fresh_grant_alone() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-1", Vendor::Claude, "aria@example.com", 1_500).await;
    let stale = QuarantineRequest {
        id: "acc-1".to_owned(),
        failed_access_token: SecretString::new("access-acc-1-v1"),
        state: AccountState::SignInExpired,
        reason: "refresh_token_expired".to_owned(),
        now: 1_600,
    };
    store
        .reconnect_account(ReconnectRequest {
            id: "acc-1".to_owned(),
            expected_identity: "aria@example.com".to_owned(),
            grant: grant("fresh-access", "fresh-refresh", 9_000),
            vendor_meta_json: None,
            now: 1_550,
        })
        .await
        .unwrap();
    assert_eq!(store.quarantine_account(stale).await.unwrap(), None);
    let record = store.get_account("acc-1").unwrap().unwrap();
    assert_eq!(record.state, AccountState::Active);
    assert_eq!(record.grant.access_token.expose(), "fresh-access");
    assert_eq!(
        host.storage.entries_in(NAMESPACE)[3].1["updated_at"],
        json!(1_550)
    );
}
