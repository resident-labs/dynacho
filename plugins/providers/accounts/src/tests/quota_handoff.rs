use std::sync::Arc;

use dyna_accounts_contracts::{
    self as contracts, AccountOutcome, AccountProvider, AccountState, AcquireAccountRes, AuthKind,
    ProviderCapability, TOPIC_ACCOUNT_SWITCH,
};
use serde_json::{Value, json};

use super::support::{FakeStorage, TestHost, sample_provider};

fn provider(opt_in: bool) -> AccountProvider {
    let mut provider = sample_provider("cli", "CLI", "service.test_cli", AuthKind::SignIn);
    provider.runtime_id = Some("test-cli".to_owned());
    if opt_in {
        provider.capabilities.push(ProviderCapability::QuotaHandoff);
    }
    provider
}

async fn add(host: &TestHost, account: &str) {
    host.upsert_account(account, "cli", account, AccountState::Active)
        .await;
}

async fn report(host: &TestHost, outcome: AccountOutcome) {
    host.call(
        contracts::REPORT_OUTCOME,
        json!({
            "provider_id": "cli", "account_id": "a", "model": "m",
            "session_id": "s", "loop_turn_id": 1, "continuing": false, "outcome": outcome
        }),
    )
    .await;
}

async fn acquire(host: &TestHost, prior: Option<&str>, continuing: bool) -> AcquireAccountRes {
    host.call(
        contracts::ACQUIRE_ACCOUNT,
        json!({
            "provider_id": "cli", "model": "m", "session_id": "s",
            "previous_account_id": prior, "continuing": continuing,
        }),
    )
    .await
    .parse_json()
    .unwrap()
}

async fn pin(host: &TestHost, account: &str) {
    host.call(
        contracts::SET_SOFT_PIN,
        json!({
            "session_id": "s", "provider_id": "cli", "account_id": account
        }),
    )
    .await;
}

fn refusal() -> AccountOutcome {
    AccountOutcome::QuotaRefusal {
        retry_after_secs: Some(3600),
        model_scoped: false,
    }
}

#[tokio::test]
async fn first_quota_records_the_owner_for_a_later_alternate() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.register_provider("test.cli", provider(true)).await;
    add(&host, "a").await;
    report(&host, refusal()).await;
    assert_eq!(
        plugin
            .store()
            .get_session_affinity("s", "cli")
            .unwrap()
            .as_deref(),
        Some("a")
    );
    assert!(host.events.events_on(TOPIC_ACCOUNT_SWITCH).is_empty());
    add(&host, "b").await;
    assert_eq!(
        acquire(&host, None, true).await,
        AcquireAccountRes::Switch {
            from_account_id: "a".to_owned()
        }
    );
}

#[tokio::test]
async fn cooldown_outcome_neither_records_quota_nor_publishes_a_handoff() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.register_provider("test.cli", provider(true)).await;
    add(&host, "a").await;
    add(&host, "b").await;
    report(
        &host,
        AccountOutcome::Cooldown {
            duration_ms: 15_000,
            model_scoped: false,
        },
    )
    .await;
    assert!(host.events.events_on(TOPIC_ACCOUNT_SWITCH).is_empty());
    assert_eq!(plugin.store().get_session_affinity("s", "cli").unwrap(), None);
}

#[tokio::test]
async fn quota_evidence_is_opt_in_and_never_overrides_a_session_pin() {
    for (opt_in, pinned, expected) in [
        (true, false, true),
        (true, true, false),
        (false, false, false),
    ] {
        let host = TestHost::new().await;
        let _plugin = host.mount_accounts().await;
        host.register_provider("test.cli", provider(opt_in)).await;
        add(&host, "a").await;
        add(&host, "b").await;
        if pinned {
            pin(&host, "a").await;
        }
        report(&host, refusal()).await;
        let events = host.events.events_on(TOPIC_ACCOUNT_SWITCH);
        let expected: Vec<Value> = expected.then(|| json!({
            "session_id": "s", "provider_id": "cli", "from_account_id": "a", "loop_turn_id": 1,
        })).into_iter().collect();
        assert_eq!(events, expected);
        if pinned {
            assert!(matches!(acquire(&host, None, true).await,
                AcquireAccountRes::Unavailable { code, message, .. }
                if code == "account_pin_unavailable"
                    && message.starts_with("The pinned account is not available:")));
            pin(&host, "b").await;
            assert_eq!(
                acquire(&host, None, true).await,
                AcquireAccountRes::Use {
                    account_id: "b".to_owned()
                }
            );
        }
    }
}

#[tokio::test]
async fn first_restriction_survives_remount_and_a_known_owner_blocks_without_affinity() {
    let storage = Arc::new(FakeStorage::new());
    let host = TestHost::with_storage(Arc::clone(&storage)).await;
    let _plugin = host.mount_accounts().await;
    host.register_provider("test.cli", provider(true)).await;
    add(&host, "a").await;
    add(&host, "b").await;
    report(
        &host,
        AccountOutcome::Quarantine {
            permanent: true,
            allow_switch: false,
            reason: "Fixture verification required".to_owned(),
        },
    )
    .await;
    assert!(host.events.events_on(TOPIC_ACCOUNT_SWITCH).is_empty());

    let restarted = TestHost::with_storage(storage).await;
    let _plugin = restarted.mount_accounts().await;
    restarted
        .register_provider("test.cli", provider(true))
        .await;
    pin(&restarted, "b").await;
    assert_paused(acquire(&restarted, None, false).await);
    restarted
        .call(
            contracts::CLEAR_SESSION_AFFINITY,
            json!({"session_id": "s", "provider_id": "cli"}),
        )
        .await;
    assert_paused(acquire(&restarted, Some("a"), false).await);
}

fn assert_paused(res: AcquireAccountRes) {
    assert!(
        matches!(res, AcquireAccountRes::Unavailable { code, message, .. }
        if code == "account_paused"
            && message.starts_with("The session's account is paused:")
            && message.contains("Fixture verification required"))
    );
}
