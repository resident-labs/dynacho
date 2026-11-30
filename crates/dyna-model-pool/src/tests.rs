use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nacho_kernel::BoxFuture;
use tokio::sync::Notify;

use crate::refresh::{RefreshConfig, RefreshError, RefreshManager, RefreshMode};
use crate::store::{
    AccountRecord, AccountState, NewAccount, PoolStore, QuarantineRequest, ReconnectRequest,
    SecretString, StoreError, TokenGrant, Vendor,
};
use crate::vendor::{RefreshOutcome, VendorAdapter, VendorError};

fn unique_temp_db(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "dyna-model-pool-{tag}-{}-{nanos}.db",
        std::process::id()
    ))
}

fn make_new_account(id: &str, vendor: Vendor, identity: &str, expires_at: i64) -> NewAccount {
    NewAccount {
        id: id.to_owned(),
        vendor,
        label: format!("{id}-label"),
        identity: identity.to_owned(),
        grant: TokenGrant {
            access_token: SecretString::new(format!("access-{id}-v1")),
            refresh_token: SecretString::new(format!("refresh-{id}-v1")),
            expires_at,
        },
        vendor_meta_json: "{}".to_owned(),
    }
}

fn stage_and_activate(store: &PoolStore, id: &str, vendor: Vendor, identity: &str, expires_at: i64) {
    store
        .stage_account(make_new_account(id, vendor, identity, expires_at), 1_000)
        .unwrap();
    store.activate_account(id, 1_001).unwrap();
}

fn make_grant(access: &str, refresh: &str, expires_at: i64) -> TokenGrant {
    TokenGrant {
        access_token: SecretString::new(access),
        refresh_token: SecretString::new(refresh),
        expires_at,
    }
}

struct MockAdapter {
    vendor: Vendor,
    refresh_calls: AtomicUsize,
    refresh_result: Mutex<Result<RefreshOutcome, VendorError>>,
    refresh_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl MockAdapter {
    fn rotating(vendor: Vendor, access: &str, refresh: &str, expires_at: i64) -> Self {
        Self {
            vendor,
            refresh_calls: AtomicUsize::new(0),
            refresh_result: Mutex::new(Ok(RefreshOutcome {
                grant: TokenGrant {
                    access_token: SecretString::new(access),
                    refresh_token: SecretString::new(refresh),
                    expires_at,
                },
                vendor_meta_json: None,
            })),
            refresh_gate: None,
        }
    }

    fn failing_refresh(vendor: Vendor, err: VendorError) -> Self {
        Self {
            vendor,
            refresh_calls: AtomicUsize::new(0),
            refresh_result: Mutex::new(Err(err)),
            refresh_gate: None,
        }
    }
}

impl VendorAdapter for MockAdapter {
    fn vendor_id(&self) -> Vendor {
        self.vendor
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
}

#[tokio::test]
async fn rotation_safety_keeps_old_grant_when_sqlite_save_fails() {
    let db_path = unique_temp_db("rotation-safety");
    let store = Arc::new(PoolStore::open(&db_path).unwrap());
    stage_and_activate(&store, "acc-1", Vendor::Claude, "aria@example.com", 1_500);
    store
        .exec_raw(
            "CREATE TRIGGER fail_token_update
             BEFORE UPDATE ON accounts
             BEGIN
                 SELECT RAISE(ABORT, 'simulated disk full');
             END;",
        )
        .unwrap();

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
    assert!(matches!(err, RefreshError::PersistFailed(StoreError::Sqlite(_))));
    assert_eq!(adapter.refresh_calls.load(Ordering::SeqCst), 1);

    let in_mem = store.get_account("acc-1").unwrap().unwrap();
    assert_eq!(in_mem.state, AccountState::Active);
    assert_eq!(in_mem.grant.access_token.expose(), "access-acc-1-v1");
    assert_eq!(in_mem.grant.refresh_token.expose(), "refresh-acc-1-v1");

    let reopened = PoolStore::open(&db_path).unwrap();
    let on_disk = reopened.get_account("acc-1").unwrap().unwrap();
    assert_eq!(on_disk.grant.access_token.expose(), "access-acc-1-v1");
    assert_eq!(on_disk.grant.refresh_token.expose(), "refresh-acc-1-v1");

    store.exec_raw("DROP TRIGGER fail_token_update;").unwrap();
    let recovered = manager
        .refresh_account("acc-1", &adapter, RefreshMode::OnDemand, 1_400)
        .await
        .unwrap();
    assert_eq!(recovered.grant.access_token.expose(), "rotated-access-v2");
    assert_eq!(recovered.grant.refresh_token.expose(), "rotated-refresh-v2");
    let _ = std::fs::remove_file(&db_path);
}

#[tokio::test]
async fn single_flight_refresh_deduplicates_concurrent_callers() {
    let store = Arc::new(PoolStore::in_memory().unwrap());
    stage_and_activate(&store, "acc-sf", Vendor::Codex, "user@example.com", 1_500);
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let adapter = Arc::new(MockAdapter {
        vendor: Vendor::Codex,
        refresh_calls: AtomicUsize::new(0),
        refresh_result: Mutex::new(Ok(RefreshOutcome {
            grant: TokenGrant {
                access_token: SecretString::new("fresh-access"),
                refresh_token: SecretString::new("fresh-refresh"),
                expires_at: 9_000,
            },
            vendor_meta_json: None,
        })),
        refresh_gate: Some((Arc::clone(&entered), Arc::clone(&release))),
    });
    let manager = Arc::new(RefreshManager::new(
        Arc::clone(&store),
        RefreshConfig::default(),
    ));

    let (m1, a1) = (Arc::clone(&manager), Arc::clone(&adapter));
    let t1 = tokio::spawn(async move {
        m1.refresh_account("acc-sf", a1.as_ref(), RefreshMode::OnDemand, 1_400)
            .await
    });
    entered.notified().await;

    let (m2, a2) = (Arc::clone(&manager), Arc::clone(&adapter));
    let t2 = tokio::spawn(async move {
        m2.refresh_account("acc-sf", a2.as_ref(), RefreshMode::OnDemand, 1_400)
            .await
    });
    tokio::task::yield_now().await;
    release.notify_one();

    let r1 = t1.await.unwrap().unwrap();
    let r2 = t2.await.unwrap().unwrap();
    assert_eq!(adapter.refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(r1.grant.access_token.expose(), "fresh-access");
    assert_eq!(r2.grant.access_token.expose(), "fresh-access");
}

#[tokio::test]
async fn quarantine_marks_rejected_tokens_sign_in_expired_or_quarantined() {
    let store = Arc::new(PoolStore::in_memory().unwrap());
    stage_and_activate(&store, "acc-exp", Vendor::Claude, "a@example.com", 1_200);
    stage_and_activate(&store, "acc-inv", Vendor::Claude, "b@example.com", 1_200);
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
    let store = Arc::new(PoolStore::in_memory().unwrap());
    stage_and_activate(&store, "acc-net", Vendor::Claude, "b@example.com", 1_200);
    let manager = RefreshManager::new(Arc::clone(&store), RefreshConfig::default());
    let adapter = MockAdapter::failing_refresh(
        Vendor::Claude,
        VendorError::Network("timeout".to_owned()),
    );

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
    assert!(matches!(blocked, RefreshError::BackedOff { retry_at: 1_130, .. }));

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
    let store = Arc::new(PoolStore::in_memory().unwrap());
    stage_and_activate(&store, "acc-dr", Vendor::Claude, "d@example.com", 1_200);
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let adapter = Arc::new(MockAdapter {
        vendor: Vendor::Claude,
        refresh_calls: AtomicUsize::new(0),
        refresh_result: Mutex::new(Ok(RefreshOutcome {
            grant: TokenGrant {
                access_token: SecretString::new("a2"),
                refresh_token: SecretString::new("r2"),
                expires_at: 5_000,
            },
            vendor_meta_json: None,
        })),
        refresh_gate: Some((Arc::clone(&entered), Arc::clone(&release))),
    });
    let manager = Arc::new(RefreshManager::new(
        Arc::clone(&store),
        RefreshConfig::default(),
    ));

    let (m1, a1) = (Arc::clone(&manager), Arc::clone(&adapter));
    let inflight = tokio::spawn(async move {
        m1.refresh_account("acc-dr", a1.as_ref(), RefreshMode::Scheduled, 1_100)
            .await
    });
    entered.notified().await;

    let m2 = Arc::clone(&manager);
    let drain_task = tokio::spawn(async move {
        m2.begin_shutdown_drain(Duration::from_secs(1)).await
    });
    tokio::task::yield_now().await;
    assert!(manager.is_draining());

    let rejected = manager
        .refresh_account("acc-dr", adapter.as_ref(), RefreshMode::Scheduled, 1_100)
        .await
        .unwrap_err();
    assert!(matches!(rejected, RefreshError::ShuttingDown));

    release.notify_one();
    assert!(inflight.await.unwrap().is_ok());
    assert!(drain_task.await.unwrap());
}

#[test]
fn durable_preference_survives_reopen_and_file_is_0600() {
    let db_path = unique_temp_db("prefs");
    {
        let store = PoolStore::open(&db_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        stage_and_activate(&store, "acc-a", Vendor::Claude, "a@example.com", 9_000);
        stage_and_activate(&store, "acc-b", Vendor::Claude, "b@example.com", 9_000);
        store.set_preference(Vendor::Claude, "acc-b", 2_000).unwrap();
    }

    let reopened = PoolStore::open(&db_path).unwrap();
    assert_eq!(
        reopened.get_preference(Vendor::Claude).unwrap().as_deref(),
        Some("acc-b")
    );
    let _ = std::fs::remove_file(&db_path);
}

#[test]
fn staged_account_transitions_to_active_on_activation() {
    let store = PoolStore::in_memory().unwrap();
    let staged = store
        .stage_account(
            make_new_account("acc-1", Vendor::Claude, "Aria@Example.com", 2_000),
            1_000,
        )
        .unwrap();
    assert_eq!(staged.state, AccountState::Staged);
    assert_eq!(staged.registration_epoch, 1);

    let active = store.activate_account("acc-1", 1_100).unwrap();
    assert_eq!(active.state, AccountState::Active);
}

#[test]
fn atomic_reconnect_checks_identity_and_bumps_epoch() {
    let store = PoolStore::in_memory().unwrap();
    stage_and_activate(&store, "acc-1", Vendor::Claude, "Aria@Example.com", 2_000);
    store
        .quarantine_account(QuarantineRequest {
            id: "acc-1".to_owned(),
            expected_epoch: 1,
            state: AccountState::Quarantined,
            reason: "invalid_grant".to_owned(),
            now: 1_200,
        })
        .unwrap();

    let wrong = store.reconnect_account(ReconnectRequest {
        id: "acc-1".to_owned(),
        expected_identity: "other@example.com".to_owned(),
        grant: make_grant("bad", "bad", 9_000),
        vendor_meta_json: None,
        now: 1_300,
    });
    assert!(matches!(wrong, Err(StoreError::IdentityMismatch { .. })));

    let reconnected = store
        .reconnect_account(ReconnectRequest {
            id: "acc-1".to_owned(),
            expected_identity: "aria@example.com".to_owned(),
            grant: make_grant("reconnected-access", "reconnected-refresh", 9_000),
            vendor_meta_json: None,
            now: 1_400,
        })
        .unwrap();
    assert_eq!(reconnected.state, AccountState::Active);
    assert_eq!(reconnected.registration_epoch, 2);
    assert!(reconnected.quarantine_reason.is_none());

    let stale = store.save_refreshed_grant("acc-1", 1, make_grant("stale", "stale", 3_000), 1_500);
    assert!(matches!(stale, Err(StoreError::EpochMismatch { .. })));
}

#[test]
fn secrets_never_appear_in_debug_output() {
    let store = PoolStore::in_memory().unwrap();
    stage_and_activate(
        &store,
        "acc-sec",
        Vendor::Claude,
        "aria@example.com",
        9_000_000_000,
    );
    let acc = store.get_account("acc-sec").unwrap().unwrap();
    let debug_text = format!("{acc:?}");
    assert!(!debug_text.contains("access-acc-sec-v1"));
    assert!(!debug_text.contains("refresh-acc-sec-v1"));
}

#[tokio::test]
async fn force_if_unchanged_refreshes_non_expired_and_deduplicates() {
    let store = Arc::new(PoolStore::in_memory().unwrap());
    stage_and_activate(&store, "acc-401", Vendor::Claude, "u@example.com", 9_000);
    let initial = store.get_account("acc-401").unwrap().unwrap();
    let manager = RefreshManager::new(Arc::clone(&store), RefreshConfig::default());
    let adapter = MockAdapter::rotating(Vendor::Claude, "a-new", "r-new", 12_000);

    let mode = RefreshMode::ForceIfUnchanged {
        expected_updated_at: initial.updated_at,
    };
    let refreshed = manager
        .refresh_account("acc-401", &adapter, mode, 2_000)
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
