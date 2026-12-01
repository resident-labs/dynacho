use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nacho_contracts::llm::{ChatMessage, CompleteReq, ImageAttachment, ModelConfig, ToolDef};
use nacho_kernel::BoxFuture;
use serde_json::{Value, json};

use crate::http_client::{
    HttpClientError, HttpRequest, HttpResponse, HttpTransport, RedirectMode, USAGE_MAX_BODY_BYTES,
    claude_tls_options,
};
use crate::store::{AccountRecord, AccountState, SecretString, TokenGrant, Vendor};
use crate::vendor::claude::{
    CLAUDE_LOW_CREDIT_COOLDOWN_SECS, ClaudeAdapter, ClaudeVendorMeta, ToolAliasStore,
    alias_tool_name, apply_cache_control_rules, apply_tool_aliasing, build_claude_headers,
    build_messages_payload, classify_claude_error, compute_fingerprint, generate_billing_header,
    is_valid_device_id, parse_claude_usage_response, parse_rfc3339_unix, sign_anthropic_messages_body,
    unalias_tool_name, xxh64,
};
use crate::vendor::claude_stream::parse_claude_sse_response;
use crate::vendor::{ErrorClassification, VendorAdapter, VendorError};

struct QueueTransport {
    requests: Mutex<Vec<HttpRequest>>,
    responses: Mutex<VecDeque<Result<HttpResponse, HttpClientError>>>,
}

impl QueueTransport {
    fn new(responses: Vec<Result<HttpResponse, HttpClientError>>) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into_iter().collect()),
        }
    }

    fn taken_requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpTransport for QueueTransport {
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
            .unwrap_or_else(|| Err(HttpClientError::Transport("empty mock queue".to_owned())));
        Box::pin(async move { next })
    }
}

fn sample_account() -> AccountRecord {
    AccountRecord {
        id: "claude-acc-1".to_owned(),
        created_at: 1,
        vendor: Vendor::Claude,
        label: "aria".to_owned(),
        identity: "aria@example.com".to_owned(),
        state: AccountState::Active,
        grant: TokenGrant {
            access_token: SecretString::new("sk-ant-oat01-secret-access"),
            refresh_token: SecretString::new("sk-ant-ort01-secret-refresh"),
            expires_at: 9_000_000_000,
        },
        vendor_meta_json: "{}".to_owned(),
        quarantine_reason: None,
        updated_at: 1_000,
    }
}

fn sample_req(model: &str, messages: Vec<ChatMessage>, tools: Vec<ToolDef>) -> CompleteReq {
    CompleteReq {
        config: ModelConfig {
            provider: "service.dyna_model_pool".to_owned(),
            model: model.to_owned(),
            base_url: None,
            api_key: None,
            max_tokens: Some(4096),
            reasoning_effort: None,
        },
        messages,
        tools,
        stream_session_id: Some("thread-1".to_owned()),
        headers: Default::default(),
    }
}

fn msg(role: &str, content: &str) -> ChatMessage {
    ChatMessage {
        role: role.to_owned(),
        content: content.to_owned(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    }
}

#[test]
fn http_client_tls_options_and_ordered_header_redaction() {
    let _tls = claude_tls_options();
    let headers = build_claude_headers("secret-bearer-token", "sess-1", false, "req-1");
    let debug = format!("{headers:?}");
    assert!(!debug.contains("secret-bearer-token"));
    assert!(debug.contains("[REDACTED]"));

    let names: Vec<&str> = headers.entries().iter().map(|(k, _)| k.as_str()).collect();
    assert!(names.contains(&"X-Stainless-OS"));
    assert!(names.contains(&"anthropic-beta"));
    assert!(names.contains(&"anthropic-version"));
    assert!(names.contains(&"x-app"));
    assert!(names.contains(&"x-client-request-id"));
    assert!(names.contains(&"anthropic-dangerous-direct-browser-access"));
    let (hmap, _orig) = headers.to_wreq_headers().unwrap();
    assert_eq!(hmap.get("x-app").unwrap(), "cli");
}

#[test]
fn xxh64_and_cch_signing_are_deterministic_and_model_invariant() {
    assert_eq!(xxh64(b"", 0), 0xef46_db37_51d8_e999);
    let fp = compute_fingerprint("hello world from dyna model pool", "2.1.321");
    assert_eq!(fp.len(), 3);
    let billing = generate_billing_header("2.1.321", "hello world from dyna model pool", "cli");
    assert!(billing.starts_with("x-anthropic-billing-header: cc_version=2.1.321."));
    assert!(billing.contains("cch=00000;"));

    let body_a = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4",
        "max_tokens": 1024,
        "system": [{ "type": "text", "text": billing }],
        "messages": [{ "role": "user", "content": "hi" }],
    }))
    .unwrap();
    let body_b = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 8192,
        "system": [{ "type": "text", "text": billing }],
        "messages": [{ "role": "user", "content": "hi" }],
    }))
    .unwrap();

    let signed_a = sign_anthropic_messages_body(&body_a).unwrap();
    let signed_b = sign_anthropic_messages_body(&body_b).unwrap();
    let text_a = String::from_utf8(signed_a.clone()).unwrap();
    let text_b = String::from_utf8(signed_b).unwrap();
    assert!(!text_a.contains("cch=00000;"));
    let cch_a = text_a.split("cch=").nth(1).unwrap().get(..5).unwrap();
    let cch_b = text_b.split("cch=").nth(1).unwrap().get(..5).unwrap();
    assert_eq!(cch_a, cch_b);
    assert_eq!(sign_anthropic_messages_body(&signed_a).unwrap(), signed_a);
}

#[test]
fn tool_aliasing_unaliasing_and_dropped_prefix_recovery() {
    let store = ToolAliasStore::default();
    let mut payload = json!({
        "tools": [
            { "name": "read_file", "description": "read", "input_schema": {} },
            { "name": "mcp__github__list", "description": "gh", "input_schema": {} }
        ],
        "tool_choice": { "type": "tool", "name": "read_file" },
        "messages": []
    });
    assert_eq!(alias_tool_name("read_file"), "mcp__dyna__read_file");
    assert_eq!(alias_tool_name("mcp__github__list"), "mcp__github__list");

    let rev = apply_tool_aliasing(&mut payload, Some("thread-9"), &store);
    assert_eq!(payload["tools"][0]["name"], "mcp__dyna__read_file");
    assert_eq!(payload["tools"][1]["name"], "mcp__github__list");
    assert_eq!(payload["tool_choice"]["name"], "mcp__dyna__read_file");
    assert_eq!(unalias_tool_name("mcp__dyna__read_file", &rev), "read_file");
    assert_eq!(unalias_tool_name("read_file", &rev), "read_file");
    assert!(store.load("thread-9").is_some());

    let sse = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-4\"}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"mcp__dyna__read_file\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let restored = parse_claude_sse_response(sse.as_bytes(), &rev).unwrap();
    assert_eq!(restored.tool_calls[0].name, "read_file");
}

#[test]
fn cache_control_1h_upgrade_4_block_limit_and_ttl_order() {
    let mut payload = json!({
        "tools": [
            { "name": "t1", "cache_control": { "type": "ephemeral", "ttl": "5m" } },
            { "name": "t2", "cache_control": { "type": "ephemeral" } }
        ],
        "system": [
            { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.321.abc; cc_entrypoint=cli; cch=00000;" },
            { "type": "text", "text": "sys-a", "cache_control": { "type": "ephemeral" } },
            { "type": "text", "text": "sys-b", "cache_control": { "type": "ephemeral" } }
        ],
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "m1", "cache_control": { "type": "ephemeral" } }] },
            { "role": "user", "content": [{ "type": "text", "text": "m2", "cache_control": { "type": "ephemeral" } }] }
        ]
    });
    apply_cache_control_rules(&mut payload, true);
    let count = count_cache_controls(&payload);
    assert_eq!(count, 4);
    assert_eq!(payload["system"][0].get("cache_control"), None);
    assert_eq!(payload["messages"][1]["content"][0]["cache_control"]["ttl"], "1h");
}

fn count_cache_controls(payload: &Value) -> usize {
    let mut n = 0;
    for key in ["tools", "system"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            n += arr.iter().filter(|v| v.get("cache_control").is_some()).count();
        }
    }
    if let Some(msgs) = payload.get("messages").and_then(Value::as_array) {
        for m in msgs {
            if let Some(arr) = m.get("content").and_then(Value::as_array) {
                n += arr.iter().filter(|v| v.get("cache_control").is_some()).count();
            }
        }
    }
    n
}

#[test]
fn mid_session_system_placement_preserves_late_system_on_opus_5_5() {
    let messages = vec![
        msg("system", "top-system"),
        msg("user", "first turn"),
        msg("system", "late reminder"),
        msg("user", "second turn"),
    ];
    let (opus_body, opus_mid) = build_messages_payload(
        &sample_req("claude-opus-5-5", messages.clone(), Vec::new()),
        "d",
        "a",
        "s",
    );
    assert!(opus_mid);
    assert_eq!(opus_body["messages"][1]["role"], "system");
    assert_eq!(opus_body["messages"][1]["content"], "late reminder");

    let (sonnet4_body, sonnet4_mid) = build_messages_payload(
        &sample_req("claude-sonnet-4", messages, Vec::new()),
        "d",
        "a",
        "s",
    );
    assert!(!sonnet4_mid);
    assert_eq!(sonnet4_body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        sonnet4_body["messages"][0]["content"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(sonnet4_body["system"].as_array().unwrap().len(), 3);
}

#[test]
fn claude_error_classification_and_truncated_sse_502() {
    let fable_429 = VendorError::HttpStatus {
        status: 429,
        code: "fable_model_rate_limit".to_owned(),
        message: "rate limited".to_owned(),
        retry_after_secs: Some(45),
    };
    assert_eq!(
        classify_claude_error(&fable_429),
        ErrorClassification::QuotaRefusal {
            retry_after: Some(Duration::from_secs(45)),
            model_scoped: true,
        }
    );

    let low_credit = VendorError::HttpStatus {
        status: 400,
        code: "invalid_request_error".to_owned(),
        message: "Your credit balance is too low to access the Anthropic API.".to_owned(),
        retry_after_secs: None,
    };
    assert_eq!(
        classify_claude_error(&low_credit),
        ErrorClassification::Cooldown {
            duration: Duration::from_secs(CLAUDE_LOW_CREDIT_COOLDOWN_SECS),
            model_scoped: false,
        }
    );

    let expired = VendorError::InvalidGrant {
        permanent: true,
        message: "refresh_token_expired".to_owned(),
    };
    assert!(matches!(
        classify_claude_error(&expired),
        ErrorClassification::Quarantine { permanent: true, .. }
    ));

    let truncated_sse = b"data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"claude-sonnet-4\"}}\n\n";
    let err = parse_claude_sse_response(truncated_sse, &HashMap::new()).unwrap_err();
    assert!(matches!(
        err,
        VendorError::HttpStatus {
            status: 502,
            ref code,
            ..
        } if code == "stream_truncated"
    ));
    assert_eq!(classify_claude_error(&err), ErrorClassification::Fatal);
}

#[test]
fn normalized_quota_reader_preserves_five_hour_and_seven_day_oauth_apps() {
    let raw = br#"{
        "limits": [
            { "kind": "weekly_all", "utilization": 80.0, "resets_at": "2026-12-05T00:00:00Z" }
        ],
        "five_hour": { "utilization": 22.5, "resets_at": "2026-11-30T10:00:00Z" },
        "seven_day_oauth_apps": { "utilization": 41.0, "resets_at": "2026-12-04T12:00:00Z" }
    }"#;
    let reading = parse_claude_usage_response(raw, 1_796_000_000).unwrap();
    assert_eq!(reading.windows.len(), 2);
    assert_eq!(reading.windows[0].window_secs, 18_000);
    assert_eq!(reading.windows[0].used_percent, 22.5);
    assert_eq!(reading.windows[1].window_secs, 604_800);
    assert_eq!(reading.windows[1].used_percent, 41.0);
    assert_eq!(
        reading.windows[1].reset_at,
        parse_rfc3339_unix("2026-12-04T12:00:00Z")
    );
}

#[tokio::test]
async fn adapter_complete_usage_and_profile_wire_contracts() {
    let transport = Arc::new(QueueTransport::new(vec![
        Ok(HttpResponse {
            status: 200,
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: serde_json::to_vec(&json!({
                "id": "msg_1",
                "model": "claude-sonnet-4",
                "stop_reason": "tool_use",
                "content": [
                    { "type": "text", "text": "calling tool" },
                    { "type": "tool_use", "id": "tu_1", "name": "mcp__dyna__read_file", "input": {"path": "a.rs"} }
                ],
                "usage": { "input_tokens": 10, "output_tokens": 5 }
            }))
            .unwrap(),
        }),
        Ok(HttpResponse {
            status: 200,
            headers: Vec::new(),
            body: br#"{"five_hour":{"utilization":15.0,"resets_at":"2026-11-30T10:00:00Z"}}"#
                .to_vec(),
        }),
    ]));
    let adapter = ClaudeAdapter::with_transport(Arc::clone(&transport) as Arc<dyn HttpTransport>);
    let account = sample_account();
    let req = sample_req(
        "claude-sonnet-4",
        vec![msg("user", "hello world from dyna model pool")],
        vec![ToolDef {
            name: "read_file".to_owned(),
            description: "read".to_owned(),
            parameters: json!({"type": "object"}),
        }],
    );

    let res = adapter.complete(&account, req).await.unwrap();
    assert_eq!(res.content, "calling tool");
    assert_eq!(res.tool_calls.len(), 1);
    assert_eq!(res.tool_calls[0].name, "read_file");

    let reading = adapter.fetch_usage(&account).await.unwrap();
    assert_eq!(reading.windows.len(), 1);
    let sent = transport.taken_requests();
    assert_eq!(sent[1].redirect, RedirectMode::None);
    assert_eq!(sent[1].max_body_bytes, USAGE_MAX_BODY_BYTES);

    let mut meta = ClaudeVendorMeta::default();
    let dev = meta.ensure_device_id("aria@example.com");
    assert!(is_valid_device_id(&dev));
}

#[test]
fn images_adjacent_user_merge_response_debug_device_pool_and_tz_offsets() {
    let mut user_with_img = msg("user", "describe");
    user_with_img.images.push(ImageAttachment {
        id: "img1".to_owned(),
        name: "a.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 4,
        data_base64: "AAAA".to_owned(),
    });
    let tool_msg = ChatMessage {
        role: "tool".to_owned(),
        content: "tool-out".to_owned(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: Some("tu_1".to_owned()),
    };
    let (body, _) = build_messages_payload(
        &sample_req("claude-sonnet-4", vec![tool_msg, user_with_img], Vec::new()),
        "d",
        "a",
        "s",
    );
    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    let blocks = msgs[0]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["source"]["media_type"], "image/png");

    let resp = HttpResponse {
        status: 200,
        headers: vec![("Set-Cookie".to_owned(), "sid=supersecret".to_owned())],
        body: b"raw-secret-response-body".to_vec(),
    };
    let dbg = format!("{resp:?}");
    assert!(!dbg.contains("supersecret"));
    assert!(!dbg.contains("raw-secret-response-body"));

    let id1 = "a".repeat(64);
    let id2 = "b".repeat(64);
    let mut meta = ClaudeVendorMeta {
        claude_device_ids: vec![id1.clone(), id2.clone()],
        ..ClaudeVendorMeta::default()
    };
    assert_eq!(meta.ensure_device_id("seed"), id1);
    assert_eq!(meta.claude_device_ids, vec![id1, id2]);

    assert_eq!(
        parse_rfc3339_unix("2026-12-04T12:00:00+02:30"),
        parse_rfc3339_unix("2026-12-04T12:00:00+0230")
    );
}
