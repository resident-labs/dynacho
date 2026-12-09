use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nacho_contracts::llm::{
    ChatMessage, CompleteReq, ImageAttachment, ModelConfig, ReasoningEffort, ToolCall, ToolDef,
};
use nacho_kernel::BoxFuture;
use serde_json::{Value, json};

use crate::store::{AccountRecord, AccountState, SecretString, TokenGrant, Vendor};
use crate::vendor::codex::{
    CODEX_CLIENT_ID, CODEX_ORIGINATOR, CODEX_RESPONSES_URL, CODEX_ROUTING_HINT_HEADER,
    CODEX_STREAM_TRUNCATED_CODE, CODEX_ZSTD_MAGIC, CodexAdapter, CodexConfig, CodexHttpMethod,
    CodexHttpRequest, CodexHttpResponse, CodexMetadataUpdate, CodexTransport, ZstdEncoder,
    base64url_encode, build_codex_request_body, classify_codex_http_error,
    classify_codex_vendor_error, compute_pkce_s256_challenge, merge_codex_metadata,
    parse_jwt_claims,
};
use crate::vendor::codex_stream::parse_codex_sse_response;
use crate::vendor::{
    ErrorClassification, ExchangeOAuthReq, StartOAuthReq, VendorAdapter, VendorError,
};

struct MockTransport {
    requests: Mutex<Vec<CodexHttpRequest>>,
    responses: Mutex<VecDeque<Result<CodexHttpResponse, VendorError>>>,
}

impl MockTransport {
    fn with_responses(items: Vec<Result<CodexHttpResponse, VendorError>>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(items.into_iter().collect()),
        })
    }

    fn take_requests(&self) -> Vec<CodexHttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl CodexTransport for MockTransport {
    fn execute<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpResponse, VendorError>> {
        self.requests.lock().unwrap().push(req);
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(VendorError::Other("unexpected extra request".to_owned())));
        Box::pin(async move { next })
    }
}

struct FakeZstdEncoder;

impl ZstdEncoder for FakeZstdEncoder {
    fn compress(&self, _input: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = CODEX_ZSTD_MAGIC.to_vec();
        out.extend_from_slice(b"compressed");
        Ok(out)
    }
}

fn make_account(meta_json: &str) -> AccountRecord {
    AccountRecord {
        id: "acc-codex-1".to_owned(),
        created_at: 1,
        vendor: Vendor::Codex,
        label: "codex@example.com".to_owned(),
        identity: "codex@example.com".to_owned(),
        state: AccountState::Active,
        grant: TokenGrant {
            access_token: SecretString::new("secret-access-token-xyz"),
            refresh_token: SecretString::new("secret-refresh-token-abc"),
            expires_at: 2_000_000_000,
        },
        vendor_meta_json: meta_json.to_owned(),
        quarantine_reason: None,
        updated_at: 1_700_000_000,
    }
}

fn make_jwt(payload: &Value) -> String {
    let header = base64url_encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let body = base64url_encode(&serde_json::to_vec(payload).unwrap());
    format!("{header}.{body}.signature")
}

fn sample_req() -> CompleteReq {
    CompleteReq {
        config: ModelConfig {
            provider: "service.dyna_model_pool".to_owned(),
            model: "gpt-5.4-codex".to_owned(),
            base_url: None,
            api_key: None,
            account_id: None,
            max_tokens: Some(4096),
            reasoning_effort: Some(ReasoningEffort::High),
        },
        messages: vec![
            ChatMessage {
                role: "system".to_owned(),
                content: "Be concise.".to_owned(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_call_id: None,
            },
            ChatMessage {
                role: "user".to_owned(),
                content: "Inspect image".to_owned(),
                images: vec![ImageAttachment {
                    id: "img1".to_owned(),
                    name: "shot.png".to_owned(),
                    mime_type: "image/png".to_owned(),
                    size_bytes: 4,
                    data_base64: "AAAA".to_owned(),
                }],
                tool_calls: Vec::new(),
                tool_call_id: None,
            },
            ChatMessage {
                role: "assistant".to_owned(),
                content: "Calling tool".to_owned(),
                images: Vec::new(),
                tool_calls: vec![ToolCall {
                    id: "call_1".to_owned(),
                    name: "read_file".to_owned(),
                    arguments: r#"{"path":"a.rs"}"#.to_owned(),
                }],
                tool_call_id: None,
            },
            ChatMessage {
                role: "tool".to_owned(),
                content: "fn main() {}".to_owned(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_call_id: Some("call_1".to_owned()),
            },
        ],
        tools: vec![ToolDef {
            name: "read_file".to_owned(),
            description: "Read a file".to_owned(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }],
        stream_session_id: Some("sess-42".to_owned()),
        headers: Default::default(),
    }
}

#[test]
fn request_body_enforces_codex_wire_contract() {
    let body = build_codex_request_body(&sample_req());
    assert_eq!(body["model"], "gpt-5.4-codex");
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["instructions"], "Be concise.");
    assert_eq!(body["prompt_cache_key"], "sess-42");
    assert_eq!(body["parallel_tool_calls"], true);
    assert_eq!(body["reasoning"]["effort"], "high");
    assert!(body.get("max_output_tokens").is_none());
}

#[test]
fn request_body_encodes_input_items_and_tools() {
    let body = build_codex_request_body(&sample_req());
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 4);
    assert_eq!(input[0]["role"], "user");
    assert_eq!(input[0]["content"][0]["type"], "input_text");
    assert_eq!(input[0]["content"][1]["type"], "input_image");
    assert_eq!(
        input[0]["content"][1]["image_url"],
        "data:image/png;base64,AAAA"
    );
    assert_eq!(input[1]["role"], "assistant");
    assert_eq!(input[2]["type"], "function_call");
    assert_eq!(input[2]["call_id"], "call_1");
    assert_eq!(input[3]["type"], "function_call_output");
    assert_eq!(input[3]["call_id"], "call_1");

    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["name"], "read_file");
}

#[test]
fn request_body_omits_parallel_tool_calls_without_tools() {
    let mut req = sample_req();
    req.tools.clear();
    req.config.reasoning_effort = Some(ReasoningEffort::Off);
    let body = build_codex_request_body(&req);
    assert!(body.get("tools").is_none());
    assert!(body.get("parallel_tool_calls").is_none());
    assert!(body.get("reasoning").is_none());
}

#[tokio::test]
async fn complete_sets_required_headers_and_redacts_debug() {
    let sse = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"Hello \"}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"world\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"id\":\"msg_1\",\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello world\"}]}],\"usage\":{\"input_tokens\":12,\"output_tokens\":5}}}\n\n"
    );
    let transport = MockTransport::with_responses(vec![Ok(CodexHttpResponse {
        status: 200,
        headers: Vec::new(),
        body: sse.as_bytes().to_vec(),
    })]);
    let adapter = CodexAdapter::new(Arc::clone(&transport) as Arc<dyn CodexTransport>);
    let account = make_account(r#"{"chatgpt_account_id":"acct_999"}"#);

    let res = adapter.complete(&account, sample_req()).await.unwrap();
    assert_eq!(res.content, "Hello world");
    assert_eq!(res.finish_reason, "stop");
    let usage = res.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 12);
    assert_eq!(usage.completion_tokens, 5);

    let reqs = transport.take_requests();
    assert_eq!(reqs.len(), 1);
    let sent = &reqs[0];
    assert_eq!(sent.method, CodexHttpMethod::Post);
    assert_eq!(sent.url, CODEX_RESPONSES_URL);
    assert_eq!(sent.header("Chatgpt-Account-Id"), Some("acct_999"));
    assert_eq!(sent.header("Originator"), Some(CODEX_ORIGINATOR));
    assert_eq!(sent.header("Session-Id"), Some("sess-42"));
    assert_eq!(
        sent.header(CODEX_ROUTING_HINT_HEADER),
        Some("model=gpt-5.4-codex")
    );
    assert_eq!(sent.header("Accept"), Some("text/event-stream"));
    assert!(sent.header("Content-Encoding").is_none());
    let debug_str = format!("{sent:?}");
    assert!(!debug_str.contains("secret-access-token-xyz"));
    assert!(debug_str.contains("[REDACTED]"));
}

#[tokio::test]
async fn complete_compresses_with_zstd_and_falls_back_to_plain_on_415() {
    let sse = "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n";
    let transport = MockTransport::with_responses(vec![
        Ok(CodexHttpResponse {
            status: 415,
            headers: Vec::new(),
            body: br#"{"error":{"message":"unsupported encoding"}}"#.to_vec(),
        }),
        Ok(CodexHttpResponse {
            status: 200,
            headers: Vec::new(),
            body: sse.as_bytes().to_vec(),
        }),
    ]);
    let cfg = CodexConfig {
        compression_min_bytes: 16,
        ..CodexConfig::default()
    };
    let adapter = CodexAdapter::with_config(Arc::clone(&transport) as Arc<dyn CodexTransport>, cfg)
        .with_compressor(Arc::new(FakeZstdEncoder));
    let account = make_account(r#"{"chatgpt_account_id":"acct_1"}"#);

    let res = adapter.complete(&account, sample_req()).await.unwrap();
    assert_eq!(res.content, "ok");

    let reqs = transport.take_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].header("Content-Encoding"), Some("zstd"));
    assert!(reqs[0].body.starts_with(&CODEX_ZSTD_MAGIC));
    assert!(reqs[1].header("Content-Encoding").is_none());
    let plain: Value = serde_json::from_slice(&reqs[1].body).unwrap();
    assert_eq!(plain["stream"], true);
}

#[test]
fn sse_parser_handles_tool_calls_and_output_item_done_reconstruction() {
    let sse = concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_abc\",\"name\":\"search\",\"arguments\":\"\"}}\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_1\",\"delta\":\"{\\\"q\\\":\\\"ru\"}\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_1\",\"delta\":\"st\\\"}\"}\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_abc\",\"name\":\"search\",\"arguments\":\"{\\\"q\\\":\\\"rust\\\"}\"}}\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"usage\":{\"input_tokens\":40,\"output_tokens\":9}}}\n"
    );
    let account = make_account("{}");
    let res = parse_codex_sse_response(sse.as_bytes(), &account, 1_700_000_000).unwrap();
    assert_eq!(res.finish_reason, "tool_calls");
    assert_eq!(res.tool_calls.len(), 1);
    assert_eq!(res.tool_calls[0].id, "call_abc");
    assert_eq!(res.tool_calls[0].name, "search");
    assert_eq!(res.tool_calls[0].arguments, r#"{"q":"rust"}"#);
    assert_eq!(res.usage.unwrap().completion_tokens, 9);
}

#[test]
fn sse_parser_classifies_truncated_and_malformed_frames_as_502_fatal() {
    let account = make_account("{}");
    let truncated = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n";
    let err = parse_codex_sse_response(truncated, &account, 1_700_000_000).unwrap_err();
    match &err {
        VendorError::HttpStatus { status, code, .. } => {
            assert_eq!(*status, 502);
            assert_eq!(code, CODEX_STREAM_TRUNCATED_CODE);
        }
        other => panic!("expected 502 HttpStatus, got {other:?}"),
    }
    assert_eq!(classify_codex_vendor_error(&err), ErrorClassification::Fatal);

    let malformed = b"data: {not-json\n";
    let err2 = parse_codex_sse_response(malformed, &account, 1_700_000_000).unwrap_err();
    assert_eq!(classify_codex_vendor_error(&err2), ErrorClassification::Fatal);

    let empty_incomplete = b"data: {\"type\":\"response.incomplete\",\"response\":{\"output\":[]}}\n";
    let err3 = parse_codex_sse_response(empty_incomplete, &account, 1_700_000_000).unwrap_err();
    assert_eq!(classify_codex_vendor_error(&err3), ErrorClassification::Fatal);
}

#[test]
fn sse_parser_handles_reasoning_delta_and_nonempty_incomplete() {
    let sse = concat!(
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"thinking...\"}\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"m1\",\"delta\":\"partial answer\"}\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[]}}\n"
    );
    let account = make_account("{}");
    let res = parse_codex_sse_response(sse.as_bytes(), &account, 1_700_000_000).unwrap();
    assert_eq!(res.content, "partial answer");
    assert_eq!(res.finish_reason, "length");
}

#[test]
fn pkce_s256_matches_rfc7636_appendix_b_vector() {
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let challenge = compute_pkce_s256_challenge(verifier);
    assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
}

#[tokio::test]
async fn oauth_start_and_exchange_extract_jwt_claims() {
    let id_token = make_jwt(&json!({
        "email": "aria@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct_oauth_77",
            "chatgpt_plan_type": "pro"
        }
    }));
    let token_body = serde_json::to_vec(&json!({
        "access_token": "new-access",
        "refresh_token": "new-refresh",
        "id_token": id_token,
        "expires_in": 3600
    }))
    .unwrap();
    let transport = MockTransport::with_responses(vec![Ok(CodexHttpResponse {
        status: 200,
        headers: Vec::new(),
        body: token_body,
    })]);
    let adapter = CodexAdapter::new(Arc::clone(&transport) as Arc<dyn CodexTransport>);

    let started = adapter
        .start_oauth(StartOAuthReq {
            redirect_uri: "http://localhost:1455/auth/callback".to_owned(),
            state: "st-123".to_owned(),
        })
        .await
        .unwrap();
    assert!(started.auth_url.contains(CODEX_CLIENT_ID));
    assert!(started.auth_url.contains("code_challenge_method=S256"));
    assert!(started.auth_url.contains("state=st-123"));
    assert!(!started.pkce_verifier.is_empty());

    let exchanged = adapter
        .exchange_oauth(ExchangeOAuthReq {
            code: SecretString::new("auth-code-1"),
            redirect_uri: "http://localhost:1455/auth/callback".to_owned(),
            pkce_verifier: started.pkce_verifier,
            state: "state-1".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(exchanged.identity, "aria@example.com");
    assert_eq!(exchanged.grant.access_token.expose(), "new-access");
    let meta: Value = serde_json::from_str(&exchanged.vendor_meta_json).unwrap();
    assert_eq!(meta["chatgpt_account_id"], "acct_oauth_77");
    assert_eq!(meta["plan_type"], "pro");

    let reqs = transport.take_requests();
    assert_eq!(reqs.len(), 1);
    assert!(!reqs[0].allow_redirects);
}

#[derive(Default)]
struct StalledExchangeTransport(std::sync::atomic::AtomicUsize);

impl CodexTransport for StalledExchangeTransport {
    fn execute<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpResponse, VendorError>> {
        assert_eq!(req.method, CodexHttpMethod::Post);
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Box::pin(std::future::pending())
    }
}

#[tokio::test(start_paused = true)]
async fn exchange_oauth_times_out_without_resending_the_code() {
    let transport = Arc::new(StalledExchangeTransport::default());
    let adapter = CodexAdapter::new(transport.clone());
    let started = tokio::time::Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(16),
        adapter.exchange_oauth(ExchangeOAuthReq {
            code: SecretString::new("test-auth-code"),
            redirect_uri: "http://localhost:1455/auth/callback".to_owned(),
            pkce_verifier: SecretString::new("test-verifier"),
            state: "state-1".to_owned(),
        }),
    )
    .await
    .expect("exchange should return before the outer deadline")
    .unwrap_err();
    assert!(started.elapsed() >= Duration::from_secs(15));
    assert_eq!(err, VendorError::ExchangeTimedOut);
    assert_eq!(transport.0.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn settings_signin_reports_a_codex_exchange_timeout() {
    assert_settings_exchange_error(
        Arc::new(StalledExchangeTransport::default()),
        "oauth_exchange_timeout",
        "The sign-in exchange with ChatGPT timed out. Try again with a new sign-in code.",
    )
    .await;
}

#[tokio::test]
async fn settings_signin_reports_upstream_http_408_as_a_codex_exchange_timeout() {
    let transport = MockTransport::with_responses(vec![Ok(CodexHttpResponse {
        status: 408,
        headers: Vec::new(),
        body: br#"{"error":"invalid_grant","error_description":"test-code expired"}"#.to_vec(),
    })]);
    assert_settings_exchange_error(
        transport.clone(),
        "oauth_exchange_timeout",
        "The sign-in exchange with ChatGPT timed out. Try again with a new sign-in code.",
    )
    .await;
    assert_eq!(transport.take_requests().len(), 1);
}

#[tokio::test]
async fn settings_signin_reports_codex_exchange_server_errors_as_unavailable() {
    let transport = MockTransport::with_responses(vec![Ok(CodexHttpResponse {
        status: 503,
        headers: Vec::new(),
        body: br#"{"error":"invalid_grant","error_description":"test-code expired"}"#.to_vec(),
    })]);
    assert_settings_exchange_error(
        transport.clone(),
        "oauth_exchange_unavailable",
        "ChatGPT couldn't complete sign-in right now. Try again later with a new sign-in code.",
    )
    .await;
    assert_eq!(transport.take_requests().len(), 1);
}

#[tokio::test]
async fn settings_signin_reports_a_malformed_codex_token_response_as_unavailable() {
    for body in [
        b"not-json: test-code".as_slice(),
        br#"{"access_token":"test-token"}"#,
    ] {
        let transport = MockTransport::with_responses(vec![Ok(CodexHttpResponse {
            status: 200,
            headers: Vec::new(),
            body: body.to_vec(),
        })]);
        assert_settings_exchange_error(
            transport.clone(),
            "oauth_exchange_unavailable",
            "ChatGPT couldn't complete sign-in right now. Try again later with a new sign-in code.",
        )
        .await;
        assert_eq!(transport.take_requests().len(), 1);
    }
}

struct StalledTokenBodyTransport {
    status: u16,
    requests: std::sync::atomic::AtomicUsize,
}

impl CodexTransport for StalledTokenBodyTransport {
    fn execute<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpResponse, VendorError>> {
        Box::pin(async move { self.execute_stream(req).await?.collect().await })
    }

    fn execute_stream<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<super::CodexHttpStreamResponse, VendorError>> {
        assert_eq!(req.method, CodexHttpMethod::Post);
        assert!(!req.allow_redirects);
        self.requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move {
            Ok(super::CodexHttpStreamResponse {
                status: self.status,
                headers: Vec::new(),
                body: Box::pin(futures_util::stream::pending()),
            })
        })
    }
}

#[tokio::test(start_paused = true)]
async fn settings_signin_classifies_exchange_status_without_waiting_for_stalled_body() {
    for (status, code, message) in [
        (
            503,
            "oauth_exchange_unavailable",
            "ChatGPT couldn't complete sign-in right now. Try again later with a new sign-in code.",
        ),
        (
            408,
            "oauth_exchange_timeout",
            "The sign-in exchange with ChatGPT timed out. Try again with a new sign-in code.",
        ),
    ] {
        let transport = Arc::new(StalledTokenBodyTransport {
            status,
            requests: std::sync::atomic::AtomicUsize::default(),
        });
        tokio::time::timeout(
            Duration::from_secs(1),
            assert_settings_exchange_error(transport.clone(), code, message),
        )
        .await
        .expect("known exchange status should not wait for the body");
        assert_eq!(
            transport.requests.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }
}

#[tokio::test(start_paused = true)]
async fn refresh_reports_temporary_status_without_waiting_for_stalled_body() {
    let account = make_account("{}");
    for status in [408, 429, 503] {
        let transport = Arc::new(StalledTokenBodyTransport {
            status,
            requests: std::sync::atomic::AtomicUsize::default(),
        });
        let adapter = CodexAdapter::new(transport.clone());
        let err = tokio::time::timeout(Duration::from_secs(1), adapter.refresh(&account))
            .await
            .expect("known refresh failure should not wait for the body")
            .unwrap_err();
        assert_eq!(
            err,
            VendorError::HttpStatus {
                status,
                code: format!("refresh_http_{status}"),
                message: format!("Codex token endpoint returned HTTP {status}"),
                retry_after_secs: None,
            }
        );
        assert_eq!(
            transport.requests.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }
}

async fn assert_settings_exchange_error(
    transport: Arc<dyn CodexTransport>,
    expected_code: &str,
    expected_message: &str,
) {
    use dyna_accounts_contracts::{PendingSignIn, SIGNIN_FINISH, SIGNIN_START};
    use nacho_kernel::{KernelError, Payload, PluginInstance};

    let host = crate::test_support::TestHost::new().await;
    let plugin = host.plugin(vec![Arc::new(CodexAdapter::new(transport))]).await;
    let pending: PendingSignIn = plugin
        .invoke_service(
            crate::SERVICE_NAME,
            SIGNIN_START,
            Payload::json(&json!({ "provider_id": "openai" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let err = plugin
        .invoke_service(
            crate::SERVICE_NAME,
            SIGNIN_FINISH,
            Payload::json(&json!({ "attempt_id": pending.attempt_id, "input": "test-code" }))
                .unwrap(),
        )
        .await
        .unwrap_err();
    let KernelError::Plugin { code, message } = err else {
        panic!("expected a sign-in error: {err:?}");
    };
    assert_eq!(code, expected_code);
    assert_eq!(message, expected_message);
    assert!(host.accounts.accounts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn refresh_preserves_metadata_when_id_token_omitted() {
    let transport = MockTransport::with_responses(vec![Ok(CodexHttpResponse {
        status: 200,
        headers: Vec::new(),
        body: serde_json::to_vec(&json!({
            "access_token": "rotated-access",
            "refresh_token": "rotated-refresh",
            "expires_in": 7200
        }))
        .unwrap(),
    })]);
    let adapter = CodexAdapter::new(Arc::clone(&transport) as Arc<dyn CodexTransport>);
    let account = make_account(
        r#"{"chatgpt_account_id":"acct_keep","email":"keep@example.com","custom_flag":"yes"}"#,
    );

    let outcome = adapter.refresh(&account).await.unwrap();
    assert_eq!(outcome.grant.access_token.expose(), "rotated-access");
    assert_eq!(outcome.grant.refresh_token.expose(), "rotated-refresh");
    let meta: Value = serde_json::from_str(outcome.vendor_meta_json.as_deref().unwrap()).unwrap();
    assert_eq!(meta["chatgpt_account_id"], "acct_keep");
    assert_eq!(meta["account_id"], "acct_keep");
    assert_eq!(meta["email"], "keep@example.com");
    assert_eq!(meta["custom_flag"], "yes");
    assert!(meta.get("access_token").is_none());
    assert!(meta.get("refresh_token").is_none());
}

#[tokio::test]
async fn refresh_preserves_existing_tokens_when_optional_tokens_are_null() {
    let transport = MockTransport::with_responses(vec![Ok(CodexHttpResponse {
        status: 200,
        headers: Vec::new(),
        body: br#"{"access_token":"rotated-access","refresh_token":null,"id_token":null,"expires_in":7200}"#.to_vec(),
    })]);
    let adapter = CodexAdapter::new(transport);
    let account = make_account(
        r#"{"chatgpt_account_id":"acct_keep","email":"keep@example.com","id_token":"stored-id"}"#,
    );
    let before = crate::now_unix_secs();
    let outcome = adapter.refresh(&account).await.unwrap();
    let after = crate::now_unix_secs();
    assert_eq!(outcome.grant.access_token.expose(), "rotated-access");
    assert_eq!(
        outcome.grant.refresh_token.expose(),
        account.grant.refresh_token.expose()
    );
    assert!((before + 7200..=after + 7200).contains(&outcome.grant.expires_at));
    let meta: Value = serde_json::from_str(outcome.vendor_meta_json.as_deref().unwrap()).unwrap();
    assert_eq!(meta["chatgpt_account_id"], "acct_keep");
    assert_eq!(meta["email"], "keep@example.com");
    assert_eq!(meta["id_token"], "stored-id");
}

#[test]
fn token_responses_treat_null_expiry_like_omitted_expiry() {
    use crate::vendor::codex_oauth::{parse_exchange_response, parse_refresh_response};

    let account = make_account("{}");
    let now = 1_700_000_000;
    let mut body = json!({
        "access_token": "rotated-access",
        "refresh_token": "rotated-refresh",
        "id_token": make_jwt(&json!({"email": "ok@example.com"})),
    });
    let omitted = serde_json::to_vec(&body).unwrap();
    body["expires_in"] = Value::Null;
    let null = serde_json::to_vec(&body).unwrap();
    for body in [omitted, null] {
        let refreshed = parse_refresh_response(&body, &account, now).unwrap();
        let exchanged = parse_exchange_response(&body, now).unwrap();
        for grant in [refreshed.grant, exchanged.grant] {
            assert_eq!(grant.access_token.expose(), "rotated-access");
            assert_eq!(grant.refresh_token.expose(), "rotated-refresh");
            assert_eq!(grant.expires_at, now);
        }
    }
}

#[tokio::test]
async fn null_expiry_uses_access_token_exp_and_avoids_repeated_refresh() {
    use crate::test_support::{TestHost, complete_req, pool_with_account};
    use crate::vendor::codex_oauth::{parse_exchange_response, parse_refresh_response};

    let now = crate::now_unix_secs();
    let exp = now + 3600;
    let access_token = make_jwt(&json!({"exp": exp}));
    let mut reply = json!({
        "access_token": access_token,
        "refresh_token": "rotated-refresh",
        "id_token": make_jwt(&json!({"email": "ok@example.com", "exp": now + 7200})),
        "expires_in": null,
    });
    let body = serde_json::to_vec(&reply).unwrap();
    let account = make_account("{}");
    let exchanged = parse_exchange_response(&body, now).unwrap();
    assert_eq!(exchanged.grant.expires_at, exp);
    assert_eq!(parse_refresh_response(&body, &account, now).unwrap().grant.expires_at, exp);
    reply.as_object_mut().unwrap().remove("expires_in");
    let body = serde_json::to_vec(&reply).unwrap();
    assert_eq!(parse_exchange_response(&body, now).unwrap().grant.expires_at, exp);
    reply["expires_in"] = json!(0);
    let body = serde_json::to_vec(&reply).unwrap();
    assert_eq!(parse_refresh_response(&body, &account, now).unwrap().grant.expires_at, now);

    let response = CodexHttpResponse {
        status: 200,
        headers: Vec::new(),
        body: br#"data: {"type":"response.completed","response":{"output":[]}}"#.to_vec(),
    };
    let transport = MockTransport::with_responses(vec![Ok(response.clone()), Ok(response)]);
    let host = TestHost::new().await;
    let adapter = Arc::new(CodexAdapter::new(transport.clone()));
    let plugin = pool_with_account(&host, Vendor::Codex, vec![adapter]).await;
    plugin.store().save_grant("acc-Codex", exchanged.grant).await.unwrap();

    let req = nacho_kernel::Payload::json(&complete_req("openai", "gpt-5.4-codex", "sid")).unwrap();
    for _ in 0..2 {
        let _: Value = host.kernel.call_service(crate::SERVICE_NAME, "complete", req.clone())
            .await.unwrap().parse_json().unwrap();
    }
    let requests = transport.take_requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|req| req.url == CODEX_RESPONSES_URL));
}

#[test]
fn token_responses_still_reject_missing_required_tokens_and_wrong_types() {
    use crate::vendor::codex_oauth::{parse_exchange_response, parse_refresh_response};

    for body in [
        r#"{"access_token":null}"#,
        r#"{"access_token":" "}"#,
        r#"{"access_token":"a","refresh_token":7}"#,
        r#"{"access_token":"a","id_token":7}"#,
        r#"{"access_token":"a","expires_in":"3600"}"#,
    ] {
        assert!(parse_refresh_response(body.as_bytes(), &make_account("{}"), 0).is_err());
    }
    let id_token = make_jwt(&json!({ "email": "ok@example.com" }));
    for body in [
        json!({ "access_token": "a", "refresh_token": null, "id_token": id_token }),
        json!({ "access_token": "a", "refresh_token": "r", "id_token": null }),
    ] {
        assert!(parse_exchange_response(&serde_json::to_vec(&body).unwrap(), 0).is_err());
    }
}

#[test]
fn metadata_only_merge_preserves_chatgpt_account_id_and_strips_tokens() {
    let existing = r#"{"account_id":"acct_disk","access_token":"leak","refresh_token":"leak2","note":"ok"}"#;
    let merged = merge_codex_metadata(
        existing,
        &CodexMetadataUpdate {
            chatgpt_account_id: None,
            email: Some("new@example.com".to_owned()),
            plan_type: Some("team".to_owned()),
            id_token: None,
        },
    );
    let parsed: Value = serde_json::from_str(&merged).unwrap();
    assert_eq!(parsed["chatgpt_account_id"], "acct_disk");
    assert_eq!(parsed["account_id"], "acct_disk");
    assert_eq!(parsed["email"], "new@example.com");
    assert_eq!(parsed["plan_type"], "team");
    assert_eq!(parsed["note"], "ok");
    assert!(parsed.get("access_token").is_none());
    assert!(parsed.get("refresh_token").is_none());
}

#[test]
fn error_classification_distinguishes_quota_capacity_auth_and_redacts_secrets() {
    let account = make_account("{}");
    let now = 1_700_000_000_i64;

    let quota_body = serde_json::to_vec(&json!({
        "error": {
            "type": "usage_limit_reached",
            "message": "limit hit for secret-access-token-xyz",
            "resets_at": now + 600
        }
    }))
    .unwrap();
    let quota_err = classify_codex_http_error(
        429,
        &[("Retry-After".to_owned(), "30".to_owned())],
        &quota_body,
        &account,
        now,
    );
    assert!(!quota_err.to_string().contains("secret-access-token-xyz"));
    assert_eq!(
        classify_codex_vendor_error(&quota_err),
        ErrorClassification::QuotaRefusal {
            retry_after: Some(Duration::from_secs(600)),
            model_scoped: false,
        }
    );

    let cap_body = br#"{"error":{"code":"turn_rate_limit_exceeded","message":"at capacity"}}"#;
    let cap_err = classify_codex_http_error(
        429,
        &[("Retry-After".to_owned(), "25".to_owned())],
        cap_body,
        &account,
        now,
    );
    assert_eq!(
        classify_codex_vendor_error(&cap_err),
        ErrorClassification::Cooldown {
            duration: Duration::from_secs(25),
            model_scoped: true,
        }
    );

    let auth_err = classify_codex_http_error(401, &[], b"unauthorized", &account, now);
    assert_eq!(
        classify_codex_vendor_error(&auth_err),
        ErrorClassification::Unauthorized
    );

    let transient_err = classify_codex_http_error(503, &[], b"overloaded", &account, now);
    assert_eq!(
        classify_codex_vendor_error(&transient_err),
        ErrorClassification::Transient
    );
}

#[test]
fn completion_errors_do_not_expose_unknown_upstream_diagnostics() {
    let body = br#"{"error":{"code":"synthetic-code","message":"synthetic-detail"}}"#;
    let err = classify_codex_http_error(503, &[], body, &make_account("{}"), 1_700_000_000);
    let diagnostic = err.to_string();
    assert!(!diagnostic.contains("synthetic-"), "{diagnostic}");
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Transient
    );
}

#[tokio::test]
async fn forbidden_completion_body_read_failure_preserves_status_and_headers() {
    let headers = vec![("Retry-After".to_owned(), "7".to_owned())];
    let response = super::CodexHttpStreamResponse {
        status: 403,
        headers: headers.clone(),
        body: Box::pin(futures_util::stream::iter([
            Ok(b"{".to_vec()),
            Err(VendorError::Network("body reset".to_owned())),
        ])),
    };
    let collected = super::collect_completion_error(response).await.unwrap();
    assert_eq!(collected.status, 403);
    assert_eq!(collected.headers, headers);
    assert!(collected.body.is_empty());
    let err = classify_codex_http_error(
        collected.status,
        &collected.headers,
        &collected.body,
        &make_account("{}"),
        0,
    );
    assert!(matches!(
        &err,
        VendorError::HttpStatus { status: 403, code, retry_after_secs: None, .. }
            if code == "http_403"
    ));
    assert_eq!(classify_codex_vendor_error(&err), ErrorClassification::Fatal);
}

#[test]
fn completion_diagnostics_preserve_recognized_error_classes() {
    for (status, body, expected) in [
        (
            400,
            r#"{"error":{"code":"authentication_error"}}"#,
            ErrorClassification::Unauthorized,
        ),
        (
            503,
            r#"{"error":{"type":"model_is_at_capacity"}}"#,
            ErrorClassification::Cooldown {
                duration: Duration::from_secs(
                    dyna_accounts_contracts::MODEL_CAPACITY_DEFAULT_COOLDOWN_SECS,
                ),
                model_scoped: true,
            },
        ),
        (
            502,
            r#"{"error":{"code":"stream_truncated"}}"#,
            ErrorClassification::Fatal,
        ),
    ] {
        let err = classify_codex_http_error(status, &[], body.as_bytes(), &make_account("{}"), 0);
        assert_eq!(classify_codex_vendor_error(&err), expected);
    }
}

#[test]
fn completion_error_code_falls_back_to_the_outer_code_when_nested_code_is_blank() {
    let account = make_account("{}");
    for (nested, expected) in [
        (json!(null), "context_too_large"),
        (json!("  "), "context_too_large"),
        (json!("other"), "http_400"),
    ] {
        let body = json!({"code": "context_length_exceeded", "error": {"code": nested}});
        let err = classify_codex_http_error(400, &[], body.to_string().as_bytes(), &account, 0);
        assert!(
            matches!(&err, VendorError::HttpStatus { status: 400, code, .. } if code == expected),
            "{err}"
        );
    }
}

#[test]
fn nested_auth_error_on_http_400_takes_precedence_over_outer_context_code() {
    let body = br#"{"code":"context_length_exceeded","error":{"code":null,"type":"invalid_api_key"}}"#;
    let err = classify_codex_http_error(400, &[], body, &make_account("{}"), 0);
    assert_eq!(
        err.to_string(),
        "upstream http 400 (auth_unavailable): Codex authentication failed"
    );
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Unauthorized
    );
}

#[test]
fn blank_nested_error_codes_preserve_capacity_and_auth_classification() {
    let account = make_account("{}");
    for (status, body, expected) in [
        (
            429,
            br#"{"code":"rate_limit_exceeded","error":{"code":null,"type":"rate_limit_error","message":"The model is at capacity"}}"#.as_slice(),
            ErrorClassification::Cooldown {
                duration: Duration::from_secs(
                    dyna_accounts_contracts::MODEL_CAPACITY_DEFAULT_COOLDOWN_SECS,
                ),
                model_scoped: true,
            },
        ),
        (
            403,
            br#"{"code":"forbidden","error":{"code":null,"type":"invalid_api_key"}}"#.as_slice(),
            ErrorClassification::Unauthorized,
        ),
    ] {
        let err = classify_codex_http_error(status, &[], body, &account, 0);
        assert_eq!(classify_codex_vendor_error(&err), expected, "{err}");
    }
}

#[test]
fn completion_diagnostics_keep_type_only_auth_refresh() {
    let body = br#"{"error":{"type":"invalid_api_key","message":"synthetic-detail"}}"#;
    let err = classify_codex_http_error(403, &[], body, &make_account("{}"), 0);
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Unauthorized
    );
}

#[test]
fn completion_diagnostics_keep_context_overflow_retry() {
    let account = make_account("{}");
    for message in [
        "This model's maximum context length is 128000 tokens",
        "prompt is too long: 250000 tokens > 200000 maximum",
        "The input exceeds the maximum number of tokens allowed",
        "request exceeds the token limit",
        "too many tokens in the prompt",
    ] {
        let body = json!({"error": {"type": "invalid_request_error", "message": message}});
        let err = classify_codex_http_error(400, &[], body.to_string().as_bytes(), &account, 0);
        assert_eq!(
            err.to_string(),
            "upstream http 400 (context_too_large): Codex request exceeded the context limit"
        );
    }
}

#[test]
fn completion_diagnostics_keep_type_only_context_overflow_retry() {
    let body = br#"{"error":{"type":"context_length_exceeded","message":"Please shorten your input"}}"#;
    let err = classify_codex_http_error(400, &[], body, &make_account("{}"), 0);
    assert_eq!(
        err.to_string(),
        "upstream http 400 (context_too_large): Codex request exceeded the context limit"
    );
    assert_eq!(classify_codex_vendor_error(&err), ErrorClassification::Fatal);
}

#[test]
fn codex_quota_retry_hints_are_bounded_without_losing_weekly_resets() {
    let account = make_account("{}");
    let now = 1_700_000_000;
    for (header, body, expected) in [
        (Some("18446744073709551615"), "rate limited", Some(604_800)),
        (
            None,
            r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":18446744073709551615}}"#,
            Some(604_800),
        ),
        (
            None,
            r#"{"error":{"type":"usage_limit_reached","resets_at":1700363240}}"#,
            Some(363_240),
        ),
        (
            Some("5"),
            r#"{"error":{"code":" Usage_Limit_Reached ","resets_in_seconds":900}}"#,
            Some(900),
        ),
        (
            Some("5"),
            r#"{"error":" Usage_Limit_Reached ","resets_in_seconds":900}"#,
            Some(900),
        ),
        (
            Some("5"),
            r#"{"error":"usage_limit_reached","code":"other","resets_in_seconds":900}"#,
            Some(5),
        ),
        (
            Some("5"),
            r#"{"error":"usage_limit_reached","resets_in_seconds":900,"body":{"error":{"code":"rate_limit_exceeded"}}}"#,
            Some(5),
        ),
        (Some("30"), "rate limited", Some(30)),
        (None, "rate limited", None),
    ] {
        let headers = header.map(|value| ("Retry-After".to_owned(), value.to_owned()));
        let err = classify_codex_http_error(429, headers.as_slice(), body.as_bytes(), &account, now);
        assert_eq!(
            classify_codex_vendor_error(&err),
            ErrorClassification::QuotaRefusal {
                retry_after: expected.map(Duration::from_secs),
                model_scoped: false,
            }
        );
    }
}

#[tokio::test]
async fn refresh_invalid_grant_quarantines_and_redacts_refresh_token() {
    let transport = MockTransport::with_responses(vec![Ok(CodexHttpResponse {
        status: 400,
        headers: Vec::new(),
        body: br#"{"error":"invalid_grant","error_description":"refresh_token_reused: secret-refresh-token-abc"}"#.to_vec(),
    })]);
    let adapter = CodexAdapter::new(transport);
    let account = make_account(r#"{"chatgpt_account_id":"acct_1"}"#);
    let err = adapter.refresh(&account).await.unwrap_err();
    assert!(!err.to_string().contains("secret-refresh-token-abc"));
    assert!(matches!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Quarantine { permanent: true, .. }
    ));
}

#[test]
fn refresh_errors_keep_upstream_fields_out_of_diagnostics() {
    let body = br#"{"error":{"code":"synthetic-detail","message":"private detail"}}"#;
    assert_eq!(
        super::classify_codex_refresh_error(403, body),
        VendorError::HttpStatus {
            status: 403,
            code: "refresh_http_403".to_owned(),
            message: "Codex token endpoint returned HTTP 403".to_owned(),
            retry_after_secs: None,
        }
    );
    let refusal = br#"{"error":"invalid_grant","error_description":"private detail"}"#;
    let err = super::classify_codex_refresh_error(400, refusal);
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Quarantine {
            permanent: true,
            reason: "Codex token endpoint returned HTTP 400".to_owned(),
        }
    );
}

#[tokio::test]
async fn refresh_token_endpoint_status_decides_quarantine_over_auth_looking_body() {
    let bodies: [&[u8]; 2] = [
        br#"{"error":"invalid_grant","error_description":"refresh_token_reused"}"#,
        br#"{"error":{"code":"token_revoked","message":"invalid_grant: authentication_error"}}"#,
    ];
    for (status, permanent) in [
        (400, true),
        (401, true),
        (408, false),
        (429, false),
        (503, false),
    ] {
        for body in bodies {
            let transport = MockTransport::with_responses(vec![Ok(CodexHttpResponse {
                status,
                headers: Vec::new(),
                body: body.to_vec(),
            })]);
            let adapter = CodexAdapter::new(transport);
            let account = make_account(r#"{"chatgpt_account_id":"acct_1"}"#);
            let err = adapter.refresh(&account).await.unwrap_err();
            let class = classify_codex_vendor_error(&err);
            if permanent {
                assert!(matches!(err, VendorError::InvalidGrant { permanent: true, .. }));
                assert!(matches!(class, ErrorClassification::Quarantine { permanent: true, .. }));
            } else {
                assert!(matches!(err, VendorError::HttpStatus { .. }), "{status}: {err:?}");
                assert!(!matches!(class, ErrorClassification::Quarantine { .. }), "{status}");
            }
        }
    }
}

#[tokio::test]
async fn refresh_invalid_request_400_stays_signed_in_while_invalid_grant_400_signs_out() {
    for (body, permanent) in [
        (&br#"{"error":"invalid_grant"}"#[..], true),
        (&br#"{"error":"invalid_request","error_description":"Missing required parameter"}"#[..], false),
        (&br#"{"error":"invalid_request","error_description":"invalid_grant"}"#[..], false),
    ] {
        let transport = MockTransport::with_responses(vec![Ok(CodexHttpResponse {
            status: 400,
            headers: Vec::new(),
            body: body.to_vec(),
        })]);
        let adapter = CodexAdapter::new(transport);
        let account = make_account(r#"{"chatgpt_account_id":"acct_1"}"#);
        let err = adapter.refresh(&account).await.unwrap_err();
        assert_eq!(matches!(err, VendorError::InvalidGrant { .. }), permanent, "{err:?}");
        assert_eq!(
            matches!(classify_codex_vendor_error(&err), ErrorClassification::Quarantine { .. }),
            permanent
        );
    }
}

#[tokio::test]
async fn refresh_structured_code_quarantines_other_statuses_only_when_exact() {
    for (body, permanent) in [
        (&br#"{"error":"invalid_grant"}"#[..], true),
        (&br#"{"error":{"code":"refresh_token_expired","message":"x"}}"#[..], true),
        (&br#"{"error":"server_error","error_description":"invalid_grant mentioned"}"#[..], false),
    ] {
        let transport = MockTransport::with_responses(vec![Ok(CodexHttpResponse {
            status: 403,
            headers: Vec::new(),
            body: body.to_vec(),
        })]);
        let adapter = CodexAdapter::new(transport);
        let account = make_account(r#"{"chatgpt_account_id":"acct_1"}"#);
        let err = adapter.refresh(&account).await.unwrap_err();
        assert_eq!(matches!(err, VendorError::InvalidGrant { .. }), permanent, "{err:?}");
    }
}

#[test]
fn jwt_parser_defaults_plan_type_when_missing() {
    let token = make_jwt(&json!({
        "email": "user@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct_min"
        }
    }));
    let claims = parse_jwt_claims(&token).unwrap();
    assert_eq!(claims.email, "user@example.com");
    assert_eq!(claims.chatgpt_account_id, "acct_min");
    assert_eq!(claims.plan_type, "free");
}

#[test]
fn oauth_exchange_errors_keep_upstream_fields_out_of_diagnostics() {
    let body = br#"{"error":{"code":"Synthetic-Code","message":"Synthetic-Verifier other private detail"}}"#;
    let err = super::classify_oauth_exchange_error(503, body);
    assert_eq!(
        err,
        VendorError::HttpStatus {
            status: 503,
            code: "oauth_http_503".to_owned(),
            message: "Codex token endpoint returned HTTP 503".to_owned(),
            retry_after_secs: None,
        }
    );
}

#[tokio::test]
async fn oauth_string_invalid_grant_without_description_triggers_quarantine() {
    let transport = MockTransport::with_responses(vec![
        Ok(CodexHttpResponse {
            status: 400,
            headers: Vec::new(),
            body: br#"{"error":"invalid_grant"}"#.to_vec(),
        }),
        Ok(CodexHttpResponse {
            status: 400,
            headers: Vec::new(),
            body: br#"{"error":"invalid_grant"}"#.to_vec(),
        }),
    ]);
    let adapter = CodexAdapter::new(transport);
    let account = make_account(r#"{"chatgpt_account_id":"acct_1"}"#);

    let refresh_err = adapter.refresh(&account).await.unwrap_err();
    assert!(matches!(
        refresh_err,
        VendorError::InvalidGrant { permanent: true, .. }
    ));
    assert!(matches!(
        classify_codex_vendor_error(&refresh_err),
        ErrorClassification::Quarantine { permanent: true, .. }
    ));

    let exchange_err = adapter
        .exchange_oauth(ExchangeOAuthReq {
            code: SecretString::new("code-1"),
            redirect_uri: "http://localhost:1455/auth/callback".to_owned(),
            pkce_verifier: SecretString::new("verifier-1"),
            state: "state-1".to_owned(),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        exchange_err,
        VendorError::InvalidGrant { permanent: true, .. }
    ));
}

#[tokio::test]
async fn exchange_oauth_rejects_empty_refresh_token_or_identity() {
    let valid_jwt = make_jwt(&json!({
        "email": "ok@example.com",
        "https://api.openai.com/auth": { "chatgpt_account_id": "acct_ok" }
    }));
    let empty_id_jwt = make_jwt(&json!({}));
    let transport = MockTransport::with_responses(vec![
        Ok(CodexHttpResponse {
            status: 200,
            headers: Vec::new(),
            body: serde_json::to_vec(&json!({
                "access_token": "acc-1",
                "refresh_token": "   ",
                "id_token": valid_jwt,
                "expires_in": 3600
            }))
            .unwrap(),
        }),
        Ok(CodexHttpResponse {
            status: 200,
            headers: Vec::new(),
            body: serde_json::to_vec(&json!({
                "access_token": "acc-2",
                "refresh_token": "ref-2",
                "id_token": empty_id_jwt,
                "expires_in": 3600
            }))
            .unwrap(),
        }),
    ]);
    let adapter = CodexAdapter::new(transport);

    let err1 = adapter
        .exchange_oauth(ExchangeOAuthReq {
            code: SecretString::new("c1"),
            redirect_uri: "http://localhost:1455/auth/callback".to_owned(),
            pkce_verifier: SecretString::new("v1"),
            state: "state-1".to_owned(),
        })
        .await
        .unwrap_err();
    assert_eq!(err1, VendorError::InvalidExchangeResponse("missing refresh_token"));

    let err2 = adapter
        .exchange_oauth(ExchangeOAuthReq {
            code: SecretString::new("c2"),
            redirect_uri: "http://localhost:1455/auth/callback".to_owned(),
            pkce_verifier: SecretString::new("v2"),
            state: "state-1".to_owned(),
        })
        .await
        .unwrap_err();
    assert_eq!(err2, VendorError::InvalidExchangeResponse("missing account identity"));
}

#[test]
fn debug_impls_redact_id_token_and_omit_response_body() {
    let meta = CodexMetadataUpdate {
        chatgpt_account_id: Some("acct_1".to_owned()),
        email: Some("a@example.com".to_owned()),
        plan_type: Some("pro".to_owned()),
        id_token: Some("eyJ-secret-jwt-token".to_owned()),
    };
    let meta_dbg = format!("{meta:?}");
    assert!(!meta_dbg.contains("eyJ-secret-jwt-token"));
    assert!(meta_dbg.contains("[REDACTED]"));

    let resp = CodexHttpResponse {
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: b"super-secret-token-in-body".to_vec(),
    };
    let resp_dbg = format!("{resp:?}");
    assert!(!resp_dbg.contains("super-secret-token-in-body"));
    assert!(resp_dbg.contains("body_len: 26"));
}

#[test]
fn codex_request_emits_tool_result_images_as_input_image_parts() {
    use crate::vendor::codex_request::build_codex_request_body;
    use nacho_contracts::llm::{ChatMessage, CompleteReq, ImageAttachment, ModelConfig, ToolCall};

    const PNG_1X1_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
    let img = ImageAttachment {
        id: "img_1".to_owned(),
        name: "shot.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 68,
        data_base64: PNG_1X1_B64.to_owned(),
    };
    let msg = |role: &str, content: &str, images, tool_calls, tool_call_id| ChatMessage {
        role: role.to_owned(),
        content: content.to_owned(),
        images,
        tool_calls,
        tool_call_id,
    };
    let req = CompleteReq {
        config: ModelConfig {
            provider: "codex".to_owned(),
            model: "gpt-5.2-codex".to_owned(),
            base_url: None,
            api_key: None,
            max_tokens: None,
            reasoning_effort: None,
            account_id: None,
        },
        messages: vec![
            msg("assistant", "", vec![], vec![ToolCall { id: "call_img".to_owned(), name: "code_exec".to_owned(), arguments: r#"{"code":"snap()"}"#.to_owned() }], None),
            msg("tool", r#"{"ok":true,"summary":"captured"}"#, vec![img], vec![], Some("call_img".to_owned())),
            msg("tool", "plain text", vec![], vec![], Some("call_plain".to_owned())),
        ],
        tools: Vec::new(),
        stream_session_id: None,
        headers: Default::default(),
    };
    let body = build_codex_request_body(&req);
    let input = body["input"].as_array().unwrap();
    assert_eq!(input[1]["type"], "function_call_output");
    assert_eq!(input[1]["call_id"], "call_img");
    let parts = input[1]["output"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["type"], "input_text");
    assert_eq!(parts[0]["text"], r#"{"ok":true,"summary":"captured"}"#);
    assert_eq!(parts[1]["type"], "input_image");
    assert_eq!(parts[1]["image_url"], format!("data:image/png;base64,{PNG_1X1_B64}"));
    assert_eq!(input[2]["output"], "plain text");
}

const RETRY_OK_SSE: &str = "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n";
const EARLY_ERROR_SSE: &str = "data: {\"type\":\"response.created\"}\n\ndata: {\"type\":\"error\",\"error\":{\"type\":\"server_error\",\"message\":\"boom\"}}\n\n";

fn http_reply(status: u16, body: &str) -> Result<CodexHttpResponse, VendorError> {
    Ok(CodexHttpResponse {
        status,
        headers: Vec::new(),
        body: body.as_bytes().to_vec(),
    })
}

async fn complete_with(
    replies: Vec<Result<CodexHttpResponse, VendorError>>,
) -> (
    Result<nacho_contracts::llm::CompleteRes, VendorError>,
    Vec<CodexHttpRequest>,
) {
    let transport = MockTransport::with_responses(replies);
    let adapter = CodexAdapter::new(Arc::clone(&transport) as Arc<dyn CodexTransport>);
    let account = make_account(r#"{"chatgpt_account_id":"acct_7"}"#);
    let res = adapter.complete(&account, sample_req()).await;
    (res, transport.take_requests())
}

#[tokio::test(start_paused = true)]
async fn transient_http_5xx_retries_once_after_backoff_with_same_identity() {
    let started = tokio::time::Instant::now();
    let (res, reqs) =
        complete_with(vec![http_reply(502, "{}"), http_reply(200, RETRY_OK_SSE)]).await;
    assert_eq!(res.unwrap().content, "ok");
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert_eq!(reqs.len(), 2);
    for req in &reqs {
        assert_eq!(req.header("Chatgpt-Account-Id"), Some("acct_7"));
        assert_eq!(req.header("Session-Id"), Some("sess-42"));
        assert_eq!(req.header("Authorization"), reqs[0].header("Authorization"));
    }
    assert_eq!(reqs[0].body, reqs[1].body);
}

#[tokio::test(start_paused = true)]
async fn transient_retry_is_capped_at_one_extra_attempt() {
    let (res, reqs) = complete_with(vec![
        http_reply(502, "{}"),
        http_reply(503, "{}"),
        http_reply(200, RETRY_OK_SSE),
    ])
    .await;
    assert!(matches!(
        res,
        Err(VendorError::HttpStatus { status: 503, ref code, .. }) if code == "http_503"
    ));
    assert_eq!(reqs.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn transient_retry_budget_survives_auth_refresh() {
    use nacho_kernel::{Payload, PluginInstance};

    let host = crate::test_support::TestHost::new().await;
    let transport = MockTransport::with_responses(vec![
        http_reply(502, "{}"),
        http_reply(401, "{}"),
        http_reply(200, r#"{"access_token":"renewed","expires_in":3600}"#),
        http_reply(503, "{}"),
        http_reply(200, RETRY_OK_SSE),
    ]);
    let adapter = Arc::new(CodexAdapter::new(transport.clone()));
    let plugin = host.plugin(vec![adapter]).await;
    crate::test_support::seed_account(&host, plugin.store(), "codex", Vendor::Codex, "a@test")
        .await;
    let mut req = sample_req();
    req.config.provider = "openai".to_owned();
    req.config.account_id = Some("codex".to_owned());
    let err = plugin
        .invoke_service(
            crate::SERVICE_NAME,
            "complete",
            Payload::json(&req).unwrap(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("http_503"), "{err}");
    let reqs = transport.take_requests();
    assert_eq!(reqs.len(), 4);
    assert_eq!(reqs[3].header("Authorization"), Some("Bearer renewed"));
}

#[tokio::test(start_paused = true)]
async fn stop_during_transient_backoff_does_not_send_a_retry() {
    let host = crate::test_support::TestHost::new().await;
    let transport =
        MockTransport::with_responses(vec![http_reply(502, "{}"), http_reply(200, RETRY_OK_SSE)]);
    let adapter = CodexAdapter::new(transport.clone()).with_stream_context(host.capture_context());
    let account = make_account("{}");
    let stop = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(transport.take_requests().len(), 1);
        host.storage.seed("loop_cancel", "sess-42", json!(true));
    };
    let (result, ()) = tokio::join!(adapter.complete(&account, sample_req()), stop);
    assert!(result.unwrap().content.is_empty());
    assert_eq!(transport.take_requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn early_sse_terminal_error_retries_once_then_succeeds() {
    let (res, reqs) = complete_with(vec![
        http_reply(200, EARLY_ERROR_SSE),
        http_reply(200, RETRY_OK_SSE),
    ])
    .await;
    assert_eq!(res.unwrap().content, "ok");
    assert_eq!(reqs.len(), 2);
    let (res, reqs) = complete_with(vec![
        http_reply(200, EARLY_ERROR_SSE),
        http_reply(200, EARLY_ERROR_SSE),
        http_reply(200, RETRY_OK_SSE),
    ])
    .await;
    assert!(matches!(
        res,
        Err(VendorError::HttpStatus { status: 502, .. })
    ));
    assert_eq!(reqs.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn sse_terminal_error_after_output_activity_is_not_replayed() {
    let error =
        "data: {\"type\":\"error\",\"error\":{\"type\":\"server_error\",\"message\":\"boom\"}}\n\n";
    let bodies = [
        format!(
            "data: {{\"type\":\"response.output_text.delta\",\"item_id\":\"m\",\"delta\":\"hi\"}}\n\n{error}"
        ),
        format!(
            "data: {{\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"hm\"}}\n\n{error}"
        ),
        format!(
            "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"f\"}}}}\n\n{error}"
        ),
        format!(
            "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"reasoning\"}}}}\n\n{error}"
        ),
    ];
    for body in bodies {
        let (res, reqs) =
            complete_with(vec![http_reply(200, &body), http_reply(200, RETRY_OK_SSE)]).await;
        assert!(matches!(
            res,
            Err(VendorError::HttpStatus { status: 502, .. })
        ));
        assert_eq!(reqs.len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn non_transient_failures_are_not_retried() {
    let capacity = r#"{"error":{"code":"model_at_capacity","message":"model is at capacity"}}"#;
    let quota = r#"{"error":{"type":"usage_limit_reached"}}"#;
    let cases = [
        http_reply(400, "{}"),
        http_reply(401, "{}"),
        http_reply(413, "{}"),
        http_reply(429, "{}"),
        http_reply(503, capacity),
        http_reply(500, quota),
        http_reply(200, "data: {\"type\":\"response.created\"}\n\n"),
        Err(VendorError::Network("reset".to_owned())),
    ];
    for first in cases {
        let (res, reqs) = complete_with(vec![first, http_reply(200, RETRY_OK_SSE)]).await;
        assert!(res.is_err());
        assert_eq!(reqs.len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn transient_retry_keeps_stream_truncation_fatal() {
    let (res, reqs) = complete_with(vec![
        http_reply(200, "data: {\"type\":\"response.cancelled\"}\n\n"),
        http_reply(200, RETRY_OK_SSE),
    ])
    .await;
    assert!(matches!(
        res,
        Err(VendorError::HttpStatus { ref code, .. }) if code == CODEX_STREAM_TRUNCATED_CODE
    ));
    assert_eq!(reqs.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn sse_capacity_and_quota_refusals_are_not_replayed() {
    let events = [
        json!({"type": "error", "code": "other", "error": "rate_limit_exceeded"}),
        json!({
            "type": "response.failed", "code": "model_at_capacity",
            "response": {"error": "rate_limit_exceeded"},
        }),
    ];
    for event in events {
        let body = format!("data: {event}\n\n");
        let (res, reqs) =
            complete_with(vec![http_reply(200, &body), http_reply(200, RETRY_OK_SSE)]).await;
        assert!(matches!(
            res,
            Err(VendorError::HttpStatus { status: 502, ref code, .. }) if code == "http_502"
        ));
        assert_eq!(reqs.len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn stop_just_before_the_retry_resend_does_not_send_a_retry() {
    let host = crate::test_support::TestHost::new().await;
    let transport =
        MockTransport::with_responses(vec![http_reply(502, "{}"), http_reply(200, RETRY_OK_SSE)]);
    let adapter = CodexAdapter::new(transport.clone()).with_stream_context(host.capture_context());
    let account = make_account("{}");
    let stop = async {
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert_eq!(transport.take_requests().len(), 1);
        host.storage.seed("loop_cancel", "sess-42", json!(true));
    };
    let (result, ()) = tokio::join!(adapter.complete(&account, sample_req()), stop);
    assert!(result.unwrap().content.is_empty());
    assert_eq!(transport.take_requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn sse_nontransient_or_unrecognized_terminal_errors_are_not_replayed() {
    let events = [
        json!({"type": "response.failed", "response": {"error": {
            "code": "invalid_prompt",
            "message": "The input exceeds the maximum number of tokens allowed: private detail",
        }}}),
        json!({"type": "response.failed", "response": {"error": {
            "code": "bio_policy", "message": "private detail",
        }}}),
        json!({"type": "error", "status_code": 503, "error": {"code": "bio_policy"}}),
        json!({"type": "error", "error": {"type": "server_error"}, "code": "model_at_capacity"}),
        json!({"type": "error", "error": {"type": "server_error", "code": "bio_policy"}}),
        json!({"type": "error", "error": {"message": "boom"}}),
    ];
    for event in events {
        let body = format!("data: {event}\n\n");
        let (res, reqs) =
            complete_with(vec![http_reply(200, &body), http_reply(200, RETRY_OK_SSE)]).await;
        assert!(res.is_err(), "{event}");
        assert_eq!(reqs.len(), 1, "{event}");
    }
}

#[tokio::test(start_paused = true)]
async fn flat_sse_server_error_frame_retries_once_then_succeeds() {
    let flat = "data: {\"type\":\"error\",\"code\":\"server_error\",\"message\":\"boom\"}\n\n";
    let (res, reqs) =
        complete_with(vec![http_reply(200, flat), http_reply(200, RETRY_OK_SSE)]).await;
    assert_eq!(res.unwrap().content, "ok");
    assert_eq!(reqs.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn quota_service_text_on_a_real_503_recovers_on_retry() {
    let (res, reqs) = complete_with(vec![
        http_reply(503, "quota service temporarily unavailable"),
        http_reply(200, RETRY_OK_SSE),
    ])
    .await;
    assert_eq!(res.unwrap().content, "ok");
    assert_eq!(reqs.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn structured_server_error_503_with_capacity_text_cools_down_without_retry() {
    let body = r#"{"error":{"type":"server_error","message":"model is at capacity"}}"#;
    let (res, reqs) =
        complete_with(vec![http_reply(503, body), http_reply(200, RETRY_OK_SSE)]).await;
    let err = res.unwrap_err();
    assert!(matches!(err, VendorError::HttpStatus { status: 429, .. }));
    assert!(matches!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Cooldown { model_scoped: true, .. }
    ));
    assert_eq!(reqs.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn structured_context_refusal_on_a_5xx_is_not_retried() {
    let context = r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#;
    let (res, reqs) =
        complete_with(vec![http_reply(500, context), http_reply(200, RETRY_OK_SSE)]).await;
    assert!(matches!(
        res,
        Err(VendorError::HttpStatus { ref code, .. }) if code == "context_too_large"
    ));
    assert_eq!(reqs.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn plain_503_mentioning_context_retries_once_and_keeps_its_diagnostic() {
    let text = "gateway could not load request context";
    let (res, reqs) =
        complete_with(vec![http_reply(503, text), http_reply(200, RETRY_OK_SSE)]).await;
    assert_eq!(res.unwrap().content, "ok");
    assert_eq!(reqs.len(), 2);
    let (res, reqs) = complete_with(vec![
        http_reply(503, text),
        http_reply(503, text),
        http_reply(200, RETRY_OK_SSE),
    ])
    .await;
    assert!(matches!(
        res,
        Err(VendorError::HttpStatus { ref code, .. }) if code == "context_too_large"
    ));
    assert_eq!(reqs.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn nested_server_error_frame_with_capacity_text_is_not_replayed() {
    let body = "data: {\"type\":\"error\",\"error\":{\"type\":\"server_error\",\"message\":\"model is at capacity\"}}\n\n";
    let (res, reqs) =
        complete_with(vec![http_reply(200, body), http_reply(200, RETRY_OK_SSE)]).await;
    assert!(matches!(
        res,
        Err(VendorError::HttpStatus { status: 429, .. })
    ));
    assert_eq!(reqs.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn conflicting_sse_status_evidence_is_not_replayed() {
    let body = "data: {\"type\":\"error\",\"status_code\":429,\"error\":{\"status\":503,\"type\":\"server_error\"}}\n\n";
    let (res, reqs) =
        complete_with(vec![http_reply(200, body), http_reply(200, RETRY_OK_SSE)]).await;
    assert!(matches!(
        res,
        Err(VendorError::HttpStatus { status: 503, ref code, .. }) if code == "http_503"
    ));
    assert_eq!(reqs.len(), 1);
}
