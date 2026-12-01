use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nacho_contracts::llm::{ChatMessage, CompleteReq, CompleteRes, ModelConfig};
use nacho_kernel::{BoxFuture, Payload, PluginInstance};
use serde_json::json;

use crate::quota::{
    AdmissionConfig, QuotaError, QuotaRouter, RouteRequest, SelectionReason, now_unix_ms,
};
use crate::refresh::{RefreshConfig, RefreshManager, RefreshMode};
use crate::store::{
    AccountRecord, AccountState, AccountSummary, NAMESPACE, PoolStore, QuarantineRequest,
    ReconnectRequest, SecretString, StoreError, Vendor,
};
use crate::test_support::{TestHost, new_account, stage_and_activate};
use crate::tests::{MockAdapter, grant, weekly_reading};
use crate::vendor::{
    ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq, StartOAuthRes,
    VendorAdapter, VendorError, VendorRegistry,
};
use crate::{DynaModelPoolPlugin, SERVICE_NAME};

struct ReconnectingAdapter {
    store: Arc<PoolStore>,
    calls: AtomicUsize,
}

impl VendorAdapter for ReconnectingAdapter {
    fn vendor_id(&self) -> Vendor {
        Vendor::Claude
    }

    fn complete<'a>(
        &'a self,
        _account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.store
                .reconnect_account(ReconnectRequest {
                    id: "acc-1".to_owned(),
                    expected_identity: "aria@example.com".to_owned(),
                    grant: grant("fresh-access", "fresh-refresh", 9_000),
                    vendor_meta_json: None,
                    now: 1_600,
                })
                .await
                .unwrap();
            Err(VendorError::HttpStatus {
                status: 429,
                code: "rate_limit_error".to_owned(),
                message: "slow down".to_owned(),
                retry_after_secs: Some(600),
            })
        })
    }

    fn refresh<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("refresh")) })
    }

    fn fetch_usage<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<QuotaReading, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("fetch_usage")) })
    }

    fn start_oauth<'a>(
        &'a self,
        _req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("start_oauth")) })
    }

    fn exchange_oauth<'a>(
        &'a self,
        _req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("exchange_oauth")) })
    }
}

fn sample_complete_req(session_id: Option<&str>) -> CompleteReq {
    CompleteReq {
        config: nacho_contracts::llm::ModelConfig {
            provider: SERVICE_NAME.to_owned(),
            model: "claude-sonnet-4".to_owned(),
            base_url: None,
            api_key: None,
            max_tokens: None,
            reasoning_effort: None,
        },
        messages: vec![ChatMessage {
            role: "user".to_owned(),
            content: "hi".to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }],
        tools: Vec::new(),
        stream_session_id: session_id.map(str::to_owned),
    }
}

#[tokio::test]
async fn preference_survives_a_reload_and_falls_back_during_a_cooldown() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-a", Vendor::Claude, "a@example.com", 9_000).await;
    stage_and_activate(&store, "acc-b", Vendor::Claude, "b@example.com", 9_000).await;
    store.set_preference(Vendor::Claude, "acc-b").await.unwrap();

    let reloaded = host.store().await;
    assert_eq!(
        reloaded.get_preference(Vendor::Claude).unwrap().as_deref(),
        Some("acc-b")
    );
    let router = QuotaRouter::new(Arc::clone(&reloaded), AdmissionConfig::default());
    let req = RouteRequest {
        vendor: Vendor::Claude,
        model: "claude-sonnet-4".to_owned(),
        session_id: None,
    };
    let sel = router.select_account(&req, &HashSet::new(), 2_500).unwrap();
    assert_eq!(sel.account.id, "acc-b");
    assert_eq!(sel.reason, SelectionReason::Preferred);

    router
        .record_cooldown_until_ms("acc-b", None, 3_000_000, "rate_limit")
        .unwrap();
    let fallback = router.select_account(&req, &HashSet::new(), 2_500).unwrap();
    assert_eq!(fallback.account.id, "acc-a");
    assert_eq!(fallback.reason, SelectionReason::SoonestReset);
}

#[tokio::test]
async fn staged_account_is_unroutable_until_activated() {
    let host = TestHost::new().await;
    let store = host.store().await;
    let staged = store
        .stage_account(
            new_account("acc-1", Vendor::Claude, "Aria@Example.com", 2_000),
            1_000,
        )
        .await
        .unwrap();
    assert_eq!(staged.state, AccountState::Staged);
    assert_eq!(staged.created_at, 1_000);

    let router = QuotaRouter::new(Arc::clone(&store), AdmissionConfig::default());
    let req = RouteRequest {
        vendor: Vendor::Claude,
        model: "claude-sonnet-4".to_owned(),
        session_id: None,
    };
    assert!(matches!(
        router.select_account(&req, &HashSet::new(), 1_500),
        Err(QuotaError::NoAccounts(Vendor::Claude))
    ));

    let active = store.activate_account("acc-1", 1_100).await.unwrap();
    assert_eq!(active.state, AccountState::Active);
    assert_eq!(
        store.activate_account("acc-1", 1_102).await,
        Err(StoreError::InvalidState {
            id: "acc-1".to_owned(),
            expected: "staged",
            actual: "active".to_owned(),
        })
    );
    let picked = router.select_account(&req, &HashSet::new(), 1_500).unwrap();
    assert_eq!(picked.account.id, "acc-1");
}

#[tokio::test]
async fn reconnect_checks_identity_and_restores_an_active_account() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-1", Vendor::Claude, "Aria@Example.com", 2_000).await;
    store
        .quarantine_account(QuarantineRequest {
            id: "acc-1".to_owned(),
            failed_access_token: SecretString::new("access-acc-1-v1"),
            state: AccountState::Quarantined,
            reason: "invalid_grant".to_owned(),
            now: 1_200,
        })
        .await
        .unwrap()
        .unwrap();

    let wrong = store
        .reconnect_account(ReconnectRequest {
            id: "acc-1".to_owned(),
            expected_identity: "other@example.com".to_owned(),
            grant: grant("bad", "bad", 9_000),
            vendor_meta_json: None,
            now: 1_300,
        })
        .await;
    assert!(matches!(wrong, Err(StoreError::IdentityMismatch { .. })));

    let reconnected = store
        .reconnect_account(ReconnectRequest {
            id: "acc-1".to_owned(),
            expected_identity: "aria@example.com".to_owned(),
            grant: grant("reconnected-access", "reconnected-refresh", 9_000),
            vendor_meta_json: Some(json_meta()),
            now: 1_400,
        })
        .await
        .unwrap();
    assert_eq!(reconnected.state, AccountState::Active);
    assert!(reconnected.quarantine_reason.is_none());
    assert_eq!(reconnected.vendor_meta_json, json_meta());
    assert_eq!(reconnected.identity, "Aria@Example.com");
    assert_eq!(
        host.storage.entries_in(NAMESPACE)[3].1["updated_at"],
        serde_json::json!(1_400)
    );
}

fn json_meta() -> String {
    serde_json::json!({ "organization": "org-1" }).to_string()
}

#[tokio::test]
async fn soonest_reset_routing_prefers_earlier_deadline() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-early", Vendor::Claude, "e@example.com", 9_000).await;
    stage_and_activate(&store, "acc-late", Vendor::Claude, "l@example.com", 9_000).await;
    let router = QuotaRouter::new(Arc::clone(&store), AdmissionConfig::default());

    router
        .publish_reading("acc-early", weekly_reading(2_000, 40.0, 5_600))
        .unwrap();
    router
        .publish_reading("acc-late", weekly_reading(2_000, 10.0, 88_400))
        .unwrap();

    let req = RouteRequest {
        vendor: Vendor::Claude,
        model: "claude-opus-4".to_owned(),
        session_id: None,
    };
    let picked = router.select_account(&req, &HashSet::new(), 2_100).unwrap();
    assert_eq!(picked.account.id, "acc-early");
    assert_eq!(picked.reason, SelectionReason::SoonestReset);
}

#[tokio::test]
async fn soft_pin_durable_affinity_model_cooldown_and_request_local_refusal() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-a", Vendor::Claude, "a@example.com", 9_000).await;
    stage_and_activate(&store, "acc-b", Vendor::Claude, "b@example.com", 9_000).await;
    let router = QuotaRouter::new(Arc::clone(&store), AdmissionConfig::default());
    let opus = RouteRequest {
        vendor: Vendor::Claude,
        model: "claude-opus-4".to_owned(),
        session_id: Some("sess-1".to_owned()),
    };

    router
        .bind_session_affinity("sess-1", Vendor::Claude, "acc-b", 2_100)
        .await
        .unwrap();
    let aff = router
        .select_account(&opus, &HashSet::new(), 2_100)
        .unwrap();
    assert_eq!(aff.account.id, "acc-b");
    assert_eq!(aff.reason, SelectionReason::DurableAffinity);

    router
        .set_soft_pin("sess-1", Vendor::Claude, "acc-a")
        .unwrap();
    let pin = router
        .select_account(&opus, &HashSet::new(), 2_100)
        .unwrap();
    assert_eq!(pin.account.id, "acc-a");
    assert_eq!(pin.reason, SelectionReason::SoftPin);

    router
        .record_cooldown_until_ms("acc-a", Some("claude-opus-4"), 3_000_000, "model_429")
        .unwrap();
    assert_eq!(
        router
            .select_account(&opus, &HashSet::new(), 2_100)
            .unwrap()
            .account
            .id,
        "acc-b"
    );
    let sonnet = RouteRequest {
        vendor: Vendor::Claude,
        model: "claude-sonnet-4".to_owned(),
        session_id: Some("sess-1".to_owned()),
    };
    assert_eq!(
        router
            .select_account(&sonnet, &HashSet::new(), 2_100)
            .unwrap()
            .account
            .id,
        "acc-a"
    );

    router.record_quota_refusal("acc-a", 2_100).unwrap();
    let mut tried = HashSet::new();
    tried.insert("acc-a".to_owned());
    assert_eq!(
        router
            .select_account(&sonnet, &tried, 2_100)
            .unwrap()
            .account
            .id,
        "acc-b"
    );
    assert_eq!(
        router
            .select_account(&sonnet, &HashSet::new(), 2_100)
            .unwrap()
            .account
            .id,
        "acc-a"
    );
}

#[tokio::test]
async fn admission_wait_holds_short_cooldown_and_is_cancel_safe() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(
        &store,
        "acc-1",
        Vendor::Codex,
        "c@example.com",
        9_000_000_000,
    )
    .await;
    let router = QuotaRouter::new(
        Arc::clone(&store),
        AdmissionConfig {
            max_cooldown: Duration::from_secs(5),
            max_jitter: Duration::from_millis(5),
        },
    );
    let req = RouteRequest {
        vendor: Vendor::Codex,
        model: "gpt-5-codex".to_owned(),
        session_id: None,
    };

    router
        .record_cooldown_until_ms("acc-1", None, now_unix_ms() + 40, "short_429")
        .unwrap();
    let waited = router
        .select_with_admission(&req, &HashSet::new())
        .await
        .unwrap();
    assert_eq!(waited.account.id, "acc-1");

    router
        .record_cooldown_until_ms("acc-1", None, now_unix_ms() + 3_000, "longer_429")
        .unwrap();
    let cancelled = tokio::time::timeout(
        Duration::from_millis(20),
        router.select_with_admission(&req, &HashSet::new()),
    )
    .await;
    assert!(cancelled.is_err());

    router.clear_cooldowns("acc-1").unwrap();
    let after_cancel = router
        .select_with_admission(&req, &HashSet::new())
        .await
        .unwrap();
    assert_eq!(after_cancel.account.id, "acc-1");
}

async fn plugin_with(
    host: &TestHost,
    adapters: Vec<Arc<dyn VendorAdapter>>,
) -> Arc<DynaModelPoolPlugin> {
    let store = host.store().await;
    let mut registry = VendorRegistry::new();
    for adapter in adapters {
        registry.register(adapter);
    }
    let plugin = Arc::new(DynaModelPoolPlugin::with_parts(
        Arc::clone(&store),
        Arc::new(RefreshManager::new(
            Arc::clone(&store),
            RefreshConfig::default(),
        )),
        Arc::new(QuotaRouter::new(
            Arc::clone(&store),
            AdmissionConfig::default(),
        )),
        registry,
    ));
    host.mount_pool(Arc::clone(&plugin)).await;
    plugin
}

#[tokio::test]
async fn plugin_complete_binds_affinity() {
    let host = TestHost::new().await;
    let plugin = plugin_with(
        &host,
        vec![Arc::new(MockAdapter::rotating(
            Vendor::Claude,
            "a2",
            "r2",
            9_000_000_000,
        ))],
    )
    .await;
    stage_and_activate(
        plugin.store(),
        "acc-1",
        Vendor::Claude,
        "aria@example.com",
        9_000_000_000,
    )
    .await;
    let payload = Payload::json(&sample_complete_req(Some("sess-42"))).unwrap();

    let ok_payload = plugin
        .invoke_service(SERVICE_NAME, "complete", payload)
        .await
        .unwrap();
    let res: CompleteRes = ok_payload.parse_json().unwrap();
    assert_eq!(res.content, "ok-from-acc-1");
    assert_eq!(
        plugin
            .store()
            .get_session_affinity("sess-42", Vendor::Claude)
            .unwrap()
            .as_deref(),
        Some("acc-1")
    );
    assert!(
        host.storage
            .entries_in(NAMESPACE)
            .iter()
            .any(|(key, _)| key == "affinity:sess-42:claude")
    );
}

#[tokio::test]
async fn secrets_never_appear_in_debug_or_service_list_output() {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    stage_and_activate(
        plugin.store(),
        "acc-sec",
        Vendor::Claude,
        "aria@example.com",
        9_000_000_000,
    )
    .await;
    let acc = plugin.store().get_account("acc-sec").unwrap().unwrap();
    let debug_text = format!("{acc:?}");
    assert!(!debug_text.contains("access-acc-sec-v1"));
    assert!(!debug_text.contains("refresh-acc-sec-v1"));

    let list_payload = plugin
        .invoke_service(SERVICE_NAME, "list_accounts", Payload::empty())
        .await
        .unwrap();
    let list_json = String::from_utf8(list_payload.body.clone()).unwrap();
    assert!(!list_json.contains("access-acc-sec-v1"));
    assert!(!list_json.contains("refresh-acc-sec-v1"));
    let summaries: Vec<AccountSummary> = list_payload.parse_json().unwrap();
    assert_eq!(summaries.len(), 1);
}

#[tokio::test]
async fn force_if_unchanged_refreshes_non_expired_and_deduplicates() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-401", Vendor::Claude, "u@example.com", 9_000).await;
    let initial = store.get_account("acc-401").unwrap().unwrap();
    let manager = RefreshManager::new(Arc::clone(&store), RefreshConfig::default());
    let adapter = MockAdapter::rotating(Vendor::Claude, "a-new", "r-new", 12_000);

    let mode = RefreshMode::ForceIfUnchanged {
        expected_access_token: initial.grant.access_token,
    };
    let refreshed = manager
        .refresh_account("acc-401", &adapter, mode.clone(), 2_000)
        .await
        .unwrap();
    assert_eq!(refreshed.grant.access_token.expose(), "a-new");
    assert_eq!(adapter.refresh_calls.load(Ordering::SeqCst), 1);

    let deduped = manager
        .refresh_account("acc-401", &adapter, mode, 2_000)
        .await
        .unwrap();
    assert_eq!(deduped.grant.access_token.expose(), "a-new");
    assert_eq!(adapter.refresh_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_429_from_a_call_that_reconnected_meanwhile_records_no_cooldown() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(
        &store,
        "acc-1",
        Vendor::Claude,
        "aria@example.com",
        9_000_000_000,
    )
    .await;
    let adapter = Arc::new(ReconnectingAdapter {
        store: Arc::clone(&store),
        calls: AtomicUsize::new(0),
    });
    let mut registry = VendorRegistry::new();
    registry.register(Arc::clone(&adapter) as Arc<dyn VendorAdapter>);
    let plugin = Arc::new(DynaModelPoolPlugin::with_parts(
        Arc::clone(&store),
        Arc::new(RefreshManager::new(
            Arc::clone(&store),
            RefreshConfig::default(),
        )),
        Arc::new(QuotaRouter::new(
            Arc::clone(&store),
            AdmissionConfig::default(),
        )),
        registry,
    ));
    host.mount_pool(Arc::clone(&plugin)).await;

    let err = plugin
        .invoke_service(
            SERVICE_NAME,
            "complete",
            Payload::json(&sample_complete_req(None)).unwrap(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("slow down"));
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        plugin
            .store()
            .get_account("acc-1")
            .unwrap()
            .unwrap()
            .grant
            .access_token
            .expose(),
        "fresh-access"
    );
    let req = RouteRequest {
        vendor: Vendor::Claude,
        model: "claude-sonnet-4".to_owned(),
        session_id: None,
    };
    let sel = plugin
        .quota()
        .select_account(&req, &HashSet::new(), 1_700)
        .unwrap();
    assert_eq!(sel.account.id, "acc-1");
    assert_eq!(sel.reason, SelectionReason::SoonestReset);
}

#[tokio::test]
async fn routing_snapshot_marks_spent_accounts_as_spent() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-ok", Vendor::Claude, "ok@example.com", 9_000).await;
    stage_and_activate(&store, "acc-spent", Vendor::Claude, "s@example.com", 9_000).await;
    let router = QuotaRouter::new(Arc::clone(&store), AdmissionConfig::default());
    router
        .publish_reading("acc-spent", weekly_reading(2_000, 100.0, 9_000))
        .unwrap();

    let views = router
        .routing_snapshot(Vendor::Claude, "claude-sonnet-4", 2_100)
        .unwrap();
    let spent = views.iter().find(|v| v.account_id == "acc-spent").unwrap();
    assert_eq!(spent.state, "spent");
    assert_eq!(spent.rank, None);
    let ok = views.iter().find(|v| v.account_id == "acc-ok").unwrap();
    assert_eq!(ok.state, "eligible");
    assert_eq!(ok.rank, Some(1));
}

#[tokio::test]
async fn deleting_an_account_through_the_service_clears_quota_and_refresh_state() {
    let host = TestHost::new().await;
    let adapter = Arc::new(MockAdapter::failing_refresh(
        Vendor::Claude,
        VendorError::Network("timeout".to_owned()),
    ));
    let plugin = plugin_with(&host, vec![Arc::clone(&adapter) as Arc<dyn VendorAdapter>]).await;
    stage_and_activate(
        plugin.store(),
        "acc-1",
        Vendor::Claude,
        "aria@example.com",
        9_000,
    )
    .await;
    plugin
        .quota()
        .publish_reading("acc-1", weekly_reading(2_000, 10.0, 9_000))
        .unwrap();
    assert!(
        plugin
            .refresh()
            .refresh_account("acc-1", adapter.as_ref(), RefreshMode::Force, 1_100)
            .await
            .is_err()
    );
    assert!(plugin.refresh().backoff_state("acc-1").unwrap().is_some());

    plugin
        .invoke_service(
            SERVICE_NAME,
            "delete_account",
            Payload::json(&serde_json::json!({ "account_id": "acc-1" })).unwrap(),
        )
        .await
        .unwrap();
    assert!(plugin.store().get_account("acc-1").unwrap().is_none());
    assert!(plugin.refresh().backoff_state("acc-1").unwrap().is_none());
    assert_eq!(plugin.quota().get_reading("acc-1", 2_050).unwrap(), None);
    assert!(
        !host
            .storage
            .entries_in(NAMESPACE)
            .iter()
            .any(|(key, _)| key.starts_with("account:"))
    );
}
