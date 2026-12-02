use std::sync::Arc;

use dyna_accounts_contracts::{
    ACCOUNT_DELETE_CREDENTIALS, AccountState, AuthKind, LIST_MODELS, ListModelsRes,
    REFRESH_USAGE, RefreshUsageRes, SIGNIN_CANCEL, SIGNIN_FINISH, SIGNIN_PENDING, SIGNIN_START,
    SignInFinishRes, SignInPendingRes,
};
use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_kernel::{BoxFuture, Payload, PluginInstance};
use serde_json::json;

use crate::SERVICE_NAME;
use crate::store::{AccountRecord, SecretString, TokenGrant, Vendor};
use crate::test_support::{TestHost, complete_req, seed_account};
use crate::vendor::{
    ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq, StartOAuthRes,
    VendorAdapter, VendorError,
};

struct MockAdapter {
    vendor: Vendor,
}

impl VendorAdapter for MockAdapter {
    fn vendor_id(&self) -> Vendor {
        self.vendor
    }

    fn complete<'a>(
        &'a self,
        account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        let content = format!("ok:{}", account.id);
        Box::pin(async move {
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

    fn fetch_usage<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<dyna_accounts_contracts::QuotaReading, VendorError>> {
        Box::pin(async {
            Ok(dyna_accounts_contracts::QuotaReading {
                observed_at: 1_700_000_000,
                windows: Vec::new(),
                balance: dyna_accounts_contracts::BalanceState::Subscription,
            })
        })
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
async fn mount_registers_providers_and_complete_routes_via_dyna_accounts() {
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(MockAdapter {
            vendor: Vendor::Codex,
        })])
        .await;

    let providers = host.accounts.providers.lock().unwrap().clone();
    assert_eq!(providers.len(), 2);
    assert!(!providers.iter().any(|p| p.id == "anthropic"));
    assert!(providers.iter().any(|p| p.id == "openai" && p.auth_kind == AuthKind::SignIn));
    assert!(providers.iter().any(|p| p.id == "opencode-go" && p.auth_kind == AuthKind::ApiKey));

    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "a@test").await;
    let req = complete_req("openai", "gpt-5.3-codex", "ses-1");
    let res: CompleteRes = plugin
        .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(res.content, "ok:x1");
    assert_eq!(host.accounts.outcomes.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn vendor_callbacks_handle_signin_refresh_and_delete() {
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(MockAdapter {
            vendor: Vendor::Codex,
        })])
        .await;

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

    let usage: RefreshUsageRes = plugin
        .invoke_service(
            SERVICE_NAME,
            REFRESH_USAGE,
            Payload::json(&json!({ "account_ids": [&finished.account_id] })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(usage.readings.len(), 1);

    plugin
        .invoke_service(
            SERVICE_NAME,
            ACCOUNT_DELETE_CREDENTIALS,
            Payload::json(&json!({ "account_id": &finished.account_id })).unwrap(),
        )
        .await
        .unwrap();
    assert!(plugin.store().get_account(&finished.account_id).unwrap().is_none());
}

#[tokio::test]
async fn vendor_callbacks_handle_list_models_and_signin_cancel() {
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(MockAdapter {
            vendor: Vendor::Codex,
        })])
        .await;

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
