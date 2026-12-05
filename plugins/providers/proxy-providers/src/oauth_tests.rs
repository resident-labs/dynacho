use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dyna_accounts_contracts::ReservedAccountId;
use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;
use nacho_kernel::{BoxFuture, Payload, PluginInstance};
use serde_json::json;
use tokio::sync::Notify;

use crate::oauth::{
    DEFAULT_OAUTH_EXPIRY_SECS, OAuthError, OAuthManager, SignInStatus, SignInStatusRes,
    StartSignInReq, StartSignInRes, SubmitCallbackReq, parse_callback_input, validate_label,
};
use crate::refresh::RefreshMode;
use crate::store::{AccountRecord, AccountState, SecretString, TokenGrant, Vendor};
use crate::test_support::{TestHost, seed_account};
use crate::vendor::{
    ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq, StartOAuthRes,
    VendorAdapter, VendorError,
};
use crate::{DynaModelPoolPlugin, SERVICE_NAME};

pub(crate) struct MockOAuthAdapter {
    vendor: Vendor,
    identity: String,
    access_token: String,
    refresh_token: String,
    exchange_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    started: AtomicBool,
    pub(crate) reject_first: AtomicBool,
}

impl MockOAuthAdapter {
    pub(crate) fn new(vendor: Vendor, identity: &str) -> Self {
        Self {
            vendor,
            identity: identity.to_owned(),
            access_token: "sk-ant-oat01-top-secret-access".to_owned(),
            refresh_token: "sk-ant-ort01-top-secret-refresh".to_owned(),
            exchange_gate: None,
            started: AtomicBool::new(false),
            reject_first: AtomicBool::new(false),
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

    fn start_oauth<'a>(
        &'a self,
        req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>> {
        self.started.store(true, Ordering::SeqCst);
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
        req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>> {
        if req.state.is_empty() {
            return Box::pin(async { Err(VendorError::Other("missing state".to_owned())) });
        }
        let identity = self.identity.clone();
        let access = self.access_token.clone();
        let refresh = self.refresh_token.clone();
        let gate = self.exchange_gate.clone();
        let reject = self.reject_first.swap(false, Ordering::SeqCst);
        Box::pin(async move {
            if reject {
                return Err(VendorError::Network("upstream http 400".to_owned()));
            }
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

fn start_req(vendor: Vendor, label: &str, reconnect_account_id: Option<String>) -> StartSignInReq {
    StartSignInReq {
        vendor,
        label: label.to_owned(),
        reconnect_account_id,
        redirect_uri: None,
        loopback_callback_id: None,
    }
}

async fn submit(
    oauth: &OAuthManager,
    adapter: &MockOAuthAdapter,
    attempt_id: &str,
    code: &str,
    now: i64,
) -> Result<SignInStatusRes, OAuthError> {
    oauth
        .submit_callback(
            SubmitCallbackReq {
                attempt_id: attempt_id.to_owned(),
                input: code.to_owned(),
            },
            adapter,
            now,
        )
        .await
}

async fn signed_in_account(oauth: &OAuthManager, adapter: &MockOAuthAdapter) -> String {
    let started = oauth
        .start_sign_in(start_req(Vendor::Codex, "ChatGPT 1", None), adapter, 1_000)
        .await
        .unwrap();
    submit(oauth, adapter, &started.attempt_id, "code1", 1_005)
        .await
        .unwrap()
        .account_id
        .unwrap()
}

async fn reconnect(
    oauth: &OAuthManager,
    adapter: &MockOAuthAdapter,
    acc_id: &str,
    now: i64,
) -> String {
    oauth
        .start_sign_in(
            start_req(Vendor::Codex, "", Some(acc_id.to_owned())),
            adapter,
            now,
        )
        .await
        .unwrap()
        .attempt_id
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

#[test]
fn oauth_label_validation_and_callback_parsing() {
    assert_eq!(validate_label("ChatGPT 1").unwrap(), "ChatGPT 1");
    assert_eq!(validate_label(""), Err(OAuthError::InvalidLabel));
    assert_eq!(
        validate_label("aria@gmail.com"),
        Err(OAuthError::InvalidLabel)
    );
    assert_eq!(
        validate_label("line1\nline2"),
        Err(OAuthError::InvalidLabel)
    );
    assert_eq!(
        validate_label(&"a".repeat(129)),
        Err(OAuthError::InvalidLabel)
    );

    let (code, state) =
        parse_callback_input("http://localhost:1455/auth/callback?code=abc123&state=st_9").unwrap();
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
        parse_callback_input("http://localhost:1455/auth/callback?code=abc123"),
        Err(OAuthError::StateMismatch)
    );
    let cb_req = SubmitCallbackReq {
        attempt_id: "attempt_1".to_owned(),
        input: "secret-auth-code".to_owned(),
    };
    assert!(!format!("{cb_req:?}").contains("secret-auth-code"));
}

#[tokio::test]
async fn oauth_start_callback_paste_expiry_and_state_check() {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    let oauth = OAuthManager::new(Arc::clone(plugin.store()));
    let adapter = MockOAuthAdapter::new(Vendor::Codex, "aria@example.com");

    let s1 = oauth
        .start_sign_in(
            start_req(Vendor::Codex, "ChatGPT Main", None),
            &adapter,
            1_000,
        )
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
        .start_sign_in(
            start_req(Vendor::Codex, "ChatGPT Work", None),
            &adapter,
            2_000,
        )
        .await
        .unwrap();
    let st2 = extract_state(&s2.auth_url);
    let done = oauth
        .submit_callback(
            SubmitCallbackReq {
                attempt_id: s2.attempt_id,
                input: format!("http://localhost:1455/auth/callback?code=ok&state={st2}"),
            },
            &adapter,
            2_010,
        )
        .await
        .unwrap();
    assert_eq!(done.status, SignInStatus::Connected);
    let account_id = done.account_id.unwrap();
    assert!(plugin.store().get_account(&account_id).unwrap().is_some());
    let summary = host.accounts.get(&account_id).unwrap();
    assert_eq!(summary.state, AccountState::Active);
    assert_eq!(summary.label, "ChatGPT Work");
}

#[tokio::test]
async fn oauth_reconnect_to_legacy_reserved_account_does_not_start_oauth() {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    let store = plugin.store();
    let oauth = OAuthManager::new(Arc::clone(store));
    let identity = "legacy@example.test";
    seed_account(&host, store, DEFAULT_ACCOUNT_ID, Vendor::Codex, identity).await;
    let credentials = store.get_account(DEFAULT_ACCOUNT_ID).unwrap();
    let adapter = MockOAuthAdapter::new(Vendor::Codex, identity);
    let err = oauth
        .start_sign_in(
            start_req(Vendor::Codex, "", Some(DEFAULT_ACCOUNT_ID.to_owned())),
            &adapter,
            1_000,
        )
        .await
        .unwrap_err();
    assert_eq!(err, OAuthError::ReservedAccountId(ReservedAccountId));
    assert!(!adapter.started.load(Ordering::SeqCst));
    assert_eq!(store.get_account(DEFAULT_ACCOUNT_ID).unwrap(), credentials);
}

#[tokio::test]
async fn oauth_reconnect_rejects_a_wrong_identity() {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    let oauth = OAuthManager::new(Arc::clone(plugin.store()));
    let good = MockOAuthAdapter::new(Vendor::Codex, "aria@example.com");
    let wrong = MockOAuthAdapter::new(Vendor::Codex, "other@example.com");
    let acc_id = signed_in_account(&oauth, &good).await;

    let r1 = reconnect(&oauth, &wrong, &acc_id, 1_100).await;
    let err = submit(&oauth, &wrong, &r1, "code2", 1_105)
        .await
        .unwrap_err();
    assert_eq!(err, OAuthError::WrongAccount);
    assert_eq!(
        plugin
            .store()
            .get_account(&acc_id)
            .unwrap()
            .unwrap()
            .grant
            .access_token
            .expose(),
        "sk-ant-oat01-top-secret-access"
    );
}

#[tokio::test]
async fn oauth_reconnect_restores_the_account_on_match() {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    let oauth = OAuthManager::new(Arc::clone(plugin.store()));
    let good = MockOAuthAdapter::new(Vendor::Codex, "aria@example.com");
    let acc_id = signed_in_account(&oauth, &good).await;

    let r2 = reconnect(&oauth, &good, &acc_id, 1_200).await;
    let ok = submit(&oauth, &good, &r2, "code3", 1_205).await.unwrap();
    assert_eq!(ok.status, SignInStatus::Connected);
    let reconnected = plugin.store().get_account(&acc_id).unwrap().unwrap();
    assert_eq!(
        reconnected.grant.access_token.expose(),
        "sk-ant-oat01-top-secret-access"
    );
    let summary = host.accounts.get(&acc_id).unwrap();
    assert_eq!(summary.state, AccountState::Active);
    assert_eq!(summary.identity, "aria@example.com");
}

#[tokio::test]
async fn concurrent_submit_callback_rejects_second_caller() {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    let oauth = Arc::new(OAuthManager::new(Arc::clone(plugin.store())));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let adapter = Arc::new(MockOAuthAdapter {
        exchange_gate: Some((Arc::clone(&entered), Arc::clone(&release))),
        ..MockOAuthAdapter::new(Vendor::Codex, "aria@example.com")
    });
    let started = oauth
        .start_sign_in(
            start_req(Vendor::Codex, "ChatGPT Race", None),
            adapter.as_ref(),
            1_000,
        )
        .await
        .unwrap();

    let (o1, a1, id1) = (
        Arc::clone(&oauth),
        Arc::clone(&adapter),
        started.attempt_id.clone(),
    );
    let t1 = tokio::spawn(async move {
        o1.submit_callback(
            SubmitCallbackReq {
                attempt_id: id1,
                input: "c1".to_owned(),
            },
            a1.as_ref(),
            1_010,
        )
        .await
    });
    entered.notified().await;

    let second = oauth
        .submit_callback(
            SubmitCallbackReq {
                attempt_id: started.attempt_id,
                input: "c2".to_owned(),
            },
            adapter.as_ref(),
            1_010,
        )
        .await
        .unwrap_err();
    assert_eq!(second, OAuthError::AttemptInactive);
    release.notify_one();
    assert_eq!(t1.await.unwrap().unwrap().status, SignInStatus::Connected);
    assert_eq!(host.accounts.accounts.lock().unwrap().len(), 1);
}

async fn call_oauth<T: serde::de::DeserializeOwned>(
    plugin: &DynaModelPoolPlugin,
    method: &str,
    body: serde_json::Value,
) -> T {
    plugin
        .invoke_service(SERVICE_NAME, method, Payload::json(&body).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn oauth_rpc_cancel() {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    let adapter = Arc::new(MockOAuthAdapter::new(Vendor::Codex, "aria@example.com"));
    plugin
        .register_vendor(adapter as Arc<dyn VendorAdapter>)
        .unwrap();

    let started: StartSignInRes = call_oauth(
        &plugin,
        "oauth_start",
        json!({ "vendor": "codex", "label": "ChatGPT Cancel" }),
    )
    .await;
    let pending: SignInStatusRes = call_oauth(
        &plugin,
        "oauth_status",
        json!({ "attempt_id": started.attempt_id }),
    )
    .await;
    assert_eq!(pending.status, SignInStatus::Pending);

    plugin
        .invoke_service(
            SERVICE_NAME,
            "oauth_cancel",
            Payload::json(&json!({ "attempt_id": started.attempt_id })).unwrap(),
        )
        .await
        .unwrap();
    let cancelled: SignInStatusRes = call_oauth(
        &plugin,
        "oauth_status",
        json!({ "attempt_id": started.attempt_id }),
    )
    .await;
    assert_eq!(cancelled.status, SignInStatus::Cancelled);
}

#[tokio::test]
async fn oauth_reconnect_rpc_clears_cooldown_and_refresh_backoff() {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    let adapter = Arc::new(MockOAuthAdapter::new(Vendor::Codex, "aria@example.com"));
    plugin
        .register_vendor(Arc::clone(&adapter) as Arc<dyn VendorAdapter>)
        .unwrap();

    let started: StartSignInRes = call_oauth(
        &plugin,
        "oauth_start",
        json!({ "vendor": "codex", "label": "ChatGPT 1" }),
    )
    .await;
    let done: SignInStatusRes = call_oauth(
        &plugin,
        "oauth_callback",
        json!({ "attempt_id": started.attempt_id, "input": "c1" }),
    )
    .await;
    let acc_id = done.account_id.unwrap();

    assert!(
        plugin
            .refresh()
            .refresh_account(&acc_id, adapter.as_ref(), RefreshMode::Force, 2_000)
            .await
            .is_err()
    );
    assert!(plugin.refresh().backoff_state(&acc_id).unwrap().is_some());

    let reconn: StartSignInRes = call_oauth(
        &plugin,
        "oauth_start",
        json!({ "vendor": "codex", "reconnect_account_id": acc_id }),
    )
    .await;
    let reconn_done: SignInStatusRes = call_oauth(
        &plugin,
        "oauth_callback",
        json!({ "attempt_id": reconn.attempt_id, "input": "c2" }),
    )
    .await;
    assert_eq!(reconn_done.status, SignInStatus::Connected);
    assert!(plugin.refresh().backoff_state(&acc_id).unwrap().is_none());
    assert_eq!(
        host.accounts.accounts.lock().unwrap()[&acc_id].state,
        AccountState::Active
    );
}

#[tokio::test]
async fn duplicate_reconnect_rejected_while_exchanging() {
    let host = TestHost::new().await;
    let plugin = host.plugin(Vec::new()).await;
    let oauth = Arc::new(OAuthManager::new(Arc::clone(plugin.store())));
    let fast = MockOAuthAdapter::new(Vendor::Codex, "aria@example.com");
    let acc_id = signed_in_account(&oauth, &fast).await;

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gated = Arc::new(MockOAuthAdapter {
        exchange_gate: Some((Arc::clone(&entered), Arc::clone(&release))),
        ..MockOAuthAdapter::new(Vendor::Codex, "aria@example.com")
    });
    let r1 = reconnect(&oauth, gated.as_ref(), &acc_id, 1_100).await;
    let (o1, a1, id1) = (Arc::clone(&oauth), Arc::clone(&gated), r1);
    let t1 = tokio::spawn(async move { submit(&o1, a1.as_ref(), &id1, "c1", 1_110).await });
    entered.notified().await;

    let dup = oauth
        .start_sign_in(
            start_req(Vendor::Codex, "", Some(acc_id.clone())),
            &fast,
            1_115,
        )
        .await
        .unwrap_err();
    assert_eq!(dup, OAuthError::ReconnectUnavailable(acc_id));
    release.notify_one();
    assert_eq!(t1.await.unwrap().unwrap().status, SignInStatus::Connected);
}
