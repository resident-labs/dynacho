use std::sync::Arc;
use std::time::Duration;

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiSurface};
use nacho_kernel::{BoxFuture, KernelError, Payload, PluginInstance};
use serde_json::json;
use tokio::sync::Notify;

use crate::oauth::{
    DEFAULT_OAUTH_EXPIRY_SECS, OAuthError, OAuthManager, SignInStatus, StartSignInReq,
    SubmitCallbackReq, parse_callback_input, validate_label,
};
use crate::quota::{BalanceState, QuotaReading, QuotaWindow, RouteRequest};
use crate::refresh::RefreshMode;
use crate::store::{AccountRecord, AccountState, SecretString, TokenGrant, Vendor};
use crate::ui::{AccountsUi, ActiveSignInView, UI_SURFACE_ID};
use crate::vendor::{
    ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq, StartOAuthRes,
    VendorAdapter, VendorError,
};
use crate::{DynaModelPoolPlugin, PLUGIN_ID, SERVICE_NAME};

struct MockOAuthAdapter {
    vendor: Vendor,
    identity: String,
    access_token: String,
    refresh_token: String,
    exchange_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl MockOAuthAdapter {
    fn new(vendor: Vendor, identity: &str) -> Self {
        Self {
            vendor,
            identity: identity.to_owned(),
            access_token: "sk-ant-oat01-top-secret-access".to_owned(),
            refresh_token: "sk-ant-ort01-top-secret-refresh".to_owned(),
            exchange_gate: None,
        }
    }
}

impl VendorAdapter for MockOAuthAdapter {
    fn vendor_id(&self) -> Vendor {
        self.vendor
    }

    fn complete<'a>(
        &'a self,
        _account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("complete")) })
    }

    fn refresh<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(async { Err(VendorError::Network("temporary".to_owned())) })
    }

    fn fetch_usage<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<QuotaReading, VendorError>> {
        Box::pin(async {
            Ok(QuotaReading {
                observed_at: 2_000,
                windows: vec![QuotaWindow {
                    model: None,
                    window_secs: 18_000,
                    used_percent: 42.0,
                    reset_at: Some(9_000),
                }],
                balance: BalanceState::Subscription,
            })
        })
    }

    fn start_oauth<'a>(
        &'a self,
        req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>> {
        Box::pin(async move {
            Ok(StartOAuthRes {
                auth_url: format!(
                    "https://auth.example.test/authorize?state={}&redirect={}",
                    req.state, req.redirect_uri
                ),
                pkce_verifier: SecretString::new("pkce-verifier-top-secret"),
                state: req.state,
            })
        })
    }

    fn exchange_oauth<'a>(
        &'a self,
        _req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>> {
        let identity = self.identity.clone();
        let access = self.access_token.clone();
        let refresh = self.refresh_token.clone();
        let gate = self.exchange_gate.clone();
        Box::pin(async move {
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
            Ok(ExchangeOAuthRes {
                identity: identity.clone(),
                label: identity,
                grant: TokenGrant {
                    access_token: SecretString::new(access),
                    refresh_token: SecretString::new(refresh),
                    expires_at: 9_000_000_000,
                },
                vendor_meta_json: "{}".to_owned(),
            })
        })
    }
}

fn action_req(action_id: &str, payload: serde_json::Value) -> UiActionReq {
    UiActionReq {
        surface_id: UI_SURFACE_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE_NAME.to_owned(),
        action_id: action_id.to_owned(),
        payload,
    }
}

#[test]
fn oauth_label_validation_and_callback_parsing() {
    assert_eq!(validate_label("Claude 1").unwrap(), "Claude 1");
    assert_eq!(validate_label(""), Err(OAuthError::InvalidLabel));
    assert_eq!(validate_label("aria@gmail.com"), Err(OAuthError::InvalidLabel));
    assert_eq!(validate_label("line1\nline2"), Err(OAuthError::InvalidLabel));
    assert_eq!(validate_label(&"a".repeat(129)), Err(OAuthError::InvalidLabel));

    let (code, state) =
        parse_callback_input("http://localhost:54545/callback?code=abc123&state=st_9").unwrap();
    assert_eq!(code, "abc123");
    assert_eq!(state.as_deref(), Some("st_9"));

    let (code2, state2) = parse_callback_input("rawcode#st_2").unwrap();
    assert_eq!(code2, "rawcode");
    assert_eq!(state2.as_deref(), Some("st_2"));

    let (code3, state3) = parse_callback_input("plaincode").unwrap();
    assert_eq!(code3, "plaincode");
    assert_eq!(state3, None);
    assert_eq!(parse_callback_input("   "), Err(OAuthError::MissingCode));
    assert_eq!(
        parse_callback_input("http://localhost:54545/callback?code=abc123"),
        Err(OAuthError::StateMismatch)
    );
    let cb_req = SubmitCallbackReq {
        attempt_id: "attempt_1".to_owned(),
        input: "secret-auth-code".to_owned(),
    };
    assert!(!format!("{cb_req:?}").contains("secret-auth-code"));
}

fn start_req(vendor: Vendor, label: &str, reconnect_account_id: Option<String>) -> StartSignInReq {
    StartSignInReq {
        vendor,
        label: label.to_owned(),
        reconnect_account_id,
        redirect_uri: None,
        loopback_callback_id: None,
    }
}

fn extract_state(url: &str) -> String {
    url.split("state=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap()
        .to_owned()
}

async fn run_ui_action(
    plugin: &DynaModelPoolPlugin,
    action_id: &str,
    payload: serde_json::Value,
) -> UiActionRes {
    plugin
        .invoke_service_from(
            Some("nacho.ui.registry"),
            SERVICE_NAME,
            "ui_action",
            Payload::json(&action_req(action_id, payload)).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn oauth_start_callback_paste_expiry_and_state_check() {
    let plugin = DynaModelPoolPlugin::in_memory().unwrap();
    let oauth = OAuthManager::new(Arc::clone(plugin.store()));
    let adapter = MockOAuthAdapter::new(Vendor::Claude, "aria@example.com");

    let s1 = oauth
        .start_sign_in(start_req(Vendor::Claude, "Claude Main", None), &adapter, 1_000)
        .await
        .unwrap();
    let mismatch = oauth
        .submit_callback(
            SubmitCallbackReq {
                attempt_id: s1.attempt_id.clone(),
                input: "mycode#wrong_state".to_owned(),
            },
            &adapter,
            1_010,
        )
        .await
        .unwrap_err();
    assert_eq!(mismatch, OAuthError::StateMismatch);
    let expired = oauth
        .poll_status(&s1.attempt_id, 1_000 + DEFAULT_OAUTH_EXPIRY_SECS)
        .unwrap();
    assert_eq!(expired.status, SignInStatus::Expired);

    let s2 = oauth
        .start_sign_in(start_req(Vendor::Claude, "Claude Work", None), &adapter, 2_000)
        .await
        .unwrap();
    let st2 = extract_state(&s2.auth_url);
    let done = oauth
        .submit_callback(
            SubmitCallbackReq {
                attempt_id: s2.attempt_id,
                input: format!("http://localhost:54545/callback?code=ok&state={st2}"),
            },
            &adapter,
            2_010,
        )
        .await
        .unwrap();
    assert_eq!(done.status, SignInStatus::Connected);
    let saved = plugin.store().get_account(&done.account_id.unwrap()).unwrap().unwrap();
    assert_eq!(saved.state, AccountState::Active);
    assert_eq!(saved.label, "Claude Work");
}

#[tokio::test]
async fn oauth_reconnect_rejects_wrong_identity_and_bumps_epoch_on_match() {
    let plugin = DynaModelPoolPlugin::in_memory().unwrap();
    let oauth = OAuthManager::new(Arc::clone(plugin.store()));
    let good = MockOAuthAdapter::new(Vendor::Claude, "aria@example.com");
    let wrong = MockOAuthAdapter::new(Vendor::Claude, "other@example.com");

    let s1 = oauth
        .start_sign_in(start_req(Vendor::Claude, "Claude 1", None), &good, 1_000)
        .await
        .unwrap();
    let acc_id = oauth
        .submit_callback(
            SubmitCallbackReq { attempt_id: s1.attempt_id, input: "code1".to_owned() },
            &good,
            1_005,
        )
        .await
        .unwrap()
        .account_id
        .unwrap();

    let r1 = oauth
        .start_sign_in(start_req(Vendor::Claude, "", Some(acc_id.clone())), &wrong, 1_100)
        .await
        .unwrap();
    let err = oauth
        .submit_callback(
            SubmitCallbackReq { attempt_id: r1.attempt_id, input: "code2".to_owned() },
            &wrong,
            1_105,
        )
        .await
        .unwrap_err();
    assert_eq!(err, OAuthError::WrongAccount);
    assert_eq!(plugin.store().get_account(&acc_id).unwrap().unwrap().registration_epoch, 1);

    let r2 = oauth
        .start_sign_in(start_req(Vendor::Claude, "", Some(acc_id.clone())), &good, 1_200)
        .await
        .unwrap();
    let ok = oauth
        .submit_callback(
            SubmitCallbackReq { attempt_id: r2.attempt_id, input: "code3".to_owned() },
            &good,
            1_205,
        )
        .await
        .unwrap();
    assert_eq!(ok.status, SignInStatus::Connected);
    assert_eq!(plugin.store().get_account(&acc_id).unwrap().unwrap().registration_epoch, 2);
}

#[tokio::test]
async fn ui_render_redacts_secrets_and_actions_manage_accounts() {
    let plugin = DynaModelPoolPlugin::in_memory().unwrap();
    plugin
        .register_vendor(Arc::new(MockOAuthAdapter::new(Vendor::Claude, "aria@example.com")))
        .unwrap();

    let denied = plugin
        .invoke_service_from(Some("evil.plugin"), SERVICE_NAME, "render", Payload::empty())
        .await
        .unwrap_err();
    assert!(matches!(denied, KernelError::Plugin { code, .. } if code == "forbidden"));

    assert!(
        run_ui_action(
            &plugin,
            "start_sign_in",
            json!({ "vendor": "claude", "account_label": "Claude Primary" }),
        )
        .await
        .ok
    );
    let finish = run_ui_action(
        &plugin,
        "submit_callback",
        json!({ "oauth_callback_input": "code_xyz" }),
    )
    .await;
    assert!(finish.ok);
    let acc_id = finish.data["account_id"].as_str().unwrap().to_owned();

    assert!(
        run_ui_action(&plugin, "set_preferred", json!({ "vendor": "claude", "account_id": acc_id }))
            .await
            .ok
    );
    assert_eq!(
        plugin.store().get_preference(Vendor::Claude).unwrap().as_deref(),
        Some(acc_id.as_str())
    );

    let surface_payload = plugin
        .invoke_service_from(Some("nacho.ui.registry"), SERVICE_NAME, "render", Payload::empty())
        .await
        .unwrap();
    let rendered = String::from_utf8(surface_payload.body.clone()).unwrap();
    assert!(rendered.contains("Claude Primary"));
    assert!(rendered.contains("Preferred"));
    assert!(!rendered.contains("sk-ant-oat01-top-secret-access"));
    assert!(!rendered.contains("sk-ant-ort01-top-secret-refresh"));
    assert!(!rendered.contains("pkce-verifier-top-secret"));
    let surface: UiSurface = surface_payload.parse_json().unwrap();
    assert_eq!(surface.id, UI_SURFACE_ID);

    assert!(run_ui_action(&plugin, "confirm_remove", json!({ "account_id": acc_id })).await.ok);
    assert!(plugin.store().get_account(&acc_id).unwrap().is_none());
}

#[tokio::test]
async fn concurrent_submit_callback_rejects_second_caller() {
    let plugin = DynaModelPoolPlugin::in_memory().unwrap();
    let oauth = Arc::new(OAuthManager::new(Arc::clone(plugin.store())));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let adapter = Arc::new(MockOAuthAdapter {
        exchange_gate: Some((Arc::clone(&entered), Arc::clone(&release))),
        ..MockOAuthAdapter::new(Vendor::Claude, "aria@example.com")
    });
    let started = oauth
        .start_sign_in(start_req(Vendor::Claude, "Claude Race", None), adapter.as_ref(), 1_000)
        .await
        .unwrap();

    let (o1, a1, id1) = (Arc::clone(&oauth), Arc::clone(&adapter), started.attempt_id.clone());
    let t1 = tokio::spawn(async move {
        o1.submit_callback(
            SubmitCallbackReq { attempt_id: id1, input: "c1".to_owned() },
            a1.as_ref(),
            1_010,
        )
        .await
    });
    entered.notified().await;

    let second = oauth
        .submit_callback(
            SubmitCallbackReq { attempt_id: started.attempt_id, input: "c2".to_owned() },
            adapter.as_ref(),
            1_010,
        )
        .await
        .unwrap_err();
    assert_eq!(second, OAuthError::AttemptInactive);
    release.notify_one();
    assert_eq!(t1.await.unwrap().unwrap().status, SignInStatus::Connected);
    assert_eq!(plugin.store().list_accounts(Some(Vendor::Claude)).unwrap().len(), 1);
}

#[tokio::test]
async fn reconnect_clears_cooldown_and_refresh_backoff() {
    let plugin = DynaModelPoolPlugin::in_memory().unwrap();
    let adapter = Arc::new(MockOAuthAdapter::new(Vendor::Claude, "aria@example.com"));
    plugin.register_vendor(Arc::clone(&adapter) as Arc<dyn VendorAdapter>).unwrap();

    assert!(
        run_ui_action(&plugin, "start_sign_in", json!({ "vendor": "claude", "account_label": "Claude 1" }))
            .await
            .ok
    );
    let done = run_ui_action(&plugin, "submit_callback", json!({ "oauth_callback_input": "c1" })).await;
    let acc_id = done.data["account_id"].as_str().unwrap().to_owned();

    plugin
        .quota()
        .record_cooldown(&acc_id, None, Duration::from_secs(600), "rate_limit")
        .unwrap();
    assert!(
        plugin
            .refresh()
            .refresh_account(&acc_id, adapter.as_ref(), RefreshMode::Force, 2_000)
            .await
            .is_err()
    );
    assert!(plugin.refresh().backoff_state(&acc_id).unwrap().is_some());

    assert!(
        run_ui_action(&plugin, "start_reconnect", json!({ "vendor": "claude", "account_id": acc_id }))
            .await
            .ok
    );
    assert!(run_ui_action(&plugin, "submit_callback", json!({ "oauth_callback_input": "c2" })).await.ok);
    assert!(plugin.refresh().backoff_state(&acc_id).unwrap().is_none());
    let req = RouteRequest {
        vendor: Vendor::Claude,
        model: "claude-sonnet-4".to_owned(),
        session_id: None,
    };
    let sel = plugin
        .quota()
        .select_account(&req, &std::collections::HashSet::new(), crate::quota::now_unix_secs())
        .unwrap();
    assert_eq!(sel.account.id, acc_id);
}

#[tokio::test]
async fn duplicate_reconnect_rejected_while_exchanging() {
    let plugin = DynaModelPoolPlugin::in_memory().unwrap();
    let oauth = Arc::new(OAuthManager::new(Arc::clone(plugin.store())));
    let fast = MockOAuthAdapter::new(Vendor::Claude, "aria@example.com");
    let init = oauth
        .start_sign_in(start_req(Vendor::Claude, "Claude 1", None), &fast, 1_000)
        .await
        .unwrap();
    let acc_id = oauth
        .submit_callback(
            SubmitCallbackReq { attempt_id: init.attempt_id, input: "c0".to_owned() },
            &fast,
            1_005,
        )
        .await
        .unwrap()
        .account_id
        .unwrap();

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gated = Arc::new(MockOAuthAdapter {
        exchange_gate: Some((Arc::clone(&entered), Arc::clone(&release))),
        ..MockOAuthAdapter::new(Vendor::Claude, "aria@example.com")
    });
    let r1 = oauth
        .start_sign_in(start_req(Vendor::Claude, "", Some(acc_id.clone())), gated.as_ref(), 1_100)
        .await
        .unwrap();
    let (o1, a1, id1) = (Arc::clone(&oauth), Arc::clone(&gated), r1.attempt_id.clone());
    let t1 = tokio::spawn(async move {
        o1.submit_callback(
            SubmitCallbackReq { attempt_id: id1, input: "c1".to_owned() },
            a1.as_ref(),
            1_110,
        )
        .await
    });
    entered.notified().await;

    let dup = oauth
        .start_sign_in(start_req(Vendor::Claude, "", Some(acc_id.clone())), &fast, 1_115)
        .await
        .unwrap_err();
    assert_eq!(dup, OAuthError::ReconnectUnavailable(acc_id));
    release.notify_one();
    assert_eq!(t1.await.unwrap().unwrap().status, SignInStatus::Connected);
}

#[test]
fn ui_active_attempt_guards_ignore_stale_id() {
    let ui = AccountsUi::new();
    ui.set_active_attempt(Some(ActiveSignInView {
        attempt_id: "attempt_new".to_owned(),
        vendor: Vendor::Claude,
        auth_url: "https://auth.example.test".to_owned(),
        reconnect_account_id: None,
        status_text: "Waiting".to_owned(),
        error_text: None,
    }))
    .unwrap();
    assert!(!ui.set_active_attempt_error_if("attempt_old", "boom".to_owned()).unwrap());
    assert!(!ui.clear_active_attempt_if("attempt_old").unwrap());
    assert!(ui.active_attempt().unwrap().unwrap().error_text.is_none());
    assert!(ui.set_active_attempt_error_if("attempt_new", "boom".to_owned()).unwrap());
    assert_eq!(ui.active_attempt().unwrap().unwrap().error_text.as_deref(), Some("boom"));
    assert!(ui.clear_active_attempt_if("attempt_new").unwrap());
    assert!(ui.active_attempt().unwrap().is_none());
}
