use std::sync::Arc;

use dyna_accounts_contracts::{
    self as contracts, AccountOutcome, AccountProvider, AccountState, AuthKind, BalanceState,
    AcquireAccountRes, ClearSoftPinReq, LIMIT_CLEARED_EVENT, ProviderCapability,
    PublishReadingReq, QuotaReading, QuotaWindow, ReportOutcomeReq, SetSoftPinReq, StartAvailability,
    StartAvailabilityRequest, TOPIC_ACCOUNT_SWITCH,
};
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use nacho_kernel::Payload;
use serde_json::{Value, json};

use crate::quota::{DEFAULT_REFUSAL_TTL_SECS, now_unix_secs};
use crate::tests::support::{FakeStorage, TestHost, sample_provider};
use crate::ui::ACTION_CLEAR_LIMIT;
use crate::{DynaAccountsPlugin, PLUGIN_ID, SERVICE_NAME};

const PROVIDER: &str = "anthropic";
const MODEL: &str = "claude-sonnet-4";

fn request(session_id: &str) -> StartAvailabilityRequest {
    StartAvailabilityRequest {
        provider_id: PROVIDER.to_owned(),
        model: MODEL.to_owned(),
        session_id: session_id.to_owned(),
        previous_account_id: None,
        requested_account_id: None,
        continuing: false,
        excluded_account_id: None,
    }
}

async fn send(host: &TestHost, req: StartAvailabilityRequest) -> StartAvailability {
    host.call(
        contracts::START_AVAILABILITY,
        serde_json::to_value(req).unwrap(),
    )
    .await
    .parse_json()
    .unwrap()
}

async fn availability(host: &TestHost, session_id: &str) -> StartAvailability {
    send(host, request(session_id)).await
}

async fn refuse(
    host: &TestHost,
    account_id: &str,
    session_id: Option<&str>,
    retry_after_secs: Option<u64>,
) {
    let req = ReportOutcomeReq {
        provider_id: PROVIDER.to_owned(),
        account_id: account_id.to_owned(),
        model: MODEL.to_owned(),
        session_id: session_id.map(str::to_owned),
        loop_turn_id: None,
        continuing: false,
        outcome: AccountOutcome::QuotaRefusal {
            retry_after_secs,
            model_scoped: false,
        },
    };
    host.call(contracts::REPORT_OUTCOME, serde_json::to_value(req).unwrap())
        .await;
}

async fn succeed(host: &TestHost, account_id: &str, session_id: &str) {
    let req = ReportOutcomeReq {
        provider_id: PROVIDER.to_owned(),
        account_id: account_id.to_owned(),
        model: MODEL.to_owned(),
        session_id: Some(session_id.to_owned()),
        loop_turn_id: None,
        continuing: false,
        outcome: AccountOutcome::Success,
    };
    host.call(contracts::REPORT_OUTCOME, serde_json::to_value(req).unwrap())
        .await;
}

async fn cool(host: &TestHost, account_id: &str, session_id: &str, duration_ms: u64) {
    let req = ReportOutcomeReq {
        provider_id: PROVIDER.to_owned(),
        account_id: account_id.to_owned(),
        model: MODEL.to_owned(),
        session_id: Some(session_id.to_owned()),
        loop_turn_id: None,
        continuing: false,
        outcome: AccountOutcome::Cooldown {
            duration_ms,
            model_scoped: false,
        },
    };
    host.call(contracts::REPORT_OUTCOME, serde_json::to_value(req).unwrap())
        .await;
}

async fn publish_reading(
    host: &TestHost,
    plugin: &DynaAccountsPlugin,
    account_id: &str,
    used_percent: f64,
    reset_at: Option<i64>,
) {
    let req = PublishReadingReq {
        account_id: account_id.to_owned(),
        reading: QuotaReading {
            observed_at: now_unix_secs(),
            windows: vec![QuotaWindow {
                model: None,
                window_secs: 604_800,
                used_percent,
                reset_at,
            }],
            balance: BalanceState::Subscription,
        },
    };
    host.call(contracts::PUBLISH_READING, serde_json::to_value(req).unwrap())
        .await;
    assert!(
        plugin
            .quota()
            .get_reading(account_id, now_unix_secs())
            .unwrap()
            .is_some()
    );
}

fn limit_retry_at_ms(plugin: &DynaAccountsPlugin, account_id: &str) -> i64 {
    plugin
        .store()
        .get_limit(account_id)
        .unwrap()
        .unwrap()
        .until
        .saturating_mul(1000)
}

fn handoff_provider() -> AccountProvider {
    let mut provider = sample_provider(
        PROVIDER,
        "Claude",
        "service.dyna_model_pool",
        AuthKind::SignIn,
    );
    provider
        .capabilities
        .push(ProviderCapability::QuotaHandoff);
    provider
}

async fn settings_clear_limit(host: &TestHost, account_id: &str) -> UiActionRes {
    let req = UiActionReq {
        surface_id: "test".to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE_NAME.to_owned(),
        action_id: ACTION_CLEAR_LIMIT.to_owned(),
        payload: json!({
            "service": "service.dyna_model_pool",
            "account_id": account_id,
        }),
    };
    host.call("ui_action", serde_json::to_value(req).unwrap())
        .await
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn no_accounts_is_not_deferred() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;

    assert_eq!(availability(&host, "s1").await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn earliest_timed_quota_wins_when_every_account_is_blocked() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    refuse(&host, "a1", None, Some(600)).await;
    refuse(&host, "a2", None, Some(300)).await;

    let earliest = limit_retry_at_ms(&plugin, "a2").min(limit_retry_at_ms(&plugin, "a1"));
    assert_eq!(
        availability(&host, "").await,
        StartAvailability::TimedQuota {
            retry_at_ms: earliest
        }
    );
}

#[tokio::test]
async fn provisional_refusal_ttl_counts_as_a_timed_wait() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;

    let before = now_unix_secs();
    refuse(&host, "a1", None, None).await;
    let limit = plugin.store().get_limit("a1").unwrap().unwrap();
    assert!(limit.until >= before + DEFAULT_REFUSAL_TTL_SECS);
    assert_eq!(
        availability(&host, "").await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit.until.saturating_mul(1000)
        }
    );
}

#[tokio::test]
async fn real_usage_refusal_still_dates_the_wait_after_usage_readings() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;

    refuse(&host, "a1", Some("s1"), Some(600)).await;
    publish_reading(&host, &plugin, "a1", 40.0, Some(now_unix_secs() + 100_000)).await;

    assert_eq!(
        availability(&host, "s1").await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit_retry_at_ms(&plugin, "a1")
        }
    );
}

#[tokio::test]
async fn a_timed_refusal_does_not_hide_an_undated_spend() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    refuse(&host, "a1", None, Some(600)).await;
    publish_reading(&host, &plugin, "a1", 100.0, None).await;

    assert_eq!(availability(&host, "").await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn a_timed_refusal_does_not_shorten_a_later_spend_window() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    let reset_at = now_unix_secs() + 7200;
    refuse(&host, "a1", None, Some(600)).await;
    publish_reading(&host, &plugin, "a1", 100.0, Some(reset_at)).await;

    assert_eq!(
        availability(&host, "").await,
        StartAvailability::TimedQuota {
            retry_at_ms: reset_at.saturating_mul(1000)
        }
    );
}

#[tokio::test]
async fn undated_spend_cannot_establish_a_wait() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    publish_reading(&host, &plugin, "a1", 100.0, None).await;

    assert_eq!(availability(&host, "").await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn signed_out_account_cannot_establish_a_wait() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.set_state("a1", AccountState::SignInExpired, Some("sign in expired"))
        .await;

    assert_eq!(availability(&host, "").await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn a_free_account_keeps_the_fresh_start_ready() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    refuse(&host, "a1", None, Some(300)).await;

    assert_eq!(availability(&host, "").await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn an_undated_block_alongside_a_timed_one_cannot_promise_a_wait() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    refuse(&host, "a1", None, Some(300)).await;
    publish_reading(&host, &plugin, "a2", 100.0, None).await;

    assert_eq!(availability(&host, "").await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn a_soft_pin_defers_the_session_on_its_own_account() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.register_provider("dyna.model-pool", handoff_provider())
        .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    let pin = SetSoftPinReq {
        session_id: "s1".to_owned(),
        provider_id: PROVIDER.to_owned(),
        account_id: "a1".to_owned(),
    };
    host.call(contracts::SET_SOFT_PIN, serde_json::to_value(pin).unwrap())
        .await;
    refuse(&host, "a1", Some("s1"), Some(600)).await;

    assert_eq!(
        availability(&host, "s1").await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit_retry_at_ms(&plugin, "a1")
        }
    );
    assert_eq!(availability(&host, "").await, StartAvailability::NotDeferred);

    let unpin = ClearSoftPinReq {
        session_id: "s1".to_owned(),
        provider_id: PROVIDER.to_owned(),
    };
    host.call(contracts::CLEAR_SOFT_PIN, serde_json::to_value(unpin).unwrap())
        .await;
    assert_eq!(availability(&host, "s1").await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn a_free_soft_pin_is_not_deferred() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    host.register_provider("dyna.model-pool", handoff_provider())
        .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    let pin = SetSoftPinReq {
        session_id: "s1".to_owned(),
        provider_id: PROVIDER.to_owned(),
        account_id: "a1".to_owned(),
    };
    host.call(contracts::SET_SOFT_PIN, serde_json::to_value(pin).unwrap())
        .await;
    refuse(&host, "a2", None, Some(300)).await;

    assert_eq!(availability(&host, "s1").await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn an_explicit_pin_that_is_timed_defers_the_session() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    refuse(&host, "a1", None, Some(600)).await;

    let mut req = request("s1");
    req.requested_account_id = Some("a1".to_owned());
    assert_eq!(
        send(&host, req).await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit_retry_at_ms(&plugin, "a1")
        }
    );
}

#[tokio::test]
async fn a_paused_owner_is_not_deferred_even_when_alternatives_are_limited() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    succeed(&host, "a1", "s1").await;
    refuse(&host, "a2", None, Some(300)).await;
    host.set_state("a1", AccountState::Quarantined, Some("restricted"))
        .await;
    assert!(plugin.store().get_limit("a2").unwrap().is_some());

    let mut req = request("s1");
    req.previous_account_id = Some("a1".to_owned());
    req.continuing = true;
    assert_eq!(send(&host, req).await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn a_missing_explicit_pin_is_not_deferred_even_when_alternatives_are_limited() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    refuse(&host, "a2", None, Some(300)).await;
    assert!(plugin.store().get_limit("a2").unwrap().is_some());

    let mut req = request("s1");
    req.requested_account_id = Some("gone".to_owned());
    req.continuing = true;
    assert_eq!(send(&host, req).await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn a_legacy_affinity_defers_only_when_no_other_account_is_eligible() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.register_provider(
        "dyna.agent-cli",
        sample_provider(PROVIDER, "Claude", "service.dyna_agent_cli", AuthKind::SignIn),
    )
    .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    succeed(&host, "a1", "s1").await;
    refuse(&host, "a1", Some("s1"), Some(600)).await;
    refuse(&host, "a2", None, Some(900)).await;

    let mut req = request("s1");
    req.continuing = true;
    assert_eq!(
        send(&host, req).await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit_retry_at_ms(&plugin, "a1")
        }
    );
}

#[tokio::test]
async fn a_legacy_affinity_switches_to_a_free_account() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    host.register_provider(
        "dyna.agent-cli",
        sample_provider(PROVIDER, "Claude", "service.dyna_agent_cli", AuthKind::SignIn),
    )
    .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    succeed(&host, "a1", "s1").await;
    refuse(&host, "a1", Some("s1"), Some(600)).await;

    let mut req = request("s1");
    req.continuing = true;
    assert_eq!(send(&host, req).await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn a_handoff_owner_switches_to_a_free_account() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    host.register_provider("dyna.model-pool", handoff_provider())
        .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    succeed(&host, "a1", "s1").await;
    refuse(&host, "a1", Some("s1"), Some(600)).await;

    let mut req = request("s1");
    req.previous_account_id = Some("a1".to_owned());
    req.continuing = true;
    assert_eq!(send(&host, req).await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn a_handoff_owner_defers_when_nothing_else_is_eligible() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.register_provider("dyna.model-pool", handoff_provider())
        .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    refuse(&host, "a1", Some("s1"), Some(600)).await;
    refuse(&host, "a2", None, Some(900)).await;

    let mut req = request("s1");
    req.previous_account_id = Some("a1".to_owned());
    req.continuing = true;
    assert_eq!(
        send(&host, req).await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit_retry_at_ms(&plugin, "a1")
        }
    );
}

#[tokio::test]
async fn a_handoff_soft_pin_beats_a_requested_pin() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.register_provider("dyna.model-pool", handoff_provider())
        .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    let pin = SetSoftPinReq {
        session_id: "s1".to_owned(),
        provider_id: PROVIDER.to_owned(),
        account_id: "a1".to_owned(),
    };
    host.call(contracts::SET_SOFT_PIN, serde_json::to_value(pin).unwrap())
        .await;
    refuse(&host, "a2", None, Some(600)).await;

    let mut pinned = request("s1");
    pinned.requested_account_id = Some("a2".to_owned());
    assert_eq!(send(&host, pinned).await, StartAvailability::NotDeferred);

    let mut unpinned = request("");
    unpinned.requested_account_id = Some("a2".to_owned());
    assert_eq!(
        send(&host, unpinned).await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit_retry_at_ms(&plugin, "a2")
        }
    );
}

#[tokio::test]
async fn a_non_handoff_soft_pin_is_not_an_exact_pin() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    let pin = SetSoftPinReq {
        session_id: "s1".to_owned(),
        provider_id: PROVIDER.to_owned(),
        account_id: "a1".to_owned(),
    };
    host.call(contracts::SET_SOFT_PIN, serde_json::to_value(pin).unwrap())
        .await;
    refuse(&host, "a2", None, Some(600)).await;

    let mut req = request("s1");
    req.requested_account_id = Some("a2".to_owned());
    assert_eq!(
        send(&host, req).await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit_retry_at_ms(&plugin, "a2")
        }
    );
}

#[tokio::test]
async fn an_owner_cooldown_is_not_cancelled_by_a_free_alternate() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    host.register_provider("dyna.model-pool", handoff_provider())
        .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    cool(&host, "a1", "s1", 5_000).await;

    let mut req = request("s1");
    req.previous_account_id = Some("a1".to_owned());
    req.continuing = true;
    assert!(matches!(
        send(&host, req).await,
        StartAvailability::TimedQuota { retry_at_ms }
            if retry_at_ms > now_unix_secs().saturating_mul(1000)
    ));
}

#[tokio::test]
async fn an_owner_cooldown_with_a_timed_spend_beats_a_ready_alternate() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.register_provider("dyna.model-pool", handoff_provider())
        .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    cool(&host, "a1", "s1", 5_000).await;
    refuse(&host, "a1", Some("s1"), Some(7_200)).await;

    let mut req = request("s1");
    req.previous_account_id = Some("a1".to_owned());
    req.continuing = true;
    assert!(matches!(
        send(&host, req).await,
        StartAvailability::TimedQuota { retry_at_ms }
            if retry_at_ms > now_unix_secs().saturating_mul(1000)
                && retry_at_ms < limit_retry_at_ms(&plugin, "a1")
    ));
}

#[tokio::test]
async fn an_owner_cooldown_with_an_undated_spend_beats_a_ready_alternate() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.register_provider("dyna.model-pool", handoff_provider())
        .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    cool(&host, "a1", "s1", 5_000).await;
    publish_reading(&host, &plugin, "a1", 100.0, None).await;

    let mut req = request("s1");
    req.previous_account_id = Some("a1".to_owned());
    req.continuing = true;
    assert!(matches!(
        send(&host, req).await,
        StartAvailability::TimedQuota { retry_at_ms }
            if retry_at_ms > now_unix_secs().saturating_mul(1000)
    ));
}

#[tokio::test]
async fn an_undated_owner_does_not_borrow_an_alternate_timer() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.register_provider("dyna.model-pool", handoff_provider())
        .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    publish_reading(&host, &plugin, "a1", 100.0, None).await;
    refuse(&host, "a2", None, Some(600)).await;

    let mut req = request("s1");
    req.previous_account_id = Some("a1".to_owned());
    req.continuing = true;
    assert_eq!(send(&host, req).await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn a_pool_cooldown_over_undated_spend_cannot_date_the_account() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    cool(&host, "a1", "", 5_000).await;
    publish_reading(&host, &plugin, "a1", 100.0, None).await;

    assert_eq!(availability(&host, "").await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn a_pool_cooldown_with_a_dated_spend_waits_for_the_later_reset() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    cool(&host, "a1", "", 5_000).await;
    refuse(&host, "a1", None, Some(600)).await;

    assert_eq!(
        availability(&host, "").await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit_retry_at_ms(&plugin, "a1")
        }
    );
}

#[tokio::test]
async fn a_spent_owner_wakes_at_an_earlier_alternate_reset() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.register_provider("dyna.model-pool", handoff_provider())
        .await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    refuse(&host, "a1", Some("s1"), Some(7_200)).await;
    refuse(&host, "a2", None, Some(600)).await;
    assert!(limit_retry_at_ms(&plugin, "a2") < limit_retry_at_ms(&plugin, "a1"));

    let mut req = request("s1");
    req.previous_account_id = Some("a1".to_owned());
    req.continuing = true;
    assert_eq!(
        send(&host, req).await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit_retry_at_ms(&plugin, "a2")
        }
    );
}

#[tokio::test]
async fn an_exact_pin_keeps_its_own_later_deadline() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    refuse(&host, "a1", None, Some(7_200)).await;
    refuse(&host, "a2", None, Some(600)).await;

    let mut req = request("s1");
    req.requested_account_id = Some("a1".to_owned());
    req.continuing = true;
    assert_eq!(
        send(&host, req).await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit_retry_at_ms(&plugin, "a1")
        }
    );
}

#[tokio::test]
async fn a_legacy_pin_cooldown_uses_the_runtime_deadline() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    cool(&host, "a1", "s1", 5_000).await;

    let mut req = request("s1");
    req.requested_account_id = Some("a1".to_owned());
    assert!(matches!(
        send(&host, req).await,
        StartAvailability::TimedQuota { retry_at_ms }
            if retry_at_ms > now_unix_secs().saturating_mul(1000)
    ));
}

#[tokio::test]
async fn a_legacy_pin_does_not_wait_when_a_refusal_masks_undated_usage() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    refuse(&host, "a1", None, Some(600)).await;
    publish_reading(&host, &plugin, "a1", 100.0, None).await;

    let mut req = request("s1");
    req.requested_account_id = Some("a1".to_owned());
    assert_eq!(send(&host, req).await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn an_excluded_account_is_not_counted_in_the_wait() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("a2", PROVIDER, "Claude 2", AccountState::Active)
        .await;
    refuse(&host, "a1", None, Some(300)).await;
    refuse(&host, "a2", None, Some(900)).await;

    let mut req = request("");
    req.excluded_account_id = Some("a1".to_owned());
    assert_eq!(
        send(&host, req).await,
        StartAvailability::TimedQuota {
            retry_at_ms: limit_retry_at_ms(&plugin, "a2")
        }
    );
}

enum ExpectAcquire {
    Use(&'static str),
    Switch(&'static str),
    Cooldown,
    Unavailable {
        code: &'static str,
        retry_ms: Option<u64>,
    },
}

enum ExpectStart {
    NotDeferred,
    TimedOf(&'static str),
    TimedAboveNow,
}

struct Fixture {
    name: &'static str,
    handoff: bool,
    quarantined: Option<&'static str>,
    affinity: Option<&'static str>,
    limits: &'static [(&'static str, u64)],
    cooldowns: &'static [(&'static str, u64)],
    undated: &'static [&'static str],
    pin: Option<&'static str>,
    previous: Option<&'static str>,
    requested: Option<&'static str>,
    continuing: bool,
    excluded: Option<&'static str>,
    acquire: ExpectAcquire,
    start: ExpectStart,
}

#[derive(Debug, PartialEq, Eq)]
struct ProbeState {
    pin: Option<String>,
    affinity: Option<String>,
    limits: Vec<Option<i64>>,
    switches: usize,
}

fn probe_state(host: &TestHost, plugin: &DynaAccountsPlugin) -> ProbeState {
    ProbeState {
        pin: plugin.quota().get_soft_pin("s1", PROVIDER).unwrap(),
        affinity: plugin.store().get_session_affinity("s1", PROVIDER).unwrap(),
        limits: ["a1", "a2"]
            .iter()
            .map(|id| plugin.store().get_limit(id).unwrap().map(|limit| limit.until))
            .collect(),
        switches: host.events.events_on(TOPIC_ACCOUNT_SWITCH).len(),
    }
}

fn acquire_matches(expected: &ExpectAcquire, actual: &AcquireAccountRes) -> bool {
    match (expected, actual) {
        (ExpectAcquire::Use(id), AcquireAccountRes::Use { account_id }) => account_id.as_str() == *id,
        (ExpectAcquire::Switch(id), AcquireAccountRes::Switch { from_account_id }) => {
            from_account_id.as_str() == *id
        }
        (ExpectAcquire::Cooldown, AcquireAccountRes::Cooldown { retry_after_ms }) => {
            *retry_after_ms > 0
        }
        (
            ExpectAcquire::Unavailable { code, retry_ms },
            AcquireAccountRes::Unavailable {
                code: actual_code,
                retry_after_ms,
                ..
            },
        ) => actual_code.as_str() == *code && retry_after_ms == retry_ms,
        _ => false,
    }
}

fn start_matches(
    expected: &ExpectStart,
    actual: StartAvailability,
    plugin: &DynaAccountsPlugin,
) -> bool {
    match (expected, actual) {
        (ExpectStart::NotDeferred, StartAvailability::NotDeferred) => true,
        (ExpectStart::TimedOf(id), StartAvailability::TimedQuota { retry_at_ms }) => {
            retry_at_ms == limit_retry_at_ms(plugin, id)
        }
        (ExpectStart::TimedAboveNow, StartAvailability::TimedQuota { retry_at_ms }) => {
            retry_at_ms > now_unix_secs().saturating_mul(1000)
        }
        _ => false,
    }
}

async fn run_fixture(fixture: &Fixture) {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    if fixture.handoff {
        host.register_provider("dyna.model-pool", handoff_provider())
            .await;
    }
    for id in ["a1", "a2"] {
        host.upsert_account(id, PROVIDER, id, AccountState::Active)
            .await;
    }
    if let Some(pin) = fixture.pin {
        let req = SetSoftPinReq {
            session_id: "s1".to_owned(),
            provider_id: PROVIDER.to_owned(),
            account_id: pin.to_owned(),
        };
        host.call(contracts::SET_SOFT_PIN, serde_json::to_value(req).unwrap())
            .await;
    }
    if let Some(affinity) = fixture.affinity {
        succeed(&host, affinity, "s1").await;
    }
    if let Some(quarantined) = fixture.quarantined {
        host.set_state(quarantined, AccountState::Quarantined, Some("restricted"))
            .await;
    }
    for &(id, secs) in fixture.limits {
        refuse(&host, id, None, Some(secs)).await;
    }
    for &(id, ms) in fixture.cooldowns {
        cool(&host, id, "", ms).await;
    }
    for id in fixture.undated {
        publish_reading(&host, &plugin, id, 100.0, None).await;
    }

    let acquire: AcquireAccountRes = host
        .call(
            contracts::ACQUIRE_ACCOUNT,
            json!({
                "provider_id": PROVIDER,
                "model": MODEL,
                "session_id": "s1",
                "previous_account_id": fixture.previous,
                "requested_account_id": fixture.requested,
                "continuing": fixture.continuing,
                "tried": fixture.excluded.into_iter().collect::<Vec<_>>(),
            }),
        )
        .await
        .parse_json()
        .unwrap();
    assert!(
        acquire_matches(&fixture.acquire, &acquire),
        "{}: acquire {acquire:?}",
        fixture.name
    );

    let after_acquire = probe_state(&host, &plugin);
    let request = json!({
        "provider_id": PROVIDER,
        "model": MODEL,
        "session_id": "s1",
        "previous_account_id": fixture.previous,
        "requested_account_id": fixture.requested,
        "continuing": fixture.continuing,
        "excluded_account_id": fixture.excluded,
    });
    let first: StartAvailability = host
        .call(contracts::START_AVAILABILITY, request.clone())
        .await
        .parse_json()
        .unwrap();
    let second: StartAvailability = host
        .call(contracts::START_AVAILABILITY, request)
        .await
        .parse_json()
        .unwrap();
    assert!(
        start_matches(&fixture.start, first, &plugin),
        "{}: start {first:?}",
        fixture.name
    );
    assert_eq!(first, second, "{}: probe was not stable", fixture.name);
    assert_eq!(
        after_acquire,
        probe_state(&host, &plugin),
        "{}: probe changed acquired state",
        fixture.name
    );
}

#[tokio::test]
async fn acquire_and_availability_fixture_table() {
    let fixtures = [
        Fixture {
            name: "free alternate",
            handoff: false,
            quarantined: None,
            affinity: None,
            limits: &[("a1", 600)],
            cooldowns: &[],
            undated: &[],
            pin: None,
            previous: None,
            requested: None,
            continuing: false,
            excluded: None,
            acquire: ExpectAcquire::Use("a2"),
            start: ExpectStart::NotDeferred,
        },
        Fixture {
            name: "all limited",
            handoff: false,
            quarantined: None,
            affinity: None,
            limits: &[("a1", 600), ("a2", 300)],
            cooldowns: &[],
            undated: &[],
            pin: None,
            previous: None,
            requested: None,
            continuing: false,
            excluded: None,
            acquire: ExpectAcquire::Unavailable {
                code: "quota_spent",
                retry_ms: Some(300_000),
            },
            start: ExpectStart::TimedOf("a2"),
        },
        Fixture {
            name: "undated pool",
            handoff: false,
            quarantined: None,
            affinity: None,
            limits: &[],
            cooldowns: &[],
            undated: &["a1", "a2"],
            pin: None,
            previous: None,
            requested: None,
            continuing: false,
            excluded: None,
            acquire: ExpectAcquire::Unavailable {
                code: "quota_spent",
                retry_ms: None,
            },
            start: ExpectStart::NotDeferred,
        },
        Fixture {
            name: "handoff pin timed",
            handoff: true,
            quarantined: None,
            affinity: None,
            limits: &[("a1", 600)],
            cooldowns: &[],
            undated: &[],
            pin: Some("a1"),
            previous: None,
            requested: None,
            continuing: false,
            excluded: None,
            acquire: ExpectAcquire::Unavailable {
                code: "account_pin_unavailable",
                retry_ms: None,
            },
            start: ExpectStart::TimedOf("a1"),
        },
        Fixture {
            name: "paused owner",
            handoff: true,
            quarantined: Some("a1"),
            affinity: None,
            limits: &[("a2", 600)],
            cooldowns: &[],
            undated: &[],
            pin: None,
            previous: Some("a1"),
            requested: None,
            continuing: true,
            excluded: None,
            acquire: ExpectAcquire::Unavailable {
                code: "account_paused",
                retry_ms: None,
            },
            start: ExpectStart::NotDeferred,
        },
        Fixture {
            name: "continuing owner later, alternate earlier",
            handoff: true,
            quarantined: None,
            affinity: None,
            limits: &[("a1", 7_200), ("a2", 600)],
            cooldowns: &[],
            undated: &[],
            pin: None,
            previous: Some("a1"),
            requested: None,
            continuing: true,
            excluded: None,
            acquire: ExpectAcquire::Unavailable {
                code: "quota_spent",
                retry_ms: Some(7_200_000),
            },
            start: ExpectStart::TimedOf("a2"),
        },
        Fixture {
            name: "owner cooldown with ready alternate",
            handoff: true,
            quarantined: None,
            affinity: None,
            limits: &[],
            cooldowns: &[("a1", 5_000)],
            undated: &[],
            pin: None,
            previous: Some("a1"),
            requested: None,
            continuing: true,
            excluded: None,
            acquire: ExpectAcquire::Cooldown,
            start: ExpectStart::TimedAboveNow,
        },
        Fixture {
            name: "pool cooldown over undated spend",
            handoff: false,
            quarantined: None,
            affinity: None,
            limits: &[],
            cooldowns: &[("a1", 5_000)],
            undated: &["a1", "a2"],
            pin: None,
            previous: None,
            requested: None,
            continuing: false,
            excluded: None,
            acquire: ExpectAcquire::Cooldown,
            start: ExpectStart::NotDeferred,
        },
        Fixture {
            name: "excluded account",
            handoff: false,
            quarantined: None,
            affinity: None,
            limits: &[("a1", 300), ("a2", 900)],
            cooldowns: &[],
            undated: &[],
            pin: None,
            previous: None,
            requested: None,
            continuing: false,
            excluded: Some("a1"),
            acquire: ExpectAcquire::Unavailable {
                code: "quota_spent",
                retry_ms: Some(900_000),
            },
            start: ExpectStart::TimedOf("a2"),
        },
        Fixture {
            name: "legacy affinity defers",
            handoff: false,
            quarantined: None,
            affinity: Some("a1"),
            limits: &[("a1", 7_200), ("a2", 600)],
            cooldowns: &[],
            undated: &[],
            pin: None,
            previous: None,
            requested: None,
            continuing: true,
            excluded: None,
            acquire: ExpectAcquire::Unavailable {
                code: "quota_spent",
                retry_ms: Some(7_200_000),
            },
            start: ExpectStart::TimedOf("a2"),
        },
        Fixture {
            name: "legacy affinity switch",
            handoff: false,
            quarantined: None,
            affinity: Some("a1"),
            limits: &[("a1", 600)],
            cooldowns: &[],
            undated: &[],
            pin: None,
            previous: None,
            requested: None,
            continuing: true,
            excluded: None,
            acquire: ExpectAcquire::Switch("a1"),
            start: ExpectStart::NotDeferred,
        },
        Fixture {
            name: "legacy missing explicit pin bypasses acquire",
            handoff: false,
            quarantined: None,
            affinity: None,
            limits: &[],
            cooldowns: &[],
            undated: &[],
            pin: None,
            previous: None,
            requested: Some("gone"),
            continuing: false,
            excluded: None,
            acquire: ExpectAcquire::Use("a1"),
            start: ExpectStart::NotDeferred,
        },
    ];
    for fixture in &fixtures {
        run_fixture(fixture).await;
    }
}

#[tokio::test]
async fn clearing_a_limit_signals_limit_cleared_after_the_clear() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    refuse(&host, "a1", None, Some(600)).await;
    assert!(matches!(
        availability(&host, "").await,
        StartAvailability::TimedQuota { .. }
    ));

    host.call(contracts::ACCOUNT_CLEAR_LIMIT, json!({ "account_id": "a1" }))
        .await;
    assert!(plugin.store().get_limit("a1").unwrap().is_none());
    assert_eq!(host.events.events_on(LIMIT_CLEARED_EVENT), vec![Value::Null]);
    assert_eq!(availability(&host, "").await, StartAvailability::NotDeferred);
}

#[tokio::test]
async fn settings_clear_limit_signals_limit_cleared() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    refuse(&host, "a1", None, Some(600)).await;

    let res = settings_clear_limit(&host, "a1").await;
    assert!(res.ok);
    assert!(plugin.store().get_limit("a1").unwrap().is_none());
    assert_eq!(host.events.events_on(LIMIT_CLEARED_EVENT), vec![Value::Null]);
}

#[tokio::test]
async fn a_failed_clear_signals_nothing() {
    let storage = Arc::new(FakeStorage::new());
    let host = TestHost::with_storage(Arc::clone(&storage)).await;
    let _plugin = host.mount_accounts().await;
    host.upsert_account("a1", PROVIDER, "Claude 1", AccountState::Active)
        .await;
    refuse(&host, "a1", None, Some(600)).await;
    storage.set_fail_delete_prefix(Some("limit:a1"));

    let res = host
        .kernel
        .call_service(
            SERVICE_NAME,
            contracts::ACCOUNT_CLEAR_LIMIT,
            Payload::json(&json!({ "account_id": "a1" })).unwrap(),
        )
        .await;
    assert!(res.is_err());
    assert!(host.events.events_on(LIMIT_CLEARED_EVENT).is_empty());
}
