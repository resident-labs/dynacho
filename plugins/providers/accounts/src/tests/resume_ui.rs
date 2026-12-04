use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use dyna_accounts_contracts::{self as contracts, AccountState, AuthKind, TOPIC_ACCOUNT_SWITCH};
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiSurface};
use nacho_kernel::{Payload, PluginInstance};
use serde_json::{Value, json};

use crate::quota::status::format_retry_time;
use crate::quota::{QuotaError, RouteRequest, now_unix_ms, now_unix_secs};
use crate::store::{PauseIdentity, StoreError};
use crate::tests::support::{FakeService, FakeStorage, TestHost, sample_provider};
use crate::ui::{ACTION_CLEAR_LIMIT, ACTION_RESUME_PAUSED, SLOT as SETTINGS_SLOT};
use crate::{DynaAccountsPlugin, PLUGIN_ID, SERVICE_NAME};

fn action_req(action_id: &str, payload: Value) -> Value {
    serde_json::to_value(UiActionReq {
        surface_id: "test".to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE_NAME.to_owned(),
        action_id: action_id.to_owned(),
        payload,
    })
    .unwrap()
}

async fn setup_vendor(host: &TestHost) -> Arc<FakeService> {
    let vendor_svc = Arc::new(FakeService::new(
        "dyna.model-pool",
        "service.dyna_model_pool",
    ));
    host.kernel
        .register_plugin(
            Arc::clone(&vendor_svc) as Arc<dyn PluginInstance>,
            Payload::empty(),
        )
        .await
        .unwrap();
    host.register_provider(
        "dyna.model-pool",
        sample_provider(
            "anthropic",
            "Claude",
            "service.dyna_model_pool",
            AuthKind::SignIn,
        ),
    )
    .await;
    vendor_svc
}

async fn render_text(host: &TestHost) -> String {
    let surface: UiSurface = host
        .call("render_ui", json!({ "slot": SETTINGS_SLOT }))
        .await
        .parse_json()
        .unwrap();
    serde_json::to_string(&surface).unwrap()
}

async fn invoke_action(host: &TestHost, action_id: &str, payload: Value) -> UiActionRes {
    host.call("ui_action", action_req(action_id, payload))
        .await
        .parse_json()
        .unwrap()
}

fn resume_payload(account_id: &str, updated_at: i64, reason: Option<&str>) -> Value {
    json!({
        "service": "service.dyna_model_pool",
        "account_id": account_id,
        "updated_at": updated_at,
        "reason": reason,
    })
}

fn select_anthropic(plugin: &DynaAccountsPlugin) -> String {
    let req = RouteRequest {
        provider_id: "anthropic".to_owned(),
        model: "claude-sonnet".to_owned(),
        session_id: None,
    };
    plugin
        .quota()
        .select_account_ms(&req, &HashSet::new(), now_unix_ms())
        .unwrap()
        .account
        .id
}

#[test]
fn format_retry_time_includes_date_for_multiday_and_cross_year_waits() {
    let base = 1_796_351_280;
    assert_eq!(format_retry_time(base + 600, base), "02:38 UTC");
    assert_eq!(format_retry_time(base + 363_240, base), "Dec 8, 07:22 UTC");
    let dec_30 = 1_798_588_800;
    assert_eq!(
        format_retry_time(dec_30 + 4 * 86_400 + 7 * 3600 + 22 * 60, dec_30),
        "Jan 3, 2027, 07:22 UTC"
    );
    let feb_28_2028 = 1_835_308_800;
    assert_eq!(
        format_retry_time(feb_28_2028 + 86_400 + 8 * 3600, feb_28_2028),
        "Feb 29, 08:00 UTC"
    );
}

#[tokio::test]
async fn timed_limit_renders_eligible_copy_and_try_again_restores_routing() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let vendor_svc = setup_vendor(&host).await;
    let now = now_unix_secs();
    let until = now + 363_240;
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    plugin
        .store()
        .set_preference("anthropic", "c1")
        .await
        .unwrap();
    plugin
        .quota()
        .record_refusal("c1", None, Some(until), now)
        .await
        .unwrap();
    plugin
        .quota()
        .record_cooldown("c1", None, Duration::from_secs(120), now_unix_ms())
        .unwrap();

    let text = render_text(&host).await;
    let expected_when = format_retry_time(until, now);
    assert!(text.contains("Limited"));
    assert!(text.contains(&format!(
        "Quota reached · eligible to try again {expected_when}"
    )));
    assert!(text.contains(ACTION_CLEAR_LIMIT));
    assert!(!text.contains("limit reached, resumes"));

    let calls_before = vendor_svc.calls().len();
    let res = invoke_action(
        &host,
        ACTION_CLEAR_LIMIT,
        json!({ "service": "service.dyna_model_pool", "account_id": "c1" }),
    )
    .await;
    assert!(res.ok);
    assert!(plugin.store().get_limit("c1").unwrap().is_none());
    assert_eq!(select_anthropic(&plugin), "c1");
    assert_eq!(
        plugin
            .store()
            .get_preference("anthropic")
            .unwrap()
            .as_deref(),
        Some("c1")
    );
    assert_eq!(vendor_svc.calls().len(), calls_before);
    assert!(host.events.events_on(TOPIC_ACCOUNT_SWITCH).is_empty());
}

#[tokio::test]
async fn saved_limited_action_rejects_after_new_quarantine_and_redraws() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let _vendor_svc = setup_vendor(&host).await;
    let now = now_unix_secs();
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    plugin
        .quota()
        .record_refusal("c1", None, Some(now + 1800), now)
        .await
        .unwrap();
    host.set_state("c1", AccountState::Quarantined, Some("Restricted"))
        .await;

    let ui_events_before = host.events.events_on(topics::UI_UPDATED).len();
    let res = invoke_action(
        &host,
        ACTION_CLEAR_LIMIT,
        json!({ "service": "service.dyna_model_pool", "account_id": "c1" }),
    )
    .await;
    assert!(!res.ok);
    assert!(res.message.is_some());
    assert!(host.events.events_on(topics::UI_UPDATED).len() > ui_events_before);

    let record = plugin.store().get_account("c1").unwrap().unwrap();
    assert_eq!(record.state, AccountState::Quarantined);
    assert_eq!(record.reason.as_deref(), Some("Restricted"));
}

#[tokio::test]
async fn quarantined_resume_clears_pause_and_cooldown_and_restores_routing() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let vendor_svc = setup_vendor(&host).await;
    let now = now_unix_secs();
    let reason = "Paused while investigating a workspace restriction.";
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    host.set_state("c1", AccountState::Quarantined, Some(reason))
        .await;
    plugin
        .store()
        .set_preference("anthropic", "c1")
        .await
        .unwrap();
    plugin
        .quota()
        .record_refusal("c1", None, Some(now + 1800), now)
        .await
        .unwrap();
    plugin
        .quota()
        .record_cooldown("c1", None, Duration::from_secs(120), now_unix_ms())
        .unwrap();

    let before_text = render_text(&host).await;
    assert!(before_text.contains("Paused"));
    assert!(before_text.contains(reason));
    assert!(before_text.contains(ACTION_RESUME_PAUSED));
    assert!(before_text.contains("Reconnect"));

    let paused = plugin.store().get_account("c1").unwrap().unwrap();
    let calls_before = vendor_svc.calls().len();
    let payload = resume_payload("c1", paused.updated_at, paused.reason.as_deref());
    assert!(invoke_action(&host, ACTION_RESUME_PAUSED, payload).await.ok);

    let record = plugin.store().get_account("c1").unwrap().unwrap();
    assert_eq!(record.state, AccountState::Active);
    assert_eq!(record.reason, None);
    assert!(plugin.store().get_limit("c1").unwrap().is_none());
    assert_eq!(select_anthropic(&plugin), "c1");
    let pref = plugin.store().get_preference("anthropic").unwrap();
    assert_eq!(pref.as_deref(), Some("c1"));
    assert_eq!(vendor_svc.calls().len(), calls_before);
    assert!(host.events.events_on(TOPIC_ACCOUNT_SWITCH).is_empty());
}

#[tokio::test]
async fn stale_resume_paused_rejects_mismatched_pause_identity_and_redraws() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let _vendor_svc = setup_vendor(&host).await;
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    host.set_state("c1", AccountState::Quarantined, Some("First pause"))
        .await;
    let stale = plugin.store().get_account("c1").unwrap().unwrap();
    host.set_state("c1", AccountState::Quarantined, Some("Second pause"))
        .await;

    let ui_events_before = host.events.events_on(topics::UI_UPDATED).len();
    let res = invoke_action(
        &host,
        ACTION_RESUME_PAUSED,
        json!({
            "service": "service.dyna_model_pool",
            "account_id": "c1",
            "updated_at": stale.updated_at,
            "reason": stale.reason,
        }),
    )
    .await;
    assert!(!res.ok);
    assert!(res.message.is_some());
    assert!(host.events.events_on(topics::UI_UPDATED).len() > ui_events_before);

    let record = plugin.store().get_account("c1").unwrap().unwrap();
    assert_eq!(record.state, AccountState::Quarantined);
    assert_eq!(record.reason.as_deref(), Some("Second pause"));
}

#[tokio::test]
async fn stale_actions_cannot_revive_signed_out_or_staged_accounts() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let vendor_svc = setup_vendor(&host).await;
    host.upsert_account("expired-1", "anthropic", "Expired", AccountState::Active)
        .await;
    host.set_state("expired-1", AccountState::SignInExpired, Some("Revoked"))
        .await;
    host.upsert_account("staged-1", "anthropic", "Setup", AccountState::Staged)
        .await;

    let text = render_text(&host).await;
    assert!(text.contains("Signed out") && text.contains("Setting up"));
    assert!(!text.contains("account-expired-1-try-again"));
    assert!(!text.contains("account-staged-1-try-again"));

    let calls_before = vendor_svc.calls().len();
    let clear_payload = json!({ "service": "service.dyna_model_pool", "account_id": "expired-1" });
    assert!(
        !invoke_action(&host, ACTION_CLEAR_LIMIT, clear_payload)
            .await
            .ok
    );
    assert!(
        !invoke_action(
            &host,
            ACTION_RESUME_PAUSED,
            resume_payload("expired-1", 1, None)
        )
        .await
        .ok
    );
    assert!(
        !invoke_action(
            &host,
            ACTION_RESUME_PAUSED,
            resume_payload("staged-1", 1, None)
        )
        .await
        .ok
    );

    let expired = plugin.store().get_account("expired-1").unwrap().unwrap();
    let staged = plugin.store().get_account("staged-1").unwrap().unwrap();
    assert_eq!(expired.state, AccountState::SignInExpired);
    assert_eq!(staged.state, AccountState::Staged);
    assert_eq!(vendor_svc.calls().len(), calls_before);
}

#[tokio::test]
async fn quarantined_resume_failure_reports_error_and_keeps_reason() {
    let storage = Arc::new(FakeStorage::new());
    let host = TestHost::with_storage(Arc::clone(&storage)).await;
    let plugin = host.mount_accounts().await;
    let _vendor_svc = setup_vendor(&host).await;
    let reason = "Workspace restriction reported by provider";
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    host.set_state("c1", AccountState::Quarantined, Some(reason))
        .await;
    let paused = plugin.store().get_account("c1").unwrap().unwrap();

    storage.set_fail_put_prefix(Some("state:"));
    let res = invoke_action(
        &host,
        ACTION_RESUME_PAUSED,
        json!({
            "service": "service.dyna_model_pool",
            "account_id": "c1",
            "updated_at": paused.updated_at,
            "reason": paused.reason,
        }),
    )
    .await;
    assert!(!res.ok);
    assert!(res.message.unwrap().contains("simulated write failure"));

    let record = plugin.store().get_account("c1").unwrap().unwrap();
    assert_eq!(record.state, AccountState::Quarantined);
    assert_eq!(record.reason.as_deref(), Some(reason));

    let text = render_text(&host).await;
    assert!(text.contains(reason));
    assert!(text.contains("simulated write failure"));
}

#[tokio::test]
async fn quarantined_resume_delete_failure_keeps_paused_reason_and_ineligible() {
    let storage = Arc::new(FakeStorage::new());
    let host = TestHost::with_storage(Arc::clone(&storage)).await;
    let plugin = host.mount_accounts().await;
    let _vendor_svc = setup_vendor(&host).await;
    let reason = "Workspace restriction reported by provider";
    let now = now_unix_secs();
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    host.set_state("c1", AccountState::Quarantined, Some(reason))
        .await;
    plugin
        .quota()
        .record_refusal("c1", None, Some(now + 1800), now)
        .await
        .unwrap();
    let paused = plugin.store().get_account("c1").unwrap().unwrap();

    storage.set_fail_delete_prefix(Some("limit:"));
    let payload = resume_payload("c1", paused.updated_at, paused.reason.as_deref());
    let res = invoke_action(&host, ACTION_RESUME_PAUSED, payload).await;
    assert!(!res.ok);
    assert!(res.message.unwrap().contains("simulated delete failure"));

    let record = plugin.store().get_account("c1").unwrap().unwrap();
    assert_eq!(record.state, AccountState::Quarantined);
    assert_eq!(record.reason.as_deref(), Some(reason));

    let text = render_text(&host).await;
    assert!(text.contains(reason));
    assert!(text.contains("simulated delete failure"));

    let req = RouteRequest {
        provider_id: "anthropic".to_owned(),
        model: "claude-sonnet".to_owned(),
        session_id: None,
    };
    let routed = plugin
        .quota()
        .select_account_ms(&req, &HashSet::new(), now_unix_ms());
    assert!(matches!(routed, Err(QuotaError::NoAccounts(_))));
}

#[tokio::test]
async fn store_resume_quarantined_serializes_when_expiry_wins_first() {
    let storage = Arc::new(FakeStorage::new());
    let host = TestHost::with_storage(Arc::clone(&storage)).await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    host.set_state("c1", AccountState::Quarantined, Some("Paused"))
        .await;
    let paused = plugin.store().get_account("c1").unwrap().unwrap();
    let expected = PauseIdentity {
        updated_at: paused.updated_at,
        reason: paused.reason,
    };

    let barrier = storage.hold_next_put("state:");
    let store_a = Arc::clone(plugin.store());
    let expire_task = tokio::spawn(async move {
        store_a
            .set_account_state(
                "c1",
                AccountState::SignInExpired,
                Some("Expired".to_owned()),
                now_unix_secs() + 1,
            )
            .await
    });
    barrier.entered.notified().await;

    let quota_b = Arc::clone(plugin.quota());
    let resume_task = tokio::spawn(async move {
        quota_b
            .resume_quarantined("c1", &expected, now_unix_secs() + 2)
            .await
    });
    tokio::task::yield_now().await;
    barrier.release.notify_one();

    assert!(expire_task.await.unwrap().is_ok());
    assert!(matches!(
        resume_task.await.unwrap(),
        Err(QuotaError::Store(StoreError::StateConflict(_)))
    ));
    let final_rec = plugin.store().get_account("c1").unwrap().unwrap();
    assert_eq!(final_rec.state, AccountState::SignInExpired);
    assert_eq!(final_rec.reason.as_deref(), Some("Expired"));
}

#[tokio::test]
async fn store_resume_quarantined_serializes_when_resume_wins_first() {
    let storage = Arc::new(FakeStorage::new());
    let host = TestHost::with_storage(Arc::clone(&storage)).await;
    let plugin = host.mount_accounts().await;
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    host.set_state("c1", AccountState::Quarantined, Some("Paused"))
        .await;
    let paused = plugin.store().get_account("c1").unwrap().unwrap();
    let expected = PauseIdentity {
        updated_at: paused.updated_at,
        reason: paused.reason,
    };

    let barrier = storage.hold_next_put("state:");
    let quota_a = Arc::clone(plugin.quota());
    let resume_task = tokio::spawn(async move {
        quota_a
            .resume_quarantined("c1", &expected, now_unix_secs() + 1)
            .await
    });
    barrier.entered.notified().await;

    let store_b = Arc::clone(plugin.store());
    let expire_task = tokio::spawn(async move {
        store_b
            .set_account_state(
                "c1",
                AccountState::SignInExpired,
                Some("Expired".to_owned()),
                now_unix_secs() + 2,
            )
            .await
    });
    tokio::task::yield_now().await;
    barrier.release.notify_one();

    assert!(resume_task.await.unwrap().is_ok());
    assert!(expire_task.await.unwrap().is_ok());
    let final_rec = plugin.store().get_account("c1").unwrap().unwrap();
    assert_eq!(final_rec.state, AccountState::SignInExpired);
    assert_eq!(final_rec.reason.as_deref(), Some("Expired"));
}

#[tokio::test]
async fn public_clear_limit_rpc_stays_limit_only_for_quarantined_accounts() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let _vendor_svc = setup_vendor(&host).await;
    let now = now_unix_secs();
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    host.set_state("c1", AccountState::Quarantined, Some("Manual pause"))
        .await;
    plugin
        .quota()
        .record_refusal("c1", None, Some(now + 1800), now)
        .await
        .unwrap();

    host.call(
        contracts::ACCOUNT_CLEAR_LIMIT,
        json!({ "account_id": "c1" }),
    )
    .await;

    assert!(plugin.store().get_limit("c1").unwrap().is_none());
    let record = plugin.store().get_account("c1").unwrap().unwrap();
    assert_eq!(record.state, AccountState::Quarantined);
    assert_eq!(record.reason.as_deref(), Some("Manual pause"));
}
