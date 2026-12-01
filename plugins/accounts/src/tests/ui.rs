use std::sync::Arc;

use dyna_accounts_contracts::{
    self as contracts, AccountReadingEntry, AccountState, AuthKind, BalanceState, PendingSignIn,
    QuotaReading, QuotaWindow, RefreshUsageRes, SignInStep,
};
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiSurface};
use nacho_kernel::{Payload, PluginInstance};
use serde_json::{Value, json};

use crate::home_card::{ACTION_OPEN_SETTINGS, ACTION_REFRESH, SLOT_HOME};
use crate::quota::now_unix_secs;
use crate::tests::support::{FakeService, TestHost, sample_provider};
use crate::ui::{
    ACTION_CLEAR_LIMIT, ACTION_REMOVE, ACTION_REMOVE_ASK, ACTION_SET_PREFERRED,
    ACTION_SIGNIN_CANCEL, ACTION_SIGNIN_START, SLOT as SETTINGS_SLOT,
};
use crate::{PLUGIN_ID, SERVICE_NAME};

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
    let vendor_svc = Arc::new(FakeService::new("dyna.model-pool", "service.dyna_model_pool"));
    host.kernel
        .register_plugin(Arc::clone(&vendor_svc) as Arc<dyn PluginInstance>, Payload::empty())
        .await
        .unwrap();
    host.register_provider(
        "dyna.model-pool",
        sample_provider("anthropic", "Claude", "service.dyna_model_pool", AuthKind::SignIn),
    )
    .await;
    host.register_provider(
        "dyna.model-pool",
        sample_provider("opencode-go", "OpenCode Go", "service.dyna_model_pool", AuthKind::ApiKey),
    )
    .await;
    vendor_svc
}

#[tokio::test]
async fn settings_empty_state_and_auth_kind_labels() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;

    let empty: UiSurface = host
        .call("render_ui", json!({ "slot": SETTINGS_SLOT }))
        .await
        .parse_json()
        .unwrap();
    assert!(serde_json::to_string(&empty).unwrap().contains("No account providers installed"));

    let _vendor = setup_vendor(&host).await;
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("g1", "opencode-go", "Go 1", AccountState::Quarantined)
        .await;

    let rendered: UiSurface = host
        .call("render_ui", json!({ "slot": SETTINGS_SLOT }))
        .await
        .parse_json()
        .unwrap();
    let text = serde_json::to_string(&rendered).unwrap();
    assert!(text.contains("CONNECTED · 2"));
    assert!(text.contains("Add key"));
    assert!(text.contains("Replace key"));
    assert!(text.contains("Connect"));
}

#[tokio::test]
async fn settings_actions_prefer_signin_and_remove() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    let vendor_svc = setup_vendor(&host).await;
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;
    host.upsert_account("g1", "opencode-go", "Go 1", AccountState::Quarantined)
        .await;

    let res: UiActionRes = host
        .call(
            "ui_action",
            action_req(
                ACTION_SET_PREFERRED,
                json!({ "service": "service.dyna_model_pool", "account_id": "c1", "preferred": true }),
            ),
        )
        .await
        .parse_json()
        .unwrap();
    assert!(res.ok);

    *vendor_svc.pending.lock().unwrap() = Some(PendingSignIn {
        attempt_id: "att-1".to_owned(),
        provider_id: "anthropic".to_owned(),
        reconnect_account_id: None,
        step: SignInStep::OAuthLink {
            auth_url: "https://auth.test".to_owned(),
            instructions: "Open link".to_owned(),
            placeholder: "Paste code".to_owned(),
        },
    });
    host.call(
        "ui_action",
        action_req(
            ACTION_SIGNIN_START,
            json!({ "service": "service.dyna_model_pool", "provider_id": "anthropic" }),
        ),
    )
    .await;
    host.call("ui_action", action_req(ACTION_SIGNIN_CANCEL, json!({})))
        .await;
    host.call(
        "ui_action",
        action_req(
            ACTION_REMOVE_ASK,
            json!({ "service": "service.dyna_model_pool", "account_id": "g1" }),
        ),
    )
    .await;
    host.call("ui_action", action_req(ACTION_REMOVE, json!({})))
        .await;

    let calls = vendor_svc.calls();
    assert!(calls.iter().any(|(m, _)| m == contracts::SIGNIN_START));
    assert!(calls.iter().any(|(m, _)| m == contracts::SIGNIN_CANCEL));
    assert!(calls.iter().any(|(m, _)| m == contracts::ACCOUNT_DELETE_CREDENTIALS));
}

#[tokio::test]
async fn home_card_empty_state_and_open_settings_fallback() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;

    let empty_home: UiSurface = host
        .call("render_ui", json!({ "slot": SLOT_HOME }))
        .await
        .parse_json()
        .unwrap();
    let empty_text = serde_json::to_string(&empty_home).unwrap();
    assert!(empty_text.contains("MODEL USAGE"));
    assert!(empty_text.contains("Add account"));

    let open_res: UiActionRes = host
        .call("ui_action", action_req(ACTION_OPEN_SETTINGS, json!({})))
        .await
        .parse_json()
        .unwrap();
    assert!(open_res.ok);
    let shell_calls = host.shell.calls();
    assert!(shell_calls.iter().any(|(m, v)| {
        m == "ui_action" && v["action_id"] == "set_view" && v["payload"]["view"] == "settings"
    }));

    *host.shell.views.lock().unwrap() = vec![
        json!({ "id": "dyna.home", "title": "Home" }),
        json!({ "id": "dyna.settings", "title": "Settings" }),
    ];
    let open_registered: UiActionRes = host
        .call("ui_action", action_req(ACTION_OPEN_SETTINGS, json!({})))
        .await
        .parse_json()
        .unwrap();
    assert!(open_registered.ok);
    let shell_calls = host.shell.calls();
    assert!(shell_calls.iter().any(|(m, v)| {
        m == "ui_action" && v["action_id"] == "set_view" && v["payload"]["view"] == "dyna.settings"
    }));
}

#[tokio::test]
async fn home_card_refresh_usage_and_clear_limit() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let vendor_svc = setup_vendor(&host).await;
    let now = now_unix_secs();
    *vendor_svc.refresh_res.lock().unwrap() = RefreshUsageRes {
        readings: vec![AccountReadingEntry {
            account_id: "c1".to_owned(),
            reading: QuotaReading {
                observed_at: now,
                windows: vec![QuotaWindow {
                    model: None,
                    window_secs: 604_800,
                    used_percent: 42.0,
                    reset_at: Some(now + 86_400),
                }],
                balance: BalanceState::Subscription,
            },
        }],
        errors: Vec::new(),
    };
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;

    let refresh_res: UiActionRes = host
        .call("ui_action", action_req(ACTION_REFRESH, json!({})))
        .await
        .parse_json()
        .unwrap();
    assert!(refresh_res.ok);
    assert!(plugin.quota().get_reading("c1", now).unwrap().is_some());

    plugin
        .quota()
        .record_refusal("c1", None, Some(now + 600), now)
        .await
        .unwrap();
    let clear_res: UiActionRes = host
        .call(
            "ui_action",
            action_req(
                ACTION_CLEAR_LIMIT,
                json!({ "service": "service.dyna_model_pool", "account_id": "c1" }),
            ),
        )
        .await
        .parse_json()
        .unwrap();
    assert!(clear_res.ok);
    assert!(plugin.store().get_limit("c1").unwrap().is_none());
}
