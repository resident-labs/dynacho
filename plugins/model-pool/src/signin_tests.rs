use std::sync::Arc;

use serde_json::json;

use crate::accounts::{self, ACTION_SIGNIN_CANCEL, ACTION_SIGNIN_FINISH, ACTION_SIGNIN_START};
use crate::oauth_tests::MockOAuthAdapter;
use crate::store::Vendor;
use crate::test_support::{TestHost, ui_act, ui_render};
use crate::vendor::VendorAdapter;
use crate::{DynaModelPoolPlugin, SERVICE_NAME};

async fn plugin_with(adapter: MockOAuthAdapter) -> Arc<DynaModelPoolPlugin> {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    plugin
        .register_vendor(Arc::new(adapter) as Arc<dyn VendorAdapter>)
        .unwrap();
    plugin
}

async fn plugin() -> Arc<DynaModelPoolPlugin> {
    plugin_with(MockOAuthAdapter::new(Vendor::Claude, "aria@example.com")).await
}

async fn page(plugin: &DynaModelPoolPlugin) -> String {
    ui_render(plugin, accounts::SLOT).await
}

async fn start_claude(plugin: &DynaModelPoolPlugin) {
    let start = json!({ "service": SERVICE_NAME, "provider_id": "anthropic" });
    assert!(ui_act(plugin, ACTION_SIGNIN_START, start).await.ok);
}

fn state_in(page: &str) -> String {
    let url = page.split("state=").nth(1).unwrap();
    url.split(['&', '"']).next().unwrap().to_owned()
}

fn paste_field(plugin: &DynaModelPoolPlugin) -> String {
    let pending = plugin.own_accounts_snapshot().unwrap().pending_signin;
    accounts::input_field(&pending.unwrap().attempt_id)
}

fn claude_accounts(plugin: &DynaModelPoolPlugin) -> usize {
    plugin
        .store()
        .list_accounts(Some(Vendor::Claude))
        .unwrap()
        .len()
}

#[tokio::test]
async fn starting_a_sign_in_shows_the_link_and_a_paste_box() {
    let plugin = plugin().await;
    start_claude(&plugin).await;
    let page = page(&plugin).await;
    assert!(page.contains("auth.example.test/authorize"));
    assert!(page.contains("\"service\":\"client.clipboard\""));
    assert!(page.contains("Copy sign-in link"));
    assert!(page.contains(&paste_field(&plugin)));
    assert!(page.contains(ACTION_SIGNIN_FINISH));
    assert!(page.contains(ACTION_SIGNIN_CANCEL));
    assert!(page.contains("\"Cancel\""));
}

#[tokio::test]
async fn pasting_the_code_adds_the_account_and_clears_the_sign_in() {
    let plugin = plugin().await;
    start_claude(&plugin).await;
    let shown = page(&plugin).await;
    let field = paste_field(&plugin);
    let paste = json!({ "fields": { &field: format!("code123#{}", state_in(&shown)) } });
    let res = ui_act(&plugin, ACTION_SIGNIN_FINISH, paste).await;
    assert!(res.ok, "{res:?}");
    let accounts = plugin.store().list_accounts(Some(Vendor::Claude)).unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].label, "Claude 1");
    let after = page(&plugin).await;
    assert!(!after.contains(&field));
    assert!(after.contains("Claude 1"));
}

#[tokio::test]
async fn a_wrong_paste_keeps_the_sign_in_and_says_why() {
    let plugin = plugin().await;
    start_claude(&plugin).await;
    let paste = json!({ "text": "code123#not-the-state" });
    let res = ui_act(&plugin, ACTION_SIGNIN_FINISH, paste).await;
    assert!(!res.ok);
    let after = page(&plugin).await;
    assert!(after.contains("doesn't match this sign-in"));
    assert!(!after.contains("plugin error"));
    assert!(after.contains(&paste_field(&plugin)));
    assert_eq!(claude_accounts(&plugin), 0);
}

#[tokio::test]
async fn an_empty_paste_does_nothing_and_cancel_clears_the_sign_in() {
    let plugin = plugin().await;
    start_claude(&plugin).await;
    let field = paste_field(&plugin);
    let res = ui_act(&plugin, ACTION_SIGNIN_FINISH, json!({ "text": "  " })).await;
    assert!(res.ok);
    assert!(page(&plugin).await.contains(&field));
    ui_act(&plugin, ACTION_SIGNIN_CANCEL, json!({})).await;
    assert!(!page(&plugin).await.contains(&field));
    assert!(
        plugin
            .own_accounts_snapshot()
            .unwrap()
            .pending_signin
            .is_none()
    );
}

#[tokio::test]
async fn a_code_the_vendor_rejects_keeps_the_sign_in_open_with_the_error_in_the_panel() {
    let adapter = MockOAuthAdapter::new(Vendor::Claude, "aria@example.com");
    adapter
        .reject_first
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let plugin = plugin_with(adapter).await;
    start_claude(&plugin).await;
    let state = state_in(&page(&plugin).await);
    let wrong = json!({ "text": format!("mistyped#{state}") });
    assert!(!ui_act(&plugin, ACTION_SIGNIN_FINISH, wrong).await.ok);
    let after = page(&plugin).await;
    assert!(after.contains("Claude didn't accept that code"));
    assert!(after.contains(&paste_field(&plugin)));
    let retry = json!({ "text": format!("code123#{state}") });
    let res = ui_act(&plugin, ACTION_SIGNIN_FINISH, retry).await;
    assert!(res.ok, "{res:?}");
    assert_eq!(claude_accounts(&plugin), 1);
    assert!(!page(&plugin).await.contains("didn't accept"));
}
