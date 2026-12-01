use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use dyna_accounts_contracts::{LIST_MODELS, ListModelsRes, ModelOption};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::json;

use crate::SERVICE_NAME;
use crate::http_client::{
    HttpClientError, HttpMethod, HttpRequest, HttpResponse, HttpTransport, RedirectMode,
};
use crate::store::{AccountRecord, AccountState, SecretString, TokenGrant, Vendor};
use crate::test_support::{TestHost, seed_account};
use crate::vendor::VendorAdapter;
use crate::vendor::claude::{CLAUDE_USAGE_BETA, ClaudeAdapter};
use crate::vendor::codex::{
    CODEX_ORIGINATOR, CODEX_USER_AGENT, CodexAdapter, CodexHttpMethod, CodexHttpRequest,
    CodexHttpResponse, CodexTransport,
};
use crate::vendor::models::{claude_static_models, codex_static_models, derive_model_label};
use crate::vendor::opencode_go::OPENCODE_GO_SERVICE;

struct FakeHttpTransport {
    requests: Mutex<Vec<HttpRequest>>,
    responses: Mutex<VecDeque<Result<HttpResponse, HttpClientError>>>,
}

impl FakeHttpTransport {
    fn new(responses: Vec<HttpResponse>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into_iter().map(Ok).collect()),
        })
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpTransport for FakeHttpTransport {
    fn send<'a>(
        &'a self,
        req: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpClientError>> {
        self.requests.lock().unwrap().push(req);
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(HttpClientError::Transport("empty queue".to_owned())));
        Box::pin(async move { next })
    }
}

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

fn http_ok(body: serde_json::Value) -> HttpResponse {
    HttpResponse {
        status: 200,
        headers: Vec::new(),
        body: serde_json::to_vec(&body).unwrap(),
    }
}

fn http_status(status: u16) -> HttpResponse {
    HttpResponse {
        status,
        headers: Vec::new(),
        body: Vec::new(),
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
async fn claude_list_models_fetches_v1_models_with_oauth_headers() {
    let transport = FakeHttpTransport::new(vec![http_ok(json!({
        "data": [
            { "id": "claude-opus-4-6", "display_name": "Claude Opus 4.6" },
            { "id": "claude-sonnet-4-6" },
            { "id": "   ", "display_name": "Ignored" }
        ]
    }))]);
    let adapter = ClaudeAdapter::with_transport(Arc::clone(&transport) as Arc<dyn HttpTransport>);
    let acct = account(Vendor::Claude, "oauth-tok-1", "{}");

    let models = adapter.list_models(&acct).await.unwrap();
    assert_eq!(
        models,
        vec![
            ModelOption {
                id: "claude-opus-4-6".to_owned(),
                label: Some("Claude Opus 4.6".to_owned()),
            },
            ModelOption {
                id: "claude-sonnet-4-6".to_owned(),
                label: None,
            },
        ]
    );

    let reqs = transport.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, HttpMethod::Get);
    assert_eq!(reqs[0].url, "https://api.anthropic.com/v1/models");
    assert_eq!(reqs[0].redirect, RedirectMode::None);
    assert_eq!(
        reqs[0].headers.get_ci("authorization"),
        Some("Bearer oauth-tok-1")
    );
    assert_eq!(
        reqs[0].headers.get_ci("anthropic-beta"),
        Some(CLAUDE_USAGE_BETA)
    );
    assert_eq!(
        reqs[0].headers.get_ci("anthropic-version"),
        Some("2023-06-01")
    );
    assert!(
        reqs[0]
            .headers
            .get_ci("user-agent")
            .unwrap()
            .starts_with("claude-cli/")
    );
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
    let claude_http = FakeHttpTransport::new(vec![
        http_status(401),
        http_ok(json!({ "data": [] })),
        http_ok(json!({ "data": [{ "id": "claude-live", "display_name": "Claude Live" }] })),
    ]);
    let codex_http = FakeCodexTransport::new(vec![codex_resp(404, json!({}))]);
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![
            Arc::new(ClaudeAdapter::with_transport(claude_http)),
            Arc::new(CodexAdapter::new(codex_http)),
        ])
        .await;

    assert_eq!(
        invoke_list_models(&plugin, "anthropic").await.models,
        claude_static_models()
    );
    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        codex_static_models()
    );

    seed_account(&host, plugin.store(), "c1", Vendor::Claude, "c@test").await;
    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "x@test").await;

    assert_eq!(
        invoke_list_models(&plugin, "anthropic").await.models,
        claude_static_models()
    );
    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        codex_static_models()
    );
    assert_eq!(
        invoke_list_models(&plugin, "anthropic").await.models,
        claude_static_models()
    );
    assert_eq!(
        invoke_list_models(&plugin, "anthropic").await.models,
        vec![ModelOption {
            id: "claude-live".to_owned(),
            label: Some("Claude Live".to_owned()),
        }]
    );
}

#[tokio::test]
async fn handle_list_models_refreshes_expired_token_before_calling_vendor() {
    let claude_http = FakeHttpTransport::new(vec![
        http_ok(json!({
            "access_token": "fresh-oauth-tok",
            "refresh_token": "fresh-refresh-tok",
            "expires_in": 3600
        })),
        http_ok(json!({ "account": { "uuid": "u1", "email_address": "c@test" } })),
        http_ok(json!({
            "data": [{ "id": "claude-opus-4-6", "display_name": "Claude Opus 4.6" }]
        })),
    ]);
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(ClaudeAdapter::with_transport(
            Arc::clone(&claude_http) as Arc<dyn HttpTransport>,
        ))])
        .await;
    seed_account(&host, plugin.store(), "c-exp", Vendor::Claude, "c@test").await;
    plugin
        .store()
        .save_grant(
            "c-exp",
            TokenGrant {
                access_token: SecretString::new("stale-tok"),
                refresh_token: SecretString::new("refresh-v1"),
                expires_at: 1,
            },
        )
        .await
        .unwrap();

    let res = invoke_list_models(&plugin, "anthropic").await;
    assert_eq!(res.models.len(), 1);
    assert_eq!(res.models[0].id, "claude-opus-4-6");
    let models_req = claude_http.requests().pop().unwrap();
    assert_eq!(models_req.url, "https://api.anthropic.com/v1/models");
    assert_eq!(
        models_req.headers.get_ci("authorization"),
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
