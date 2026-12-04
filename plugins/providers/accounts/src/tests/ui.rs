use std::sync::Arc;

use dyna_accounts_contracts::{
    self as contracts, AccountState, AuthKind, PendingSignIn, SignInStep,
};
use nacho_contracts::ui::{Axis, Justify, UiActionReq, UiActionRes, UiNode, UiSurface};
use nacho_kernel::{Payload, PluginInstance};
use serde_json::{Value, json};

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
    let shell_calls = host.shell.calls();
    assert!(shell_calls.iter().any(|(m, v)| {
        m == "register_slot_provider" && v["slot"] == SETTINGS_SLOT
    }));
    assert!(!shell_calls.iter().any(|(m, v)| {
        m == "register_slot_provider" && v["slot"] == "home_cards"
    }));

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
async fn settings_clear_limit_action_clears_active_limit() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let _vendor_svc = setup_vendor(&host).await;
    let now = now_unix_secs();
    host.upsert_account("c1", "anthropic", "Claude 1", AccountState::Active)
        .await;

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

fn find_clickable<'a>(node: &'a UiNode, target_id: &str) -> Option<&'a UiNode> {
    match node {
        UiNode::Clickable { id, .. } if id == target_id => Some(node),
        UiNode::Clickable { children, .. }
        | UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. } => children
            .iter()
            .find_map(|child| find_clickable(child, target_id)),
        _ => None,
    }
}

fn assert_available_row_header(
    node: &UiNode,
    action: &str,
    expected_payload: Value,
    cue: &str,
    chevron: &str,
) {
    let UiNode::Clickable {
        style,
        action_id,
        payload,
        children,
        ..
    } = node
    else {
        panic!("expected clickable provider row");
    };
    assert_eq!(
        (style.axis, style.gap, style.justify),
        (Axis::Vertical, None, None)
    );
    assert_eq!((action_id.as_str(), payload), (action, &expected_payload));
    let [
        UiNode::Row {
            gap: 12,
            children: row,
        },
    ] = children.as_slice()
    else {
        panic!("expected wrapping header row");
    };
    let [
        UiNode::Box { .. },
        UiNode::Box {
            style: right,
            children: right_items,
        },
    ] = row.as_slice()
    else {
        panic!("expected provider info and end-aligned cue without spacer");
    };
    assert_eq!(
        (right.axis, right.gap, right.justify, right.flex_grow),
        (Axis::Horizontal, Some(8), Some(Justify::End), Some(2))
    );
    assert!(matches!(
        right_items.as_slice(),
        [UiNode::RichText { value, .. }, UiNode::Icon { name, .. }]
            if value == cue && name == chevron
    ));
}

#[tokio::test]
async fn available_provider_rows_wrap_cleanly_collapsed_and_expanded() {
    let host = TestHost::new().await;
    let _plugin = host.mount_accounts().await;
    let vendor_svc = setup_vendor(&host).await;

    let collapsed: UiSurface = host
        .call("render_ui", json!({ "slot": SETTINGS_SLOT }))
        .await
        .parse_json()
        .unwrap();
    let claude = find_clickable(&collapsed.root, "connect-anthropic").unwrap();
    let opencode = find_clickable(&collapsed.root, "connect-opencode-go").unwrap();
    assert_available_row_header(
        claude,
        ACTION_SIGNIN_START,
        json!({ "service": "service.dyna_model_pool", "provider_id": "anthropic" }),
        "Connect",
        "chevron-right",
    );
    assert_available_row_header(
        opencode,
        ACTION_SIGNIN_START,
        json!({ "service": "service.dyna_model_pool", "provider_id": "opencode-go" }),
        "Add key",
        "chevron-right",
    );

    *vendor_svc.pending.lock().unwrap() = Some(PendingSignIn {
        attempt_id: "att-2".to_owned(),
        provider_id: "opencode-go".to_owned(),
        reconnect_account_id: None,
        step: SignInStep::ApiKey {
            instructions: "Paste key".to_owned(),
            placeholder: "sk-...".to_owned(),
            label_placeholder: "Personal".to_owned(),
        },
    });
    let expanded: UiSurface = host
        .call("render_ui", json!({ "slot": SETTINGS_SLOT }))
        .await
        .parse_json()
        .unwrap();
    let opencode_open = find_clickable(&expanded.root, "connect-opencode-go").unwrap();
    assert_available_row_header(
        opencode_open,
        ACTION_SIGNIN_CANCEL,
        json!({}),
        "Cancel",
        "chevron-down",
    );
}
