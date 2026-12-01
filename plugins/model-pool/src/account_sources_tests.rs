use std::sync::Arc;

use dyna_accounts_contracts::{
    ACCOUNT_CLEAR_LIMIT, ACCOUNT_REMOVE, ACCOUNT_SET_PREFERRED, ACCOUNT_SET_SERVES,
    ACCOUNTS_SNAPSHOT, AccountAction, AccountProvider, AccountState as ContractState,
    AccountsSnapshot, LIST_ACCOUNT_PROVIDERS, LIST_MODELS, ListAccountProvidersRes, ListModelsRes,
    PendingSignIn, ProviderCapability, REGISTER_ACCOUNT_SOURCE, SIGNIN_CANCEL, SIGNIN_FINISH,
    SIGNIN_START, SignInFinishRes, SignInStep, UNREGISTER_ACCOUNT_SOURCE,
};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::http_client::{HttpClientError, HttpRequest, HttpResponse, HttpTransport};
use crate::quota::{BalanceState, QuotaReading, QuotaWindow, now_unix_secs};
use crate::store::{AccountState, QuarantineRequest, SecretString, Vendor};
use crate::test_support::{TestHost, stage_and_activate};
use crate::vendor::opencode_go::{OPENCODE_GO_SERVICE, OpenCodeGoAdapter};
use crate::vendor::{StubVendorAdapter, VendorAdapter};
use crate::{DynaModelPoolPlugin, SERVICE_NAME};

const USAGE_BODY: &str =
    r#"{"usage":{"rolling":{"status":"ok","percent":18,"resetsAt":"2099-10-06T14:00:00Z"}}}"#;
pub(crate) const GOOD_KEY: &str = "sk-opencode-go-test-key-98765432";

struct FakeExternalSource {
    service: String,
    result: Result<AccountsSnapshot, String>,
}

impl PluginInstance for FakeExternalSource {
    fn describe(&self) -> Manifest {
        Manifest {
            id: format!("test.{}", self.service),
            version: "0.1.0".to_owned(),
            provides: vec![self.service.clone()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(&self.service)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service != self.service || method != ACCOUNTS_SNAPSHOT {
                return Err(KernelError::plugin("unknown_method", method));
            }
            match &self.result {
                Ok(snapshot) => Payload::json(snapshot),
                Err(msg) => Err(KernelError::plugin("boom", msg.clone())),
            }
        })
    }
}

struct FakeOpenCodeProvider {
    models: Vec<String>,
}

impl PluginInstance for FakeOpenCodeProvider {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.provider.opencode-go".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![OPENCODE_GO_SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(OPENCODE_GO_SERVICE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service != OPENCODE_GO_SERVICE || method != "list_models" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            Payload::json(&json!({ "models": self.models }))
        })
    }
}

struct UsageTransport {
    status: u16,
}

impl HttpTransport for UsageTransport {
    fn send<'a>(
        &'a self,
        _req: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpClientError>> {
        Box::pin(async move {
            Ok(HttpResponse {
                status: self.status,
                headers: Vec::new(),
                body: USAGE_BODY.as_bytes().to_vec(),
            })
        })
    }
}

async fn call(
    plugin: &DynaModelPoolPlugin,
    method: &str,
    body: Value,
) -> Result<Payload, KernelError> {
    let payload = if body.is_null() {
        Payload::empty()
    } else {
        Payload::json(&body).unwrap()
    };
    plugin.invoke_service(SERVICE_NAME, method, payload).await
}

async fn call_json<T: serde::de::DeserializeOwned>(
    plugin: &DynaModelPoolPlugin,
    method: &str,
    body: Value,
) -> T {
    call(plugin, method, body)
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

fn plugin_err_code(err: KernelError) -> String {
    let KernelError::Plugin { code, .. } = err else {
        panic!("expected plugin error, got {err:?}");
    };
    code
}

pub(crate) async fn pool_with_opencode_usage(status: u16) -> (TestHost, Arc<DynaModelPoolPlugin>) {
    let host = TestHost::new().await;
    let adapter = OpenCodeGoAdapter::new(
        Arc::new(UsageTransport { status }) as Arc<dyn HttpTransport>,
        "https://opencode.test",
    )
    .with_context(host.capture_context());
    let plugin = host
        .plugin(vec![
            Arc::new(StubVendorAdapter::new(Vendor::Claude)) as Arc<dyn VendorAdapter>,
            Arc::new(StubVendorAdapter::new(Vendor::Codex)) as Arc<dyn VendorAdapter>,
            Arc::new(adapter) as Arc<dyn VendorAdapter>,
        ])
        .await;
    (host, plugin)
}

#[tokio::test]
async fn register_and_unregister_account_sources() {
    let (_host, plugin) = pool_with_opencode_usage(200).await;
    for bad in ["", "   ", SERVICE_NAME] {
        let err = call(&plugin, REGISTER_ACCOUNT_SOURCE, json!({ "service": bad }))
            .await
            .unwrap_err();
        assert_eq!(plugin_err_code(err), "invalid_source");
    }
    for _ in 0..2 {
        call(
            &plugin,
            REGISTER_ACCOUNT_SOURCE,
            json!({ "service": "  service.dyna_agent_cli  " }),
        )
        .await
        .unwrap();
    }
    let providers: ListAccountProvidersRes = call(&plugin, LIST_ACCOUNT_PROVIDERS, Value::Null)
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(providers.providers.len(), 3);
    call(
        &plugin,
        UNREGISTER_ACCOUNT_SOURCE,
        json!({ "service": "service.dyna_agent_cli" }),
    )
    .await
    .unwrap();
    call(
        &plugin,
        UNREGISTER_ACCOUNT_SOURCE,
        json!({ "service": "service.dyna_agent_cli" }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn list_account_providers_combines_pool_and_external_sources_and_skips_errors() {
    let (host, plugin) = pool_with_opencode_usage(200).await;
    let cli_provider = AccountProvider {
        id: "antigravity".to_owned(),
        name: "Antigravity".to_owned(),
        icon: "terminal".to_owned(),
        service: "service.dyna_agent_cli".to_owned(),
        runtime_id: Some("agent-cli".to_owned()),
        auth_kind: dyna_accounts_contracts::AuthKind::SignIn,
        capabilities: vec![ProviderCapability::Serves],
    };
    host.kernel
        .register_plugin(
            Arc::new(FakeExternalSource {
                service: "service.dyna_agent_cli".to_owned(),
                result: Ok(AccountsSnapshot {
                    providers: vec![cli_provider.clone()],
                    ..AccountsSnapshot::default()
                }),
            }),
            Payload::empty(),
        )
        .await
        .unwrap();
    host.kernel
        .register_plugin(
            Arc::new(FakeExternalSource {
                service: "service.broken_source".to_owned(),
                result: Err("down".to_owned()),
            }),
            Payload::empty(),
        )
        .await
        .unwrap();
    for service in ["service.dyna_agent_cli", "service.broken_source"] {
        call(
            &plugin,
            REGISTER_ACCOUNT_SOURCE,
            json!({ "service": service }),
        )
        .await
        .unwrap();
    }
    let res: ListAccountProvidersRes = call(&plugin, LIST_ACCOUNT_PROVIDERS, Value::Null)
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let ids: Vec<&str> = res.providers.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["anthropic", "openai", "opencode-go", "antigravity"]
    );
    assert_eq!(res.providers[3], cli_provider);
}

async fn seed_snapshot_accounts(plugin: &DynaModelPoolPlugin) {
    stage_and_activate(
        plugin.store(),
        "acc-a",
        Vendor::Claude,
        "a@ex.com",
        9_000_000_000,
    )
    .await;
    stage_and_activate(
        plugin.store(),
        "acc-b",
        Vendor::Codex,
        "b@ex.com",
        9_000_000_000,
    )
    .await;
    plugin
        .store()
        .set_preference(Vendor::Claude, "acc-a")
        .await
        .unwrap();
    plugin
        .store()
        .quarantine_account(QuarantineRequest {
            id: "acc-b".to_owned(),
            failed_access_token: SecretString::new("access-acc-b-v1"),
            state: AccountState::Quarantined,
            reason: "401".to_owned(),
            now: now_unix_secs(),
        })
        .await
        .unwrap();
    let now = now_unix_secs();
    plugin
        .quota()
        .publish_reading(
            "acc-a",
            QuotaReading {
                observed_at: now,
                windows: vec![QuotaWindow {
                    model: None,
                    window_secs: 604_800,
                    used_percent: 33.0,
                    reset_at: Some(now + 302_400),
                }],
                balance: BalanceState::Subscription,
            },
        )
        .unwrap();
}

#[tokio::test]
async fn accounts_snapshot_maps_providers_states_preferences_actions_and_usage() {
    let (_host, plugin) = pool_with_opencode_usage(200).await;
    seed_snapshot_accounts(&plugin).await;
    let snap: AccountsSnapshot = call(&plugin, ACCOUNTS_SNAPSHOT, Value::Null)
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(snap.providers.len(), 3);
    assert_eq!(snap.accounts.len(), 2);
    let a = snap.accounts.iter().find(|acc| acc.id == "acc-a").unwrap();
    assert_eq!(a.provider_id, "anthropic");
    assert_eq!(a.state, ContractState::Active);
    assert_eq!(a.state_detail, None);
    assert_eq!(a.preferred, Some(true));
    assert_eq!(a.actions, vec![AccountAction::Remove]);
    assert_eq!(a.usage.as_ref().unwrap().len(), 1);
    assert_eq!(a.usage.as_ref().unwrap()[0].used_percent, 33.0);
    let b = snap.accounts.iter().find(|acc| acc.id == "acc-b").unwrap();
    assert_eq!(b.provider_id, "openai");
    assert_eq!(b.state, ContractState::Quarantined);
    assert!(b.state_detail.as_deref().unwrap().contains("ChatGPT"));
    assert_eq!(b.preferred, Some(false));
    assert_eq!(
        b.actions,
        vec![AccountAction::Remove, AccountAction::Reconnect]
    );
}

#[tokio::test]
async fn opencode_go_signin_start_cancel_and_finish() {
    let (_host, plugin) = pool_with_opencode_usage(200).await;
    let started: PendingSignIn = call_json(
        &plugin,
        SIGNIN_START,
        json!({ "provider_id": "opencode-go" }),
    )
    .await;
    assert_eq!(started.provider_id, "opencode-go");
    assert!(matches!(started.step, SignInStep::ApiKey { .. }));

    let snap: AccountsSnapshot = call_json(&plugin, ACCOUNTS_SNAPSHOT, Value::Null).await;
    assert_eq!(snap.pending_signin, Some(started.clone()));

    call(
        &plugin,
        SIGNIN_CANCEL,
        json!({ "attempt_id": started.attempt_id }),
    )
    .await
    .unwrap();
    let after_cancel: AccountsSnapshot = call_json(&plugin, ACCOUNTS_SNAPSHOT, Value::Null).await;
    assert!(after_cancel.pending_signin.is_none());

    let started2: PendingSignIn = call_json(
        &plugin,
        SIGNIN_START,
        json!({ "provider_id": "opencode-go" }),
    )
    .await;
    let finished: SignInFinishRes = call_json(
        &plugin,
        SIGNIN_FINISH,
        json!({
            "attempt_id": started2.attempt_id,
            "input": GOOD_KEY,
            "label": "Work Go",
        }),
    )
    .await;
    let accounts = plugin
        .store()
        .list_accounts(Some(Vendor::OpenCodeGo))
        .unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].id, finished.account_id);
}

#[tokio::test]
async fn account_set_preferred_and_remove() {
    let (_host, plugin) = pool_with_opencode_usage(200).await;
    stage_and_activate(
        plugin.store(),
        "acc-go",
        Vendor::OpenCodeGo,
        "deadbeef01234567",
        i64::MAX,
    )
    .await;
    call(
        &plugin,
        ACCOUNT_SET_PREFERRED,
        json!({ "account_id": "acc-go", "preferred": true }),
    )
    .await
    .unwrap();
    assert_eq!(
        plugin.store().get_preference(Vendor::OpenCodeGo).unwrap(),
        Some("acc-go".to_owned())
    );
    call(
        &plugin,
        ACCOUNT_SET_PREFERRED,
        json!({ "account_id": "acc-go", "preferred": false }),
    )
    .await
    .unwrap();
    assert_eq!(
        plugin.store().get_preference(Vendor::OpenCodeGo).unwrap(),
        None
    );
    call(&plugin, ACCOUNT_REMOVE, json!({ "account_id": "acc-go" }))
        .await
        .unwrap();
    assert!(plugin.store().list_accounts(None).unwrap().is_empty());
}

#[tokio::test]
async fn list_models_and_unsupported_methods() {
    let (host, plugin) = pool_with_opencode_usage(200).await;
    let empty: ListModelsRes = call(
        &plugin,
        LIST_MODELS,
        json!({ "provider_id": "opencode-go" }),
    )
    .await
    .unwrap()
    .parse_json()
    .unwrap();
    assert!(empty.models.is_empty());

    host.kernel
        .register_plugin(
            Arc::new(FakeOpenCodeProvider {
                models: vec!["glm-5.3".to_owned(), "qwen4-max".to_owned()],
            }),
            Payload::empty(),
        )
        .await
        .unwrap();
    let listed: ListModelsRes = call(
        &plugin,
        LIST_MODELS,
        json!({ "provider_id": "opencode-go" }),
    )
    .await
    .unwrap()
    .parse_json()
    .unwrap();
    let ids: Vec<&str> = listed.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["glm-5.3", "qwen4-max"]);

    let claude: ListModelsRes = call(&plugin, LIST_MODELS, json!({ "provider_id": "anthropic" }))
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(claude.models.is_empty());

    let unknown = call(&plugin, LIST_MODELS, json!({ "provider_id": "nope" }))
        .await
        .unwrap_err();
    assert_eq!(plugin_err_code(unknown), "unknown_provider");

    for unsupported in [ACCOUNT_SET_SERVES, ACCOUNT_CLEAR_LIMIT] {
        let err = call(&plugin, unsupported, json!({ "account_id": "a" }))
            .await
            .unwrap_err();
        assert_eq!(plugin_err_code(err), "unknown_method");
    }
}
