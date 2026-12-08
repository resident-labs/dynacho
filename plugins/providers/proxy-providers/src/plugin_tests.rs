use std::sync::Arc;

use dyna_accounts_contracts::{
    ACCOUNT_DELETE_CREDENTIALS, AUTH_RETRY_COOLDOWN_CODE, AccountState, AuthKind,
    DeleteAccountCredentialsReq, LIST_MODELS, ListModelsRes, MODEL_CAPACITY_COOLDOWN_CODE,
    SIGNIN_CANCEL, SIGNIN_FINISH, SIGNIN_PENDING, SIGNIN_START, SignInFinishRes, SignInPendingRes,
};
use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_contracts::providers::ProviderErrorKind;
use nacho_kernel::{BoxFuture, KernelError, Payload, PluginInstance};
use serde_json::json;

use crate::SERVICE_NAME;
use crate::store::{AccountRecord, SecretString, TokenGrant, Vendor};
use crate::test_support::{TestHost, complete_req, seed_account};
use crate::vendor::codex::classify_codex_vendor_error;
use crate::vendor::{
    ErrorClassification, ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq,
    StartOAuthRes, VendorAdapter, VendorError,
};

mod account_vendor;

struct RefreshingAdapter {
    refresh_result: Result<(), VendorError>,
    retry_error: VendorError,
    seen_access_tokens: std::sync::Mutex<Vec<String>>,
}

impl RefreshingAdapter {
    fn new(refresh_result: Result<(), VendorError>, retry_error: VendorError) -> Self {
        Self {
            refresh_result,
            retry_error,
            seen_access_tokens: std::sync::Mutex::new(Vec::new()),
        }
    }
}

fn unauthorized() -> VendorError {
    VendorError::HttpStatus {
        status: 401,
        code: "authentication_error".to_owned(),
        message: "expired".to_owned(),
        retry_after_secs: None,
    }
}

impl VendorAdapter for RefreshingAdapter {
    fn vendor_id(&self) -> Vendor {
        Vendor::Codex
    }

    fn complete<'a>(
        &'a self,
        account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        let mut seen = self.seen_access_tokens.lock().unwrap();
        seen.push(account.grant.access_token.expose().to_owned());
        let err = if seen.len() == 1 {
            unauthorized()
        } else {
            self.retry_error.clone()
        };
        Box::pin(async move { Err(err) })
    }

    fn refresh<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        let result = self.refresh_result.clone();
        Box::pin(async move {
            result.map(|()| RefreshOutcome {
                grant: TokenGrant {
                    access_token: SecretString::new("access-refreshed"),
                    refresh_token: SecretString::new("refresh-refreshed"),
                    expires_at: 9_000_000_000,
                },
                vendor_meta_json: None,
            })
        })
    }

    fn start_oauth<'a>(
        &'a self,
        _req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("start_oauth")) })
    }

    fn exchange_oauth<'a>(
        &'a self,
        _req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("exchange_oauth")) })
    }
}

async fn complete_after_unauthorized(
    refresh_result: Result<(), VendorError>,
    retry_error: VendorError,
) -> (KernelError, AccountState, Vec<String>) {
    let host = TestHost::new().await;
    let adapter = Arc::new(RefreshingAdapter::new(refresh_result, retry_error));
    let plugin = host
        .plugin(vec![Arc::clone(&adapter) as Arc<dyn VendorAdapter>])
        .await;
    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "a@test").await;
    let mut req = complete_req("openai", "gpt-5.3-codex", "ses-1");
    req.config.account_id = Some("x1".to_owned());
    let err = plugin
        .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
        .await
        .unwrap_err();
    let state = host.accounts.get("x1").unwrap().state;
    let seen = adapter.seen_access_tokens.lock().unwrap().clone();
    (err, state, seen)
}

fn assert_plugin_code(err: KernelError, expected: &str) -> String {
    match err {
        KernelError::Plugin { code, message } => {
            assert_eq!(code, expected);
            message
        }
        other => panic!("expected plugin error, got {other:?}"),
    }
}

#[tokio::test]
async fn complete_maps_model_capacity_to_scoped_cooldown_code_and_quota_to_rate_limit() {
    for (code, status, retry, expected_code, suffix) in [
        (
            "model_at_capacity",
            429,
            Some(25),
            MODEL_CAPACITY_COOLDOWN_CODE,
            "retry_after_secs=25",
        ),
        (
            "turn_rate_limit_exceeded",
            429,
            None,
            MODEL_CAPACITY_COOLDOWN_CODE,
            "retry_after_secs=15",
        ),
        (
            "usage_limit_reached",
            429,
            Some(90),
            ProviderErrorKind::RateLimited.code(),
            "retry_after_secs=90",
        ),
    ] {
        let host = TestHost::new().await;
        let plugin = host
            .plugin(vec![Arc::new(MockAdapter::failing(
                Vendor::Codex,
                VendorError::HttpStatus {
                    status,
                    code: code.to_owned(),
                    message: "busy".to_owned(),
                    retry_after_secs: retry,
                },
            ))])
            .await;
        seed_account(&host, plugin.store(), "x1", Vendor::Codex, "a@test").await;
        let mut req = complete_req("openai", "gpt-5.3-codex", "ses-1");
        req.config.account_id = Some("x1".to_owned());
        let err = plugin
            .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
            .await
            .unwrap_err();
        let message = assert_plugin_code(err, expected_code);
        assert!(message.ends_with(&format!("({suffix})")), "{message}");
    }
}

#[tokio::test]
async fn complete_keeps_provider_rate_limit_details_separate_from_retry_metadata() {
    for (hint, expected) in [(None, ""), (Some(30), " (retry_after_secs=30)")] {
        let host = TestHost::new().await;
        let plugin = host
            .plugin(vec![Arc::new(MockAdapter::failing(
                Vendor::Codex,
                VendorError::HttpStatus {
                    status: 429,
                    code: "rate_limit".to_owned(),
                    message: "quota hit (retry_after_secs=unknown)".to_owned(),
                    retry_after_secs: hint,
                },
            ))])
            .await;
        seed_account(&host, plugin.store(), "x1", Vendor::Codex, "a@test").await;
        let mut req = complete_req("openai", "gpt-5.3-codex", "ses-1");
        req.config.account_id = Some("x1".to_owned());
        let err = plugin
            .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
            .await
            .unwrap_err();
        let message = assert_plugin_code(err, ProviderErrorKind::RateLimited.code());
        assert_eq!(
            message,
            format!("upstream http 429 (rate_limit): quota hit (retry_after_secs: unknown){expected}")
        );
    }
}

#[tokio::test]
async fn refresh_ok_but_retry_unauthorized_or_quarantine_cools_down_and_keeps_account_active() {
    for retry_error in [
        unauthorized(),
        VendorError::InvalidGrant {
            permanent: true,
            message: "revoked".to_owned(),
        },
    ] {
        let (err, state, seen) = complete_after_unauthorized(Ok(()), retry_error).await;
        assert_plugin_code(err, AUTH_RETRY_COOLDOWN_CODE);
        assert_eq!(state, AccountState::Active);
        assert_eq!(seen, ["access-x1-v1", "access-refreshed"]);
    }
}

#[tokio::test]
async fn refresh_invalid_grant_signs_account_out() {
    let (err, state, seen) = complete_after_unauthorized(
        Err(VendorError::InvalidGrant {
            permanent: true,
            message: "refresh token revoked".to_owned(),
        }),
        unauthorized(),
    )
    .await;
    assert_plugin_code(err, ProviderErrorKind::AuthExpired.code());
    assert_eq!(state, AccountState::SignInExpired);
    assert_eq!(seen, ["access-x1-v1"]);
}

#[tokio::test]
async fn refresh_transient_failure_cools_down_and_keeps_account_active() {
    for refresh_err in [
        VendorError::HttpStatus {
            status: 503,
            code: "unavailable".to_owned(),
            message: "try later".to_owned(),
            retry_after_secs: None,
        },
        VendorError::HttpStatus {
            status: 429,
            code: "rate_limit".to_owned(),
            message: "slow down".to_owned(),
            retry_after_secs: Some(5),
        },
        VendorError::HttpStatus {
            status: 400,
            code: "invalid_request".to_owned(),
            message: "bad request".to_owned(),
            retry_after_secs: None,
        },
        VendorError::Network("connection reset".to_owned()),
    ] {
        let (err, state, seen) =
            complete_after_unauthorized(Err(refresh_err), unauthorized()).await;
        assert_plugin_code(err, AUTH_RETRY_COOLDOWN_CODE);
        assert_eq!(state, AccountState::Active);
        assert_eq!(seen, ["access-x1-v1"]);
    }
}

struct NearExpiryAdapter {
    refresh_result: Result<(), VendorError>,
    complete_calls: std::sync::Mutex<Vec<String>>,
    refresh_calls: std::sync::atomic::AtomicUsize,
}

impl VendorAdapter for NearExpiryAdapter {
    fn vendor_id(&self) -> Vendor {
        Vendor::Codex
    }

    fn complete<'a>(
        &'a self,
        account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        self.complete_calls
            .lock()
            .unwrap()
            .push(account.grant.access_token.expose().to_owned());
        Box::pin(async { Err(VendorError::Network("stop".to_owned())) })
    }

    fn refresh<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        self.refresh_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let result = self.refresh_result.clone();
        Box::pin(async move {
            result.map(|()| RefreshOutcome {
                grant: TokenGrant {
                    access_token: SecretString::new("access-refreshed"),
                    refresh_token: SecretString::new("refresh-refreshed"),
                    expires_at: 9_000_000_000,
                },
                vendor_meta_json: None,
            })
        })
    }

    fn start_oauth<'a>(
        &'a self,
        _req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("start_oauth")) })
    }

    fn exchange_oauth<'a>(
        &'a self,
        _req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("exchange_oauth")) })
    }
}

async fn complete_near_expiry(
    refresh_result: Result<(), VendorError>,
    expires_in_secs: i64,
) -> (KernelError, AccountState, Vec<String>, usize) {
    let host = TestHost::new().await;
    let adapter = Arc::new(NearExpiryAdapter {
        refresh_result,
        complete_calls: std::sync::Mutex::new(Vec::new()),
        refresh_calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let plugin = host
        .plugin(vec![Arc::clone(&adapter) as Arc<dyn VendorAdapter>])
        .await;
    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "a@test").await;
    let grant = TokenGrant {
        access_token: SecretString::new("access-x1-v1"),
        refresh_token: SecretString::new("refresh-x1-v1"),
        expires_at: crate::now_unix_secs() + expires_in_secs,
    };
    plugin.store().save_grant("x1", grant).await.unwrap();
    let mut req = complete_req("openai", "gpt-5.3-codex", "ses-1");
    req.config.account_id = Some("x1".to_owned());
    let err = plugin
        .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
        .await
        .unwrap_err();
    let state = host.accounts.get("x1").unwrap().state;
    let seen = adapter.complete_calls.lock().unwrap().clone();
    let refreshes = adapter
        .refresh_calls
        .load(std::sync::atomic::Ordering::SeqCst);
    (err, state, seen, refreshes)
}

#[tokio::test]
async fn near_expiry_refused_refresh_stops_before_completion() {
    for expires_in_secs in [-60, 5] {
        let (err, state, seen, refreshes) = complete_near_expiry(
            Err(VendorError::InvalidGrant {
                permanent: true,
                message: "refresh token revoked".to_owned(),
            }),
            expires_in_secs,
        )
        .await;
        assert_plugin_code(err, ProviderErrorKind::AuthExpired.code());
        assert_eq!(state, AccountState::SignInExpired);
        assert!(seen.is_empty());
        assert_eq!(refreshes, 1);
    }
}

#[tokio::test]
async fn near_expiry_transient_refresh_failure_still_uses_unexpired_token() {
    let (_, state, seen, refreshes) = complete_near_expiry(
        Err(VendorError::Network("connection reset".to_owned())),
        5,
    )
    .await;
    assert_eq!(state, AccountState::Active);
    assert_eq!(seen, ["access-x1-v1"]);
    assert_eq!(refreshes, 1);
}

struct MockAdapter {
    vendor: Vendor,
    fail_with: Option<VendorError>,
}

impl MockAdapter {
    fn ok(vendor: Vendor) -> Self {
        Self {
            vendor,
            fail_with: None,
        }
    }

    fn failing(vendor: Vendor, err: VendorError) -> Self {
        Self {
            vendor,
            fail_with: Some(err),
        }
    }
}

impl VendorAdapter for MockAdapter {
    fn vendor_id(&self) -> Vendor {
        self.vendor
    }

    fn classify_error(&self, err: &VendorError) -> ErrorClassification {
        classify_codex_vendor_error(err)
    }

    fn complete<'a>(
        &'a self,
        account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        let fail = self.fail_with.clone();
        let content = format!("ok:{}", account.id);
        Box::pin(async move {
            if let Some(err) = fail {
                return Err(err);
            }
            Ok(CompleteRes {
                content,
                tool_calls: Vec::new(),
                finish_reason: "stop".to_owned(),
                usage: None,
            })
        })
    }

    fn refresh<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("refresh")) })
    }

    fn start_oauth<'a>(
        &'a self,
        req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>> {
        Box::pin(async move {
            Ok(StartOAuthRes {
                auth_url: format!("https://auth.test/?state={}", req.state),
                pkce_verifier: SecretString::new("ver"),
                state: req.state,
            })
        })
    }

    fn exchange_oauth<'a>(
        &'a self,
        _req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>> {
        Box::pin(async {
            Ok(ExchangeOAuthRes {
                identity: "user@test".to_owned(),
                label: "ChatGPT 1".to_owned(),
                grant: TokenGrant {
                    access_token: SecretString::new("tok-new"),
                    refresh_token: SecretString::new("ref-new"),
                    expires_at: 9_000_000_000,
                },
                vendor_meta_json: "{}".to_owned(),
            })
        })
    }
}

#[tokio::test]
async fn mount_registers_providers_and_complete_uses_single_account() {
    let host = TestHost::new().await;
    let plugin = host.plugin(vec![Arc::new(MockAdapter::ok(Vendor::Codex))]).await;

    let providers = host.accounts.providers.lock().unwrap().clone();
    assert_eq!(providers.len(), 2);
    assert!(!providers.iter().any(|p| p.id == "anthropic"));
    assert!(providers.iter().any(|p| p.id == "openai" && p.auth_kind == AuthKind::SignIn));
    assert!(providers.iter().any(|p| p.id == "opencode-go" && p.auth_kind == AuthKind::ApiKey));

    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "a@test").await;
    seed_account(&host, plugin.store(), "x2", Vendor::Codex, "b@test").await;
    let mut req = complete_req("openai", "gpt-5.3-codex", "ses-1");
    req.config.account_id = Some("x2".to_owned());
    let res: CompleteRes = plugin
        .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(res.content, "ok:x2");
    assert!(host.accounts.outcomes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn complete_maps_rate_limit_and_auth_errors_to_structured_codes() {
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(MockAdapter::failing(
            Vendor::Codex,
            VendorError::HttpStatus {
                status: 429,
                code: "rate_limit".to_owned(),
                message: "quota hit".to_owned(),
                retry_after_secs: Some(90),
            },
        ))])
        .await;
    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "a@test").await;
    let mut req = complete_req("openai", "gpt-5.3-codex", "ses-1");
    req.config.account_id = Some("x1".to_owned());
    let err = plugin
        .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
        .await
        .unwrap_err();
    match err {
        KernelError::Plugin { code, message } => {
            assert_eq!(code, ProviderErrorKind::RateLimited.code());
            assert!(message.contains("retry_after_secs=90"));
        }
        other => panic!("expected plugin error, got {other:?}"),
    }

    let auth_host = TestHost::new().await;
    let auth_plugin = auth_host
        .plugin(vec![Arc::new(MockAdapter::failing(
            Vendor::Codex,
            VendorError::InvalidGrant {
                permanent: false,
                message: "revoked".to_owned(),
            },
        ))])
        .await;
    seed_account(&auth_host, auth_plugin.store(), "x1", Vendor::Codex, "a@test").await;
    let auth_err = auth_plugin
        .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
        .await
        .unwrap_err();
    match auth_err {
        KernelError::Plugin { code, .. } => {
            assert_eq!(code, ProviderErrorKind::AuthExpired.code());
        }
        other => panic!("expected plugin error, got {other:?}"),
    }
    assert!(auth_host.accounts.outcomes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn vendor_callbacks_handle_signin_refresh_and_delete() {
    let host = TestHost::new().await;
    let plugin = host.plugin(vec![Arc::new(MockAdapter::ok(Vendor::Codex))]).await;

    let started: dyna_accounts_contracts::PendingSignIn = plugin
        .invoke_service(
            SERVICE_NAME,
            SIGNIN_START,
            Payload::json(&json!({ "provider_id": "openai" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let pending: SignInPendingRes = plugin
        .invoke_service(SERVICE_NAME, SIGNIN_PENDING, Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(pending.pending.as_ref().map(|p| &p.attempt_id), Some(&started.attempt_id));

    let finished: SignInFinishRes = plugin
        .invoke_service(
            SERVICE_NAME,
            SIGNIN_FINISH,
            Payload::json(&json!({ "attempt_id": started.attempt_id, "input": "code123" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(plugin.store().get_account(&finished.account_id).unwrap().is_some());
    assert_eq!(
        host.accounts.accounts.lock().unwrap()[&finished.account_id].state,
        AccountState::Active
    );

    plugin
        .invoke_service(
            SERVICE_NAME,
            ACCOUNT_DELETE_CREDENTIALS,
            Payload::json(&DeleteAccountCredentialsReq {
                provider_id: Vendor::Codex.provider_id().to_owned(),
                account_id: finished.account_id.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(plugin.store().get_account(&finished.account_id).unwrap().is_none());
}

#[tokio::test]
async fn vendor_callbacks_handle_list_models_and_signin_cancel() {
    let host = TestHost::new().await;
    let plugin = host.plugin(vec![Arc::new(MockAdapter::ok(Vendor::Codex))]).await;

    let models: ListModelsRes = plugin
        .invoke_service(
            SERVICE_NAME,
            LIST_MODELS,
            Payload::json(&json!({ "provider_id": "openai" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(models.models.is_empty());

    let started: dyna_accounts_contracts::PendingSignIn = plugin
        .invoke_service(
            SERVICE_NAME,
            SIGNIN_START,
            Payload::json(&json!({ "provider_id": "openai" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    plugin
        .invoke_service(
            SERVICE_NAME,
            SIGNIN_CANCEL,
            Payload::json(&json!({ "attempt_id": started.attempt_id })).unwrap(),
        )
        .await
        .unwrap();
}

#[test]
fn vendor_icons_are_inline_current_color_svgs() {
    for vendor in [crate::store::Vendor::Codex, crate::store::Vendor::OpenCodeGo] {
        let icon = crate::signin::vendor_icon(vendor);
        assert!(icon.starts_with("<svg "), "{vendor:?}: {icon}");
        assert!(icon.ends_with("</svg>"), "{vendor:?}: {icon}");
        assert!(
            icon.contains(r#"viewBox="0 0 24 24""#),
            "{vendor:?}: {icon}"
        );
        assert!(icon.contains("currentColor"), "{vendor:?}: {icon}");
    }
}
