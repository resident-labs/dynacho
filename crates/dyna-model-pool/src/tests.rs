use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_kernel::BoxFuture;
use tokio::sync::Notify;

use crate::quota::{BalanceState, LONG_WINDOW_SECONDS, QuotaReading, QuotaWindow};
use crate::refresh::{RefreshConfig, RefreshError, RefreshManager, RefreshMode};
use crate::store::{AccountRecord, AccountState, SecretString, StoreError, TokenGrant, Vendor};
use crate::test_support::{TestHost, stage_and_activate};
use crate::vendor::{
    ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq, StartOAuthRes,
    VendorAdapter, VendorError,
};

pub(crate) struct MockAdapter {
    pub(crate) vendor: Vendor,
    pub(crate) refresh_calls: AtomicUsize,
    pub(crate) complete_calls: AtomicUsize,
    pub(crate) refresh_result: Mutex<Result<RefreshOutcome, VendorError>>,
    pub(crate) refresh_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl MockAdapter {
    pub(crate) fn rotating(vendor: Vendor, access: &str, refresh: &str, expires_at: i64) -> Self {
        Self {
            vendor,
            refresh_calls: AtomicUsize::new(0),
            complete_calls: AtomicUsize::new(0),
            refresh_result: Mutex::new(Ok(RefreshOutcome {
                grant: grant(access, refresh, expires_at),
                vendor_meta_json: None,
            })),
            refresh_gate: None,
        }
    }

    pub(crate) fn gated(
        vendor: Vendor,
        access: &str,
        refresh: &str,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    ) -> Self {
        Self {
            refresh_gate: Some((entered, release)),
            ..Self::rotating(vendor, access, refresh, 9_000)
        }
    }

    pub(crate) fn failing_refresh(vendor: Vendor, err: VendorError) -> Self {
        Self {
            vendor,
            refresh_calls: AtomicUsize::new(0),
            complete_calls: AtomicUsize::new(0),
            refresh_result: Mutex::new(Err(err)),
            refresh_gate: None,
        }
    }

    pub(crate) fn entered(&self) -> Arc<Notify> {
        Arc::clone(&self.refresh_gate.as_ref().unwrap().0)
    }

    pub(crate) fn release(&self) -> Arc<Notify> {
        Arc::clone(&self.refresh_gate.as_ref().unwrap().1)
    }
}

impl VendorAdapter for MockAdapter {
    fn vendor_id(&self) -> Vendor {
        self.vendor
    }

    fn complete<'a>(
        &'a self,
        account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        let id = account.id.clone();
        Box::pin(async move {
            self.complete_calls.fetch_add(1, Ordering::SeqCst);
            Ok(CompleteRes {
                content: format!("ok-from-{id}"),
                tool_calls: Vec::new(),
                finish_reason: "stop".to_owned(),
                usage: None,
            })
        })
    }

    fn refresh<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(async move {
            self.refresh_calls.fetch_add(1, Ordering::SeqCst);
            if let Some((entered, release)) = &self.refresh_gate {
                entered.notify_one();
                release.notified().await;
            }
            self.refresh_result.lock().unwrap().clone()
        })
    }

    fn fetch_usage<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<QuotaReading, VendorError>> {
        Box::pin(async {
            Ok(QuotaReading {
                observed_at: 2_000,
                windows: Vec::new(),
                balance: BalanceState::Subscription,
            })
        })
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

pub(crate) fn grant(access: &str, refresh: &str, expires_at: i64) -> TokenGrant {
    TokenGrant {
        access_token: SecretString::new(access),
        refresh_token: SecretString::new(refresh),
        expires_at,
    }
}

pub(crate) fn weekly_reading(observed_at: i64, used_percent: f64, reset_at: i64) -> QuotaReading {
    QuotaReading {
        observed_at,
        windows: vec![QuotaWindow {
            model: None,
            window_secs: LONG_WINDOW_SECONDS * 7,
            used_percent,
            reset_at: Some(reset_at),
        }],
        balance: BalanceState::Subscription,
    }
}

#[tokio::test]
async fn rotation_safety_keeps_the_old_grant_when_the_storage_write_fails() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-1", Vendor::Claude, "aria@example.com", 1_500).await;
    host.log.fail_puts(true);
    let manager = RefreshManager::new(Arc::clone(&store), RefreshConfig::default());
    let adapter = MockAdapter::rotating(
        Vendor::Claude,
        "rotated-access-v2",
        "rotated-refresh-v2",
        9_000,
    );
    let err = manager
        .refresh_account("acc-1", &adapter, RefreshMode::OnDemand, 1_400)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        RefreshError::PersistFailed(StoreError::Storage(_))
    ));
    assert_eq!(adapter.refresh_calls.load(Ordering::SeqCst), 1);
    assert!(manager.backoff_state("acc-1").unwrap().is_some());

    let in_mem = store.get_account("acc-1").unwrap().unwrap();
    assert_eq!(in_mem.state, AccountState::Active);
    assert_eq!(in_mem.grant.access_token.expose(), "access-acc-1-v1");
    let reloaded = host.store().await;
    let on_disk = reloaded.get_account("acc-1").unwrap().unwrap();
    assert_eq!(on_disk.grant.access_token.expose(), "access-acc-1-v1");
    assert_eq!(on_disk.grant.refresh_token.expose(), "refresh-acc-1-v1");

    host.log.fail_puts(false);
    let recovered = manager
        .refresh_account("acc-1", &adapter, RefreshMode::OnDemand, 1_400)
        .await
        .unwrap();
    assert_eq!(recovered.grant.access_token.expose(), "rotated-access-v2");
    assert_eq!(recovered.grant.refresh_token.expose(), "rotated-refresh-v2");
    let after = host.store().await;
    assert_eq!(
        after
            .get_account("acc-1")
            .unwrap()
            .unwrap()
            .grant
            .access_token
            .expose(),
        "rotated-access-v2"
    );
}

#[tokio::test]
async fn single_flight_refresh_deduplicates_concurrent_callers() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-sf", Vendor::Codex, "user@example.com", 1_500).await;
    let adapter = Arc::new(MockAdapter::gated(
        Vendor::Codex,
        "fresh-access",
        "fresh-refresh",
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
    ));
    let manager = Arc::new(RefreshManager::new(
        Arc::clone(&store),
        RefreshConfig::default(),
    ));

    let (m1, a1) = (Arc::clone(&manager), Arc::clone(&adapter));
    let t1 = tokio::spawn(async move {
        m1.refresh_account("acc-sf", a1.as_ref(), RefreshMode::OnDemand, 1_400)
            .await
    });
    adapter.entered().notified().await;

    let (m2, a2) = (Arc::clone(&manager), Arc::clone(&adapter));
    let t2 = tokio::spawn(async move {
        m2.refresh_account("acc-sf", a2.as_ref(), RefreshMode::OnDemand, 1_400)
            .await
    });
    tokio::task::yield_now().await;
    adapter.release().notify_one();

    let r1 = t1.await.unwrap().unwrap();
    let r2 = t2.await.unwrap().unwrap();
    assert_eq!(adapter.refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(r1.grant.access_token.expose(), "fresh-access");
    assert_eq!(r2.grant.access_token.expose(), "fresh-access");
}

#[tokio::test]
async fn quarantine_marks_rejected_tokens_sign_in_expired_or_quarantined() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-exp", Vendor::Claude, "a@example.com", 1_200).await;
    stage_and_activate(&store, "acc-inv", Vendor::Claude, "b@example.com", 1_200).await;
    let manager = RefreshManager::new(Arc::clone(&store), RefreshConfig::default());

    let expired = MockAdapter::failing_refresh(
        Vendor::Claude,
        VendorError::InvalidGrant {
            permanent: true,
            message: "refresh_token_expired".to_owned(),
        },
    );
    let err1 = manager
        .refresh_account("acc-exp", &expired, RefreshMode::Scheduled, 1_100)
        .await
        .unwrap_err();
    assert!(matches!(
        err1,
        RefreshError::Quarantined {
            state: AccountState::SignInExpired,
            ..
        }
    ));
    assert_eq!(
        store.get_account("acc-exp").unwrap().unwrap().state,
        AccountState::SignInExpired
    );

    let invalid = MockAdapter::failing_refresh(
        Vendor::Claude,
        VendorError::InvalidGrant {
            permanent: false,
            message: "invalid_grant".to_owned(),
        },
    );
    let err2 = manager
        .refresh_account("acc-inv", &invalid, RefreshMode::Scheduled, 1_100)
        .await
        .unwrap_err();
    assert!(matches!(
        err2,
        RefreshError::Quarantined {
            state: AccountState::Quarantined,
            ..
        }
    ));
}

#[tokio::test]
async fn transient_refresh_failure_applies_exponential_backoff() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-net", Vendor::Claude, "b@example.com", 1_200).await;
    let manager = RefreshManager::new(Arc::clone(&store), RefreshConfig::default());
    let adapter =
        MockAdapter::failing_refresh(Vendor::Claude, VendorError::Network("timeout".to_owned()));

    assert!(
        manager
            .refresh_account("acc-net", &adapter, RefreshMode::Scheduled, 1_100)
            .await
            .is_err()
    );
    let first = manager.backoff_state("acc-net").unwrap().unwrap();
    assert_eq!(first.failures, 1);
    assert_eq!(first.next_allowed_at, 1_130);

    let blocked = manager
        .refresh_account("acc-net", &adapter, RefreshMode::Scheduled, 1_110)
        .await
        .unwrap_err();
    assert!(matches!(
        blocked,
        RefreshError::BackedOff {
            retry_at: 1_130,
            ..
        }
    ));

    assert!(
        manager
            .refresh_account("acc-net", &adapter, RefreshMode::Scheduled, 1_130)
            .await
            .is_err()
    );
    let second = manager.backoff_state("acc-net").unwrap().unwrap();
    assert_eq!(second.failures, 2);
    assert_eq!(second.next_allowed_at, 1_190);
}

#[tokio::test]
async fn shutdown_drain_waits_for_in_flight_and_rejects_new_scheduled() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(&store, "acc-dr", Vendor::Claude, "d@example.com", 1_200).await;
    let adapter = Arc::new(MockAdapter::gated(
        Vendor::Claude,
        "a2",
        "r2",
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
    ));
    let manager = Arc::new(RefreshManager::new(
        Arc::clone(&store),
        RefreshConfig::default(),
    ));

    let (m1, a1) = (Arc::clone(&manager), Arc::clone(&adapter));
    let inflight = tokio::spawn(async move {
        m1.refresh_account("acc-dr", a1.as_ref(), RefreshMode::Scheduled, 1_100)
            .await
    });
    adapter.entered().notified().await;

    let m2 = Arc::clone(&manager);
    let drain_task =
        tokio::spawn(async move { m2.begin_shutdown_drain(Duration::from_secs(1)).await });
    tokio::task::yield_now().await;
    assert!(manager.is_draining());

    let rejected = manager
        .refresh_account("acc-dr", adapter.as_ref(), RefreshMode::Scheduled, 1_100)
        .await
        .unwrap_err();
    assert!(matches!(rejected, RefreshError::ShuttingDown));

    adapter.release().notify_one();
    assert!(inflight.await.unwrap().is_ok());
    assert!(drain_task.await.unwrap());
}
