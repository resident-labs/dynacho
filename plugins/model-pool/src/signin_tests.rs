use std::sync::Arc;

use nacho_contracts::ui::UiActionRes;
use nacho_kernel::{Payload, PluginInstance};
use serde_json::{Value, json};

use crate::accounts::{self, AccountsView};
use crate::oauth_tests::MockOAuthAdapter;
use crate::store::Vendor;
use crate::test_support::TestHost;
use crate::vendor::VendorAdapter;
use crate::{DynaModelPoolPlugin, SERVICE_NAME};

async fn plugin() -> Arc<DynaModelPoolPlugin> {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    plugin
        .register_vendor(
            Arc::new(MockOAuthAdapter::new(Vendor::Claude, "aria@example.com"))
                as Arc<dyn VendorAdapter>,
        )
        .unwrap();
    plugin
}

async fn act(plugin: &DynaModelPoolPlugin, action_id: &str, payload: Value) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.model-pool.home-card",
        "plugin_id": "dyna.model-pool",
        "service": SERVICE_NAME,
        "action_id": action_id,
        "payload": payload,
    });
    plugin
        .invoke_service(SERVICE_NAME, "ui_action", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn card(plugin: &DynaModelPoolPlugin) -> String {
    let out = plugin
        .invoke_service(
            SERVICE_NAME,
            "render_ui",
            Payload::json(&json!({ "slot": accounts::SLOT })).unwrap(),
        )
        .await
        .unwrap();
    String::from_utf8(out.body.to_vec()).unwrap()
}

fn state_in(card: &str) -> String {
    let url = card.split("state=").nth(1).unwrap();
    url.split(['&', '"']).next().unwrap().to_owned()
}

#[test]
fn the_page_offers_both_vendors_and_no_paste_box_before_a_sign_in_starts() {
    let view = AccountsView {
        accounts: Vec::new(),
        signin: Default::default(),
        api: Default::default(),
    };
    let card = serde_json::to_string(&accounts::surface(&view)).unwrap();
    assert!(card.contains("connect-claude"));
    assert!(card.contains("connect-codex"));
    assert!(card.contains("ChatGPT"));
    assert!(card.contains("model_pool.signin_start"));
    assert!(!card.contains("dyna_pool_callback"));
}

#[tokio::test]
async fn starting_a_sign_in_shows_the_link_and_a_paste_box() {
    let plugin = plugin().await;
    let res = act(
        &plugin,
        "model_pool.signin_start",
        json!({ "vendor": "claude" }),
    )
    .await;
    assert!(res.ok);
    let card = card(&plugin).await;
    assert!(card.contains("auth.example.test/authorize"));
    assert!(card.contains("\"service\":\"client.clipboard\""));
    assert!(card.contains("Copy sign-in link"));
    assert!(!card.contains("selectable_text"));
    assert!(card.contains("dyna_pool_callback"));
    assert!(card.contains("model_pool.signin_finish"));
    assert!(card.contains("model_pool.signin_cancel"));
    assert!(card.contains("\"Cancel\""));
}

#[tokio::test]
async fn pasting_the_code_adds_the_account_and_clears_the_sign_in() {
    let plugin = plugin().await;
    act(
        &plugin,
        "model_pool.signin_start",
        json!({ "vendor": "claude" }),
    )
    .await;
    let shown = card(&plugin).await;
    let state = state_in(&shown);
    let field = shown
        .split("dyna_pool_callback.")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .map(|attempt| format!("dyna_pool_callback.{attempt}"))
        .unwrap();
    let res = act(
        &plugin,
        "model_pool.signin_finish",
        json!({ "fields": { field: format!("code123#{state}") } }),
    )
    .await;
    assert!(res.ok, "{res:?}");
    let accounts = plugin.store().list_accounts(Some(Vendor::Claude)).unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].label, "Claude 1");
    let after = card(&plugin).await;
    assert!(!after.contains("dyna_pool_callback"));
    assert!(after.contains("Claude 1"));
}

#[tokio::test]
async fn a_wrong_paste_keeps_the_sign_in_and_says_why() {
    let plugin = plugin().await;
    act(
        &plugin,
        "model_pool.signin_start",
        json!({ "vendor": "claude" }),
    )
    .await;
    let res = act(
        &plugin,
        "model_pool.signin_finish",
        json!({ "text": "code123#not-the-state" }),
    )
    .await;
    assert!(!res.ok);
    let after = card(&plugin).await;
    assert!(after.contains("doesn't match this sign-in"));
    assert!(!after.contains("plugin error"));
    assert!(after.contains("dyna_pool_callback"));
    assert!(
        plugin
            .store()
            .list_accounts(Some(Vendor::Claude))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn an_empty_paste_does_nothing_and_cancel_clears_the_sign_in() {
    let plugin = plugin().await;
    act(
        &plugin,
        "model_pool.signin_start",
        json!({ "vendor": "claude" }),
    )
    .await;
    let res = act(&plugin, "model_pool.signin_finish", json!({ "text": "  " })).await;
    assert!(res.ok);
    assert!(card(&plugin).await.contains("dyna_pool_callback"));
    act(&plugin, "model_pool.signin_cancel", json!({})).await;
    assert!(!card(&plugin).await.contains("dyna_pool_callback"));
}

#[tokio::test]
async fn a_code_the_vendor_rejects_keeps_the_sign_in_open_with_the_error_in_the_panel() {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    let adapter = MockOAuthAdapter::new(Vendor::Claude, "aria@example.com");
    adapter
        .reject_first
        .store(true, std::sync::atomic::Ordering::SeqCst);
    plugin
        .register_vendor(Arc::new(adapter) as Arc<dyn VendorAdapter>)
        .unwrap();
    act(
        &plugin,
        "model_pool.signin_start",
        json!({ "vendor": "claude" }),
    )
    .await;
    let shown = card(&plugin).await;
    let state = state_in(&shown);
    let res = act(
        &plugin,
        "model_pool.signin_finish",
        json!({ "text": format!("mistyped#{state}") }),
    )
    .await;
    assert!(!res.ok);
    let after = card(&plugin).await;
    assert!(after.contains("Claude didn't accept that code"));
    assert!(after.contains("dyna_pool_callback"));
    let retry = act(
        &plugin,
        "model_pool.signin_finish",
        json!({ "text": format!("code123#{state}") }),
    )
    .await;
    assert!(retry.ok, "{retry:?}");
    assert_eq!(
        plugin
            .store()
            .list_accounts(Some(Vendor::Claude))
            .unwrap()
            .len(),
        1
    );
}
