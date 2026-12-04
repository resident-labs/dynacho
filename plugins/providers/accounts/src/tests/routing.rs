use std::sync::Arc;

use dyna_accounts_contracts::{
    self as contracts, AccountOutcome, AccountState, AccountSwitchEvent, AcquireAccountReq,
    AcquireAccountRes, AuthKind, BalanceState, ClearSoftPinReq, PublishReadingReq, QuotaReading,
    QuotaWindow, ReportOutcomeReq, ReportOutcomeRes, SetSoftPinReq, TOPIC_ACCOUNT_SWITCH,
};
use nacho_contracts::topics;
use nacho_kernel::Payload;
use serde_json::json;

use crate::TOPIC_SESSION_CLOSED;
use crate::quota::{DEFAULT_REFUSAL_TTL_SECS, now_unix_secs};
use crate::tests::support::{FakeStorage, TestHost, sample_provider};

async fn acquire(
    host: &TestHost,
    provider_id: &str,
    session_id: Option<&str>,
    continuing: bool,
) -> AcquireAccountRes {
    let req = AcquireAccountReq {
        provider_id: provider_id.to_owned(),
        model: "claude-sonnet-4".to_owned(),
        session_id: session_id.map(str::to_owned),
        continuing,
        previous_account_id: None,
        requested_account_id: None,
        tried: Vec::new(),
    };
    host.call(contracts::ACQUIRE_ACCOUNT, serde_json::to_value(req).unwrap())
        .await
        .parse_json()
        .unwrap()
}

async fn report(host: &TestHost, req: ReportOutcomeReq) -> ReportOutcomeRes {
    host.call(contracts::REPORT_OUTCOME, serde_json::to_value(req).unwrap())
        .await
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn selection_precedence_soft_pin_beats_preferred() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    host.upsert_account("a1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", "anthropic", "Claude 2", AccountState::Active)
        .await;

    host.call(
        contracts::ACCOUNT_SET_PREFERRED,
        json!({ "account_id": "a2", "preferred": true }),
    )
    .await;
    assert_eq!(
        acquire(&host, "anthropic", Some("s1"), false).await,
        AcquireAccountRes::Use { account_id: "a2".to_owned() }
    );

    let pin = SetSoftPinReq {
        session_id: "s1".to_owned(),
        provider_id: "anthropic".to_owned(),
        account_id: "a1".to_owned(),
    };
    host.call(contracts::SET_SOFT_PIN, serde_json::to_value(pin).unwrap())
        .await;
    assert_eq!(
        acquire(&host, "anthropic", Some("s1"), false).await,
        AcquireAccountRes::Use { account_id: "a1".to_owned() }
    );

    let unpin = ClearSoftPinReq {
        session_id: "s1".to_owned(),
        provider_id: "anthropic".to_owned(),
    };
    host.call(contracts::CLEAR_SOFT_PIN, serde_json::to_value(unpin).unwrap())
        .await;
    assert_eq!(
        acquire(&host, "anthropic", Some("s1"), false).await,
        AcquireAccountRes::Use { account_id: "a2".to_owned() }
    );
}

#[tokio::test]
async fn refusal_uses_default_ttl_and_clear_limit_restores_account() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", "anthropic", "Claude 2", AccountState::Active)
        .await;
    host.call(
        contracts::ACCOUNT_SET_PREFERRED,
        json!({ "account_id": "a2", "preferred": true }),
    )
    .await;

    let before = now_unix_secs();
    report(
        &host,
        ReportOutcomeReq {
            provider_id: "anthropic".to_owned(),
            account_id: "a2".to_owned(),
            model: "claude-sonnet-4".to_owned(),
            session_id: None,
            loop_turn_id: None,
            continuing: false,
            outcome: AccountOutcome::QuotaRefusal {
                retry_after_secs: None,
                model_scoped: false,
            },
        },
    )
    .await;
    let limit = plugin.store().get_limit("a2").unwrap().unwrap();
    assert!(limit.until >= before + DEFAULT_REFUSAL_TTL_SECS);
    assert_eq!(
        acquire(&host, "anthropic", None, false).await,
        AcquireAccountRes::Use { account_id: "a1".to_owned() }
    );

    host.call(contracts::ACCOUNT_CLEAR_LIMIT, json!({ "account_id": "a2" }))
        .await;
    assert!(plugin.store().get_limit("a2").unwrap().is_none());
    assert_eq!(
        acquire(&host, "anthropic", None, false).await,
        AcquireAccountRes::Use { account_id: "a2".to_owned() }
    );
}

#[tokio::test]
async fn continuing_switch_emits_topic() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    host.upsert_account("c1", "anthropic", "c1", AccountState::Active)
        .await;
    host.upsert_account("c2", "anthropic", "c2", AccountState::Active)
        .await;
    report(
        &host,
        ReportOutcomeReq {
            provider_id: "anthropic".to_owned(),
            account_id: "c1".to_owned(),
            model: "m".to_owned(),
            session_id: Some("s1".to_owned()),
            loop_turn_id: None,
            continuing: false,
            outcome: AccountOutcome::Success,
        },
    )
    .await;

    let sw = report(
        &host,
        ReportOutcomeReq {
            provider_id: "anthropic".to_owned(),
            account_id: "c1".to_owned(),
            model: "m".to_owned(),
            session_id: Some("s1".to_owned()),
            loop_turn_id: Some(2),
            continuing: true,
            outcome: AccountOutcome::QuotaRefusal {
                retry_after_secs: Some(300),
                model_scoped: false,
            },
        },
    )
    .await;
    assert_eq!(
        sw,
        ReportOutcomeRes::Switch {
            from_account_id: "c1".to_owned()
        }
    );
    let switches = host.events.events_on(TOPIC_ACCOUNT_SWITCH);
    assert_eq!(switches.len(), 1);
    let evt: AccountSwitchEvent = serde_json::from_value(switches[0].clone()).unwrap();
    assert_eq!(evt.session_id, "s1");
    assert_eq!(evt.provider_id, "anthropic");
    assert_eq!(evt.loop_turn_id, Some(2));
}

#[tokio::test]
async fn restricted_quarantine_does_not_switch() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    host.upsert_account("g1", "antigravity", "g1", AccountState::Active)
        .await;
    host.upsert_account("g2", "antigravity", "g2", AccountState::Active)
        .await;
    report(
        &host,
        ReportOutcomeReq {
            provider_id: "antigravity".to_owned(),
            account_id: "g1".to_owned(),
            model: "gemini".to_owned(),
            session_id: Some("s2".to_owned()),
            loop_turn_id: None,
            continuing: false,
            outcome: AccountOutcome::Success,
        },
    )
    .await;

    let restricted = report(
        &host,
        ReportOutcomeReq {
            provider_id: "antigravity".to_owned(),
            account_id: "g1".to_owned(),
            model: "gemini".to_owned(),
            session_id: Some("s2".to_owned()),
            loop_turn_id: None,
            continuing: true,
            outcome: AccountOutcome::Quarantine {
                permanent: true,
                reason: "403 restricted".to_owned(),
                allow_switch: false,
            },
        },
    )
    .await;
    assert_eq!(restricted, ReportOutcomeRes::Ok);
    assert!(host.events.events_on(TOPIC_ACCOUNT_SWITCH).is_empty());
}

#[tokio::test]
async fn cooldown_is_non_blocking_and_publish_reading_works() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    report(
        &host,
        ReportOutcomeReq {
            provider_id: "anthropic".to_owned(),
            account_id: "c1".to_owned(),
            model: "claude-sonnet-4".to_owned(),
            session_id: Some("s-cd".to_owned()),
            loop_turn_id: None,
            continuing: false,
            outcome: AccountOutcome::Success,
        },
    )
    .await;
    report(
        &host,
        ReportOutcomeReq {
            provider_id: "anthropic".to_owned(),
            account_id: "c1".to_owned(),
            model: "claude-sonnet-4".to_owned(),
            session_id: Some("s-cd".to_owned()),
            loop_turn_id: None,
            continuing: true,
            outcome: AccountOutcome::Cooldown {
                duration_ms: 5_000,
                model_scoped: true,
            },
        },
    )
    .await;
    let acq = acquire(&host, "anthropic", Some("s-cd"), true).await;
    assert!(matches!(acq, AcquireAccountRes::Cooldown { retry_after_ms } if retry_after_ms > 0));

    let req = PublishReadingReq {
        account_id: "c1".to_owned(),
        reading: QuotaReading {
            observed_at: now_unix_secs(),
            windows: vec![QuotaWindow {
                model: None,
                window_secs: 604_800,
                used_percent: 20.0,
                reset_at: Some(now_unix_secs() + 100_000),
            }],
            balance: BalanceState::Subscription,
        },
    };
    host.call(contracts::PUBLISH_READING, serde_json::to_value(req).unwrap())
        .await;
    assert!(plugin.quota().get_reading("c1", now_unix_secs()).unwrap().is_some());
}

#[tokio::test]
async fn events_clean_up_affinity_and_deactivated_providers() {
    let storage = Arc::new(FakeStorage::new());
    let host = TestHost::with_storage(Arc::clone(&storage)).await;
    let plugin = host.mount_accounts().await;
    host.register_provider(
        "dyna.model-pool",
        sample_provider("anthropic", "Claude", "service.dyna_model_pool", AuthKind::SignIn),
    )
    .await;
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    report(
        &host,
        ReportOutcomeReq {
            provider_id: "anthropic".to_owned(),
            account_id: "c1".to_owned(),
            model: "claude-sonnet-4".to_owned(),
            session_id: Some("s-close".to_owned()),
            loop_turn_id: None,
            continuing: false,
            outcome: AccountOutcome::Success,
        },
    )
    .await;

    host.kernel
        .emit(
            TOPIC_SESSION_CLOSED,
            Payload::json(&json!({ "closed": ["s-close"] })).unwrap(),
        )
        .await
        .unwrap();
    assert!(
        plugin
            .store()
            .get_session_affinity("s-close", "anthropic")
            .unwrap()
            .is_none()
    );

    host.kernel
        .emit(
            topics::PLUGIN_DEACTIVATED,
            Payload::json(&json!({ "plugin_id": "dyna.model-pool" })).unwrap(),
        )
        .await
        .unwrap();
    assert!(plugin.registry().list().unwrap().is_empty());
}
