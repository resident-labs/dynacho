use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use dyna_accounts_contracts::{LIST_MODELS, ListModelsRes, ModelOption};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::json;

use crate::SERVICE_NAME;
use crate::store::{AccountRecord, AccountState, SecretString, TokenGrant, Vendor};
use crate::test_support::{TestHost, seed_account};
use crate::vendor::VendorAdapter;
use crate::vendor::codex::{
    CODEX_ORIGINATOR, CODEX_USER_AGENT, CodexAdapter, CodexHttpMethod, CodexHttpRequest,
    CodexHttpResponse, CodexTransport,
};
use crate::vendor::models::{codex_static_models, derive_model_label};
use crate::vendor::opencode_go::OPENCODE_GO_SERVICE;

struct FakeCodexTransport {
    requests: Mutex<Vec<CodexHttpRequest>>,
    responses: Mutex<VecDeque<CodexHttpResponse>>,
}

impl FakeCodexTransport {
    fn new(responses: Vec<CodexHttpResponse>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into_iter().collect()),
        })
    }

    fn requests(&self) -> Vec<CodexHttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl CodexTransport for FakeCodexTransport {
    fn execute<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpResponse, crate::vendor::VendorError>> {
        self.requests.lock().unwrap().push(req);
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| crate::vendor::VendorError::Network("empty codex queue".to_owned()));
        Box::pin(async move { next })
    }
}

struct FakeOpenCodeGoService {
    models: Vec<String>,
}

impl PluginInstance for FakeOpenCodeGoService {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.opencode_go".to_owned(),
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
        _service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let models = self.models.clone();
        Box::pin(async move {
            if method == "list_models" {
                Payload::json(&json!({ "models": models }))
            } else {
                Err(KernelError::plugin("unknown_method", method))
            }
        })
    }
}

fn codex_resp(status: u16, body: serde_json::Value) -> CodexHttpResponse {
    CodexHttpResponse {
        status,
        headers: Vec::new(),
        body: serde_json::to_vec(&body).unwrap(),
    }
}

fn account(vendor: Vendor, token: &str, meta_json: &str) -> AccountRecord {
    AccountRecord {
        id: "acc-1".to_owned(),
        vendor,
        label: "test".to_owned(),
        identity: "test@example.com".to_owned(),
        created_at: 1,
        state: AccountState::Active,
        grant: TokenGrant {
            access_token: SecretString::new(token),
            refresh_token: SecretString::new("refresh-tok"),
            expires_at: 9_000_000_000,
        },
        vendor_meta_json: meta_json.to_owned(),
        quarantine_reason: None,
        updated_at: 1,
    }
}

async fn invoke_list_models(
    plugin: &crate::DynaModelPoolPlugin,
    provider_id: &str,
) -> ListModelsRes {
    plugin
        .invoke_service(
            SERVICE_NAME,
            LIST_MODELS,
            Payload::json(&json!({ "provider_id": provider_id })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn codex_list_models_parses_models_and_data_envelopes() {
    let transport = FakeCodexTransport::new(vec![
        codex_resp(
            200,
            json!({ "models": [{ "slug": "gpt-5.3-codex", "display_name": "GPT-5.3 Codex" }] }),
        ),
        codex_resp(
            200,
            json!({ "data": [{ "id": "gpt-5.2-codex", "display_name": "GPT-5.2 Codex" }] }),
        ),
    ]);
    let adapter = CodexAdapter::new(Arc::clone(&transport) as Arc<dyn CodexTransport>);
    let acct = account(
        Vendor::Codex,
        "codex-tok-1",
        r#"{"chatgpt_account_id":"acct-42"}"#,
    );

    let first = adapter.list_models(&acct).await.unwrap();
    let second = adapter.list_models(&acct).await.unwrap();

    assert_eq!(
        first,
        vec![ModelOption {
            id: "gpt-5.3-codex".to_owned(),
            label: Some("GPT-5.3 Codex".to_owned()),
        }]
    );
    assert_eq!(
        second,
        vec![ModelOption {
            id: "gpt-5.2-codex".to_owned(),
            label: Some("GPT-5.2 Codex".to_owned()),
        }]
    );

    let reqs = transport.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, CodexHttpMethod::Get);
    assert_eq!(
        reqs[0].url,
        "https://chatgpt.com/backend-api/codex/models?client_version=0.104.0"
    );
    assert!(!reqs[0].allow_redirects);
    assert_eq!(reqs[0].header("authorization"), Some("Bearer codex-tok-1"));
    assert_eq!(reqs[0].header("chatgpt-account-id"), Some("acct-42"));
    assert_eq!(reqs[0].header("originator"), Some(CODEX_ORIGINATOR));
    assert_eq!(reqs[0].header("user-agent"), Some(CODEX_USER_AGENT));
}

#[tokio::test]
async fn handle_list_models_falls_back_on_no_account_401_404_and_empty() {
    let codex_http = FakeCodexTransport::new(vec![
        codex_resp(401, json!({})),
        codex_resp(404, json!({})),
        codex_resp(200, json!({ "models": [] })),
        codex_resp(
            200,
            json!({ "models": [{ "slug": "gpt-live", "display_name": "GPT Live" }] }),
        ),
    ]);
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(CodexAdapter::new(codex_http))])
        .await;

    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        codex_static_models()
    );

    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "x@test").await;

    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        codex_static_models()
    );
    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        codex_static_models()
    );
    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        codex_static_models()
    );
    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        vec![ModelOption {
            id: "gpt-live".to_owned(),
            label: Some("GPT Live".to_owned()),
        }]
    );
}

#[tokio::test]
async fn handle_list_models_refreshes_expired_token_before_calling_vendor() {
    let codex_http = FakeCodexTransport::new(vec![
        codex_resp(
            200,
            json!({
                "access_token": "fresh-oauth-tok",
                "refresh_token": "fresh-refresh-tok",
                "expires_in": 3600
            }),
        ),
        codex_resp(
            200,
            json!({
                "models": [{ "slug": "gpt-5.3-codex", "display_name": "GPT-5.3 Codex" }]
            }),
        ),
    ]);
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(CodexAdapter::new(
            Arc::clone(&codex_http) as Arc<dyn CodexTransport>,
        ))])
        .await;
    seed_account(&host, plugin.store(), "x-exp", Vendor::Codex, "x@test").await;
    plugin
        .store()
        .save_grant(
            "x-exp",
            TokenGrant {
                access_token: SecretString::new("stale-tok"),
                refresh_token: SecretString::new("refresh-v1"),
                expires_at: 1,
            },
        )
        .await
        .unwrap();

    let res = invoke_list_models(&plugin, "openai").await;
    assert_eq!(res.models.len(), 1);
    assert_eq!(res.models[0].id, "gpt-5.3-codex");
    let models_req = codex_http.requests().pop().unwrap();
    assert_eq!(
        models_req.url,
        "https://chatgpt.com/backend-api/codex/models?client_version=0.104.0"
    );
    assert_eq!(
        models_req.header("authorization"),
        Some("Bearer fresh-oauth-tok")
    );
}

#[tokio::test]
async fn opencode_go_derives_clean_display_labels() {
    assert_eq!(derive_model_label("glm-5").as_deref(), Some("GLM 5"));
    assert_eq!(
        derive_model_label("kimi-k2.5").as_deref(),
        Some("Kimi K2.5")
    );
    assert_eq!(
        derive_model_label("minimax-m2.5").as_deref(),
        Some("MiniMax M2.5")
    );
    assert_eq!(derive_model_label("gpt-5.2").as_deref(), Some("GPT 5.2"));
    assert_eq!(
        derive_model_label("deepseek_r1").as_deref(),
        Some("DeepSeek R1")
    );
    assert_eq!(
        derive_model_label("custom-model_v2").as_deref(),
        Some("Custom Model V2")
    );
    assert_eq!(derive_model_label("  ---  "), None);

    let host = TestHost::new().await;
    host.kernel
        .register_plugin(
            Arc::new(FakeOpenCodeGoService {
                models: vec!["glm-5".to_owned(), "kimi-k2.5".to_owned()],
            }),
            Payload::empty(),
        )
        .await
        .unwrap();
    let plugin = host.plugin(Vec::new()).await;

    let res = invoke_list_models(&plugin, "opencode-go").await;
    assert_eq!(
        res.models,
        vec![
            ModelOption {
                id: "glm-5".to_owned(),
                label: Some("GLM 5".to_owned()),
            },
            ModelOption {
                id: "kimi-k2.5".to_owned(),
                label: Some("Kimi K2.5".to_owned()),
            },
        ]
    );
}
