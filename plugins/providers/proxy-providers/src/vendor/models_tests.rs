use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use dyna_accounts_contracts::{LIST_MODELS, ListModelsRes, ModelOption};
use nacho_kernel::{BoxFuture, Payload, PluginInstance};
use serde_json::json;

use crate::SERVICE_NAME;
use crate::store::{AccountRecord, AccountState, SecretString, TokenGrant, Vendor};
use crate::test_support::{TestHost, seed_account};
use crate::vendor::{VendorAdapter, VendorError};
use crate::vendor::codex::{
    CODEX_ORIGINATOR, CODEX_USER_AGENT, CodexAdapter, CodexHttpMethod, CodexHttpRequest,
    CodexHttpResponse, CodexHttpStreamResponse, CodexTransport,
};
use crate::vendor::models::{codex_static_models, derive_model_label};
use crate::vendor::opencode_go::OpenCodeGoAdapter;
use crate::vendor::opencode_go_tests::{FakeHttp, ROOT};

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
            json!({ "models": [
                {
                    "slug": "gpt-6.2-astra",
                    "display_name": "GPT-6.2 Astra",
                    "visibility": "list",
                    "minimal_client_version": "0.166.0"
                },
                { "slug": "gpt-6.2-sol", "display_name": "GPT-6.2 Sol" }
            ] }),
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
        vec![
            ModelOption {
                id: "gpt-6.2-astra".to_owned(),
                label: Some("GPT-6.2 Astra".to_owned()),
            },
            ModelOption {
                id: "gpt-6.2-sol".to_owned(),
                label: Some("GPT-6.2 Sol".to_owned()),
            },
        ]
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
        "https://chatgpt.com/backend-api/codex/models?client_version=0.174.0"
    );
    assert!(!reqs[0].allow_redirects);
    assert_eq!(reqs[0].header("authorization"), Some("Bearer codex-tok-1"));
    assert_eq!(reqs[0].header("chatgpt-account-id"), Some("acct-42"));
    assert_eq!(reqs[0].header("originator"), Some(CODEX_ORIGINATOR));
    assert_eq!(reqs[0].header("user-agent"), Some(CODEX_USER_AGENT));
}

#[test]
fn codex_catalog_accepts_null_for_the_unused_envelope_field() {
    let expected = [ModelOption {
        id: "gpt-live".to_owned(),
        label: None,
    }];
    for body in [
        br#"{"models":null,"data":[{"id":"gpt-live"}]}"#.as_slice(),
        br#"{"models":[{"slug":"gpt-live"}],"data":null}"#,
    ] {
        assert_eq!(
            crate::vendor::models::parse_codex_models(body).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn handle_list_models_keeps_the_live_catalog_when_one_field_is_not_an_array() {
    let transport = FakeCodexTransport::new(vec![
        codex_resp(
            200,
            json!({"models": [{"slug": "from-models"}], "data": {}}),
        ),
        codex_resp(
            200,
            json!({"models": {}, "data": [{"id": "from-data"}]}),
        ),
        codex_resp(200, json!({"models": {}, "data": false})),
    ]);
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(CodexAdapter::new(transport))])
        .await;
    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "x@test").await;

    for expected in ["from-models", "from-data"] {
        assert_eq!(
            invoke_list_models(&plugin, "openai").await.models,
            [ModelOption {
                id: expected.to_owned(),
                label: None,
            }]
        );
    }
    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        codex_static_models()
    );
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
async fn codex_list_models_excludes_only_explicitly_hidden_entries() {
    let transport = FakeCodexTransport::new(vec![
        codex_resp(
            200,
            json!({ "models": [
                { "slug": "gpt-6.2-astra", "visibility": "list" },
                { "slug": "codex-auto-review", "visibility": "hide" },
                { "slug": "internal-only", "visibility": "none" },
                { "slug": "no-metadata" },
                { "slug": "future-model", "visibility": "preview" },
                { "slug": "null-metadata", "visibility": null },
                { "slug": "other-metadata", "visibility": 1 }
            ] }),
        ),
        codex_resp(
            200,
            json!({ "data": [
                { "id": "data-listed", "visibility": "list" },
                { "id": "data-hidden", "visibility": "hide" }
            ] }),
        ),
    ]);
    let adapter = CodexAdapter::new(transport);
    let acct = account(Vendor::Codex, "codex-tok-1", "{}");
    let ids = |models: Vec<ModelOption>| models.into_iter().map(|m| m.id).collect::<Vec<_>>();
    assert_eq!(
        ids(adapter.list_models(&acct).await.unwrap()),
        [
            "gpt-6.2-astra",
            "no-metadata",
            "future-model",
            "null-metadata",
            "other-metadata"
        ]
    );
    assert_eq!(
        ids(adapter.list_models(&acct).await.unwrap()),
        ["data-listed"]
    );
}

#[tokio::test]
async fn handle_list_models_falls_back_when_only_hidden() {
    let codex_http = FakeCodexTransport::new(vec![codex_resp(
        200,
        json!({ "models": [{ "slug": "codex-auto-review", "visibility": "hide" }] }),
    )]);
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(CodexAdapter::new(codex_http))])
        .await;
    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "x@test").await;
    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        codex_static_models()
    );
}

#[tokio::test]
async fn handle_list_models_keeps_valid_rows_when_some_catalog_rows_are_malformed() {
    let codex_http = FakeCodexTransport::new(vec![
        codex_resp(
            200,
            json!({ "models": [
                null,
                { "slug": "good-1", "display_name": "Good 1" },
                ["positional", null, "Positional", null],
                { "id": 9 },
                { "slug": "hidden", "visibility": "hide" },
                { "id": "good-2" }
            ], "data": [{ "id": "ignored-data" }] }),
        ),
        codex_resp(
            200,
            json!({ "models": [null], "data": [{ "id": "from-data" }] }),
        ),
        codex_resp(
            200,
            json!({ "models": [{ "slug": "hidden", "visibility": "hide" }], "data": [{ "id": "from-hidden-fallback" }] }),
        ),
        codex_resp(
            200,
            json!({ "models": [null], "data": [{ "slug": 1 }] }),
        ),
    ]);
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(CodexAdapter::new(codex_http.clone()))])
        .await;
    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "x@test").await;

    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        vec![
            ModelOption {
                id: "good-1".to_owned(),
                label: Some("Good 1".to_owned()),
            },
            ModelOption {
                id: "good-2".to_owned(),
                label: None,
            },
        ]
    );
    for expected in ["from-data", "from-hidden-fallback"] {
        assert_eq!(
            invoke_list_models(&plugin, "openai").await.models,
            vec![ModelOption {
                id: expected.to_owned(),
                label: None,
            }]
        );
    }
    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        codex_static_models()
    );
    assert_eq!(codex_http.requests().len(), 4);
}

#[tokio::test]
async fn handle_list_models_keeps_live_models_with_nonstring_display_names() {
    let transport = FakeCodexTransport::new(vec![codex_resp(
        200,
        json!({ "models": [
            { "slug": "live-model", "display_name": { "en": "Live Model" } },
            { "id": "hidden", "visibility": "hide", "display_name": false },
            { "id": 9, "display_name": false }
        ] }),
    )]);
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(CodexAdapter::new(transport))])
        .await;
    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "x@test").await;

    assert_eq!(
        invoke_list_models(&plugin, "openai").await.models,
        [ModelOption {
            id: "live-model".to_owned(),
            label: None,
        }]
    );
}

#[tokio::test]
async fn handle_list_models_keeps_the_first_visible_row_per_id() {
    let transport = FakeCodexTransport::new(vec![codex_resp(
        200,
        json!({ "models": [
            { "slug": "repeated", "visibility": "hide" },
            { "slug": " repeated ", "display_name": "First label" },
            { "slug": "other" },
            { "id": "repeated", "display_name": "Later label" },
            { "id": "Repeated" }
        ] }),
    )]);
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(CodexAdapter::new(transport))])
        .await;
    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "x@test").await;

    let models = invoke_list_models(&plugin, "openai").await.models;
    assert_eq!(
        models.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(),
        ["repeated", "other", "Repeated"]
    );
    assert_eq!(models[0].label.as_deref(), Some("First label"));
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
        "https://chatgpt.com/backend-api/codex/models?client_version=0.174.0"
    );
    assert_eq!(
        models_req.header("authorization"),
        Some("Bearer fresh-oauth-tok")
    );
}

async fn list_models_with_expired_grant(
    refresh_response: CodexHttpResponse,
) -> (Vec<ModelOption>, AccountState, Vec<CodexHttpRequest>) {
    let codex_http = FakeCodexTransport::new(vec![refresh_response]);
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
    let models = invoke_list_models(&plugin, "openai").await.models;
    let state = host.accounts.get("x-exp").unwrap().state;
    (models, state, codex_http.requests())
}

#[tokio::test]
async fn handle_list_models_returns_static_catalog_when_refresh_is_refused() {
    let (models, state, requests) = list_models_with_expired_grant(codex_resp(
        400,
        json!({ "error": "invalid_grant", "error_description": "refresh_token_reused" }),
    ))
    .await;
    assert_eq!(models, codex_static_models());
    assert_eq!(state, AccountState::SignInExpired);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, crate::vendor::codex::CODEX_TOKEN_URL);
    assert_eq!(requests[0].method, CodexHttpMethod::Post);
}

#[tokio::test]
async fn handle_list_models_still_tries_live_discovery_after_transient_refresh_failure() {
    let (models, state, requests) = list_models_with_expired_grant(codex_resp(503, json!({}))).await;
    assert_eq!(models, codex_static_models());
    assert_eq!(state, AccountState::Active);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].url, crate::vendor::codex::CODEX_TOKEN_URL);
    assert_eq!(requests[1].method, CodexHttpMethod::Get);
    assert_eq!(requests[1].header("authorization"), Some("Bearer stale-tok"));
}

#[derive(Default)]
struct StalledCodexTransport(std::sync::atomic::AtomicUsize);

impl CodexTransport for StalledCodexTransport {
    fn execute<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpResponse, crate::vendor::VendorError>> {
        assert_eq!(req.method, CodexHttpMethod::Get);
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Box::pin(std::future::pending())
    }
}

#[tokio::test(start_paused = true)]
async fn handle_list_models_falls_back_when_discovery_stalls() {
    use std::time::Duration;

    let transport = Arc::new(StalledCodexTransport::default());
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(CodexAdapter::new(transport.clone()))])
        .await;
    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "x@test").await;

    let started = tokio::time::Instant::now();
    let res = tokio::time::timeout(
        Duration::from_secs(6),
        invoke_list_models(&plugin, "openai"),
    )
    .await
    .expect("catalog fallback before outer deadline");
    assert_eq!(res.models, codex_static_models());
    assert_eq!(transport.0.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert!(started.elapsed() >= Duration::from_secs(5));
    assert_eq!(host.accounts.get("x1").unwrap().state, AccountState::Active);
}

struct StalledCodexModelsBody(u16);

impl CodexTransport for StalledCodexModelsBody {
    fn execute<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpResponse, VendorError>> {
        Box::pin(async move { self.execute_stream(req).await?.collect().await })
    }

    fn execute_stream<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpStreamResponse, VendorError>> {
        assert_eq!(req.method, CodexHttpMethod::Get);
        Box::pin(async move {
            Ok(CodexHttpStreamResponse {
                status: self.0,
                headers: Vec::new(),
                body: Box::pin(futures_util::stream::pending()),
            })
        })
    }
}

#[tokio::test(start_paused = true)]
async fn handle_list_models_falls_back_without_waiting_for_error_body() {
    use std::time::Duration;

    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![Arc::new(CodexAdapter::new(Arc::new(
            StalledCodexModelsBody(503),
        )))])
        .await;
    seed_account(&host, plugin.store(), "x1", Vendor::Codex, "x@test").await;

    let res = tokio::time::timeout(
        Duration::from_secs(1),
        invoke_list_models(&plugin, "openai"),
    )
    .await
    .expect("catalog fallback without waiting for the error body");
    assert_eq!(res.models, codex_static_models());
}

#[tokio::test(start_paused = true)]
async fn list_models_times_out_while_reading_a_successful_response_body() {
    use std::time::Duration;

    let adapter = CodexAdapter::new(Arc::new(StalledCodexModelsBody(200)));
    let acct = account(Vendor::Codex, "codex-tok", "{}");
    let started = tokio::time::Instant::now();
    let err = tokio::time::timeout(Duration::from_secs(6), adapter.list_models(&acct))
        .await
        .expect("model discovery finishes before the outer deadline")
        .unwrap_err();
    assert!(
        matches!(err, VendorError::Network(message) if message == "codex models request timed out")
    );
    assert_eq!(started.elapsed(), Duration::from_secs(5));
}

#[test]
fn opencode_go_derives_clean_display_labels() {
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

}

#[tokio::test]
async fn opencode_go_lists_static_models_in_order_without_an_account() {
    let host = TestHost::new().await;
    let adapter = OpenCodeGoAdapter::new(Arc::new(FakeHttp::default()), ROOT);
    let plugin = host.plugin(vec![Arc::new(adapter)]).await;
    let res = invoke_list_models(&plugin, "opencode-go").await;
    assert_eq!(
        res.models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        [
            "qwen4-max",
            "qwen3.8-max",
            "qwen3.8-flash",
            "qwen3.7-plus",
            "glm-5.3",
            "glm-5.3-flash",
            "glm-5.2",
            "kimi-k3.1-pro",
            "kimi-k3",
            "kimi-k2.7-code",
            "deepseek-v4-pro",
            "deepseek-v4.1-flash",
            "minimax-m3",
            "minimax-m3.1-flash",
            "minimax-m2.7",
            "gpt-6-luna",
            "gpt-5.6-luna",
            "claude-haiku-5-5",
            "gemini-4-argon",
            "grok-4.7",
            "mimo-v2.6-pro",
            "mimo-v2.6-flash",
            "mimo-v2.5-pro",
            "step-5-preview",
            "longcat-2.5",
        ]
    );
    assert_eq!(res.models[4].label.as_deref(), Some("GLM 5.3"));
}
