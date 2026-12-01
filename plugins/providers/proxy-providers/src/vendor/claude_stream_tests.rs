use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use futures_util::stream;
use nacho_contracts::topics;
use nacho_kernel::{BoxFuture, Payload};
use serde_json::{Value, json};

use crate::SERVICE_NAME;
use crate::context_cell::ContextCell;
use crate::http_client::{
    BodyStream, HttpClientError, HttpRequest, HttpResponse, HttpStreamResponse, HttpTransport,
};
use crate::store::Vendor;
use crate::stream_draft::{STREAM_NS, StreamDraft};
use crate::test_support::{
    KernelLog, TestHost, complete_req, pool_with_account, stream_puts, stream_updates,
};
use crate::vendor::claude::{ClaudeAdapter, classify_claude_error};
use crate::vendor::claude_stream::{ClaudeSseStream, parse_claude_sse_response, read_response};
use crate::vendor::{ErrorClassification, VendorError};

struct ChunkTransport {
    requests: Mutex<Vec<HttpRequest>>,
    chunks: Mutex<VecDeque<Vec<u8>>>,
    status: u16,
    headers: Vec<(String, String)>,
}

impl ChunkTransport {
    fn new(status: u16, headers: Vec<(String, String)>, chunks: Vec<Vec<u8>>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            chunks: Mutex::new(chunks.into_iter().collect()),
            status,
            headers,
        })
    }

    fn sse(chunks: Vec<Vec<u8>>) -> Arc<Self> {
        Self::new(
            200,
            vec![("content-type".to_owned(), "text/event-stream".to_owned())],
            chunks,
        )
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpTransport for ChunkTransport {
    fn send<'a>(
        &'a self,
        req: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpClientError>> {
        self.requests.lock().unwrap().push(req);
        Box::pin(async {
            Err(HttpClientError::Transport(
                "non-streaming request in a streaming test".to_owned(),
            ))
        })
    }

    fn send_stream<'a>(
        &'a self,
        req: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpStreamResponse, HttpClientError>> {
        self.requests.lock().unwrap().push(req);
        let chunks: Vec<Vec<u8>> = self.chunks.lock().unwrap().drain(..).collect();
        let body = stream::iter(chunks.into_iter().map(Ok::<Vec<u8>, HttpClientError>));
        Box::pin(async move {
            Ok(HttpStreamResponse {
                status: self.status,
                headers: self.headers.clone(),
                body: Box::pin(body),
            })
        })
    }
}

const MESSAGE_START: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",",
    "\"model\":\"claude-sonnet-4\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,",
    "\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n",
);

const TEXT_STREAM: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n",
    "event: content_block_start\n",
    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: ping\n",
    "data: {\"type\":\"ping\"}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Héllo 🌍\"}}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"!\"}}\n\n",
    "event: content_block_stop\n",
    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\n",
    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":15}}\n\n",
    "event: message_stop\n",
    "data: {\"type\":\"message_stop\"}",
);

const THINKING_THEN_TEXT: &str = concat!(
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"model\":\"claude-opus-5-5\",\"usage\":{\"input_tokens\":40,\"output_tokens\":1}}}\n\n",
    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Let me think\"}}\n\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"abc\"}}\n\n",
    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Answer\"}}\n\n",
    "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":12}}\n\n",
    "data: {\"type\":\"message_stop\"}\n\n",
);

const TOOL_USE_STREAM: &str = concat!(
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_3\",\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":9,\"output_tokens\":1}}}\n\n",
    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"mcp__dyna__read_file\",\"input\":{}}}\n\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\" \\\"a.rs\\\"}\"}}\n\n",
    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":7}}\n\n",
    "data: {\"type\":\"message_stop\"}\n\n",
);

fn split_inside_bytes(raw: &str, cuts: &[usize]) -> Vec<Vec<u8>> {
    let bytes = raw.as_bytes();
    let mut chunks = Vec::new();
    let mut start = 0;
    for &cut in cuts {
        chunks.push(bytes[start..cut].to_vec());
        start = cut;
    }
    chunks.push(bytes[start..].to_vec());
    chunks
}

fn feed(
    raw: &str,
    cuts: &[usize],
    reverse_map: HashMap<String, String>,
) -> (
    Vec<String>,
    Result<nacho_contracts::llm::CompleteRes, VendorError>,
) {
    let mut stream = ClaudeSseStream::new(reverse_map);
    let mut deltas = Vec::new();
    for chunk in split_inside_bytes(raw, cuts) {
        match stream.push_chunk(&chunk) {
            Ok(delta) => deltas.push(delta),
            Err(err) => return (deltas, Err(err)),
        }
    }
    (deltas, stream.finish())
}

#[test]
fn text_stream_split_mid_line_and_mid_char_reassembles_content_and_usage() {
    let emoji = TEXT_STREAM.find("🌍").unwrap();
    let (deltas, res) = feed(
        TEXT_STREAM,
        &[9, emoji + 2, TEXT_STREAM.len() - 7],
        HashMap::new(),
    );
    let res = res.unwrap();
    assert_eq!(deltas.concat(), "Héllo 🌍!");
    assert_eq!(res.content, "Héllo 🌍!");
    assert_eq!(res.finish_reason, "end_turn");
    assert!(res.tool_calls.is_empty());
    let usage = res.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 25);
    assert_eq!(usage.completion_tokens, 15);
    let whole = parse_claude_sse_response(TEXT_STREAM.as_bytes(), &HashMap::new()).unwrap();
    assert_eq!(whole.content, res.content);
    assert_eq!(whole.usage.unwrap().completion_tokens, 15);
}

#[test]
fn thinking_deltas_stay_out_of_the_draft_and_content() {
    let (deltas, res) = feed(THINKING_THEN_TEXT, &[20, 180, 181, 400], HashMap::new());
    let res = res.unwrap();
    assert_eq!(deltas.concat(), "Answer");
    assert_eq!(res.content, "Answer");
    assert_eq!(res.finish_reason, "end_turn");
    assert_eq!(res.usage.unwrap().completion_tokens, 12);
}

#[test]
fn tool_use_with_split_json_input_is_unaliased_and_keeps_stop_reason() {
    let reverse_map = HashMap::from([("mcp__dyna__read_file".to_owned(), "read_file".to_owned())]);
    let cut = TOOL_USE_STREAM.find("partial_json").unwrap() + 30;
    let (deltas, res) = feed(TOOL_USE_STREAM, &[cut, cut + 40], reverse_map);
    let res = res.unwrap();
    assert!(deltas.concat().is_empty());
    assert_eq!(res.content, "");
    assert_eq!(res.finish_reason, "tool_use");
    assert_eq!(res.tool_calls.len(), 1);
    assert_eq!(res.tool_calls[0].id, "toolu_1");
    assert_eq!(res.tool_calls[0].name, "read_file");
    assert_eq!(res.tool_calls[0].arguments, r#"{"path": "a.rs"}"#);
    assert_eq!(res.usage.unwrap().completion_tokens, 7);
}

fn error_event(err_type: &str, message: &str) -> String {
    format!(
        "{MESSAGE_START}data: {{\"type\":\"error\",\"error\":{{\"type\":\"{err_type}\",\"message\":\"{message}\"}}}}\n\n"
    )
}

fn stream_error(stream: &str) -> VendorError {
    feed(stream, &[15], HashMap::new()).1.unwrap_err()
}

#[test]
fn overloaded_error_event_is_a_529_transient() {
    let err = stream_error(&error_event("overloaded_error", "Overloaded"));
    assert_eq!(
        err,
        VendorError::HttpStatus {
            status: 529,
            code: "overloaded_error".to_owned(),
            message: "Overloaded".to_owned(),
            retry_after_secs: None,
        }
    );
    assert_eq!(classify_claude_error(&err), ErrorClassification::Transient);
}

#[test]
fn rate_limit_error_event_is_a_429_quota_refusal() {
    let err = stream_error(&error_event("rate_limit_error", "slow down"));
    assert_eq!(
        err,
        VendorError::HttpStatus {
            status: 429,
            code: "rate_limit_error".to_owned(),
            message: "slow down".to_owned(),
            retry_after_secs: None,
        }
    );
    assert_eq!(
        classify_claude_error(&err),
        ErrorClassification::QuotaRefusal {
            retry_after: None,
            model_scoped: false,
        }
    );
}

#[test]
fn api_error_event_is_a_500_transient() {
    let err = stream_error(&error_event("api_error", "internal"));
    assert_eq!(
        err,
        VendorError::HttpStatus {
            status: 500,
            code: "api_error".to_owned(),
            message: "internal".to_owned(),
            retry_after_secs: None,
        }
    );
    assert_eq!(classify_claude_error(&err), ErrorClassification::Transient);
}

#[test]
fn other_error_events_and_streams_without_message_stop_stay_stream_truncated() {
    let err = stream_error(&error_event("permission_error", "nope"));
    assert_eq!(
        err,
        VendorError::HttpStatus {
            status: 502,
            code: "stream_truncated".to_owned(),
            message: "nope".to_owned(),
            retry_after_secs: None,
        }
    );
    assert_eq!(classify_claude_error(&err), ErrorClassification::Fatal);

    let (_, truncated) = feed(MESSAGE_START, &[], HashMap::new());
    let truncated = truncated.unwrap_err();
    assert!(matches!(
        truncated,
        VendorError::HttpStatus { status: 502, ref message, .. } if message.contains("message_stop")
    ));
}

#[tokio::test]
async fn non_sse_and_error_responses_collect_the_body_as_before() {
    let detached = ContextCell::new();
    let mut draft = StreamDraft::new(&detached, Some("sess-json"));
    let json_body = serde_json::to_vec(&json!({
        "id": "msg_1",
        "stop_reason": "tool_use",
        "content": [
            { "type": "text", "text": "calling tool" },
            { "type": "tool_use", "id": "tu_1", "name": "read_file", "input": { "path": "a.rs" } }
        ],
        "usage": { "input_tokens": 10, "output_tokens": 5 }
    }))
    .unwrap();
    let body: BodyStream<HttpClientError> = Box::pin(stream::once(async move {
        Ok::<Vec<u8>, HttpClientError>(json_body)
    }));
    let resp = HttpStreamResponse {
        status: 200,
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        body,
    };
    let res = read_response(resp, "claude-sonnet-4", &HashMap::new(), &mut draft)
        .await
        .unwrap();
    assert_eq!(res.content, "calling tool");
    assert_eq!(res.tool_calls[0].name, "read_file");
    assert_eq!(res.finish_reason, "tool_use");

    let err_body =
        br#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#.to_vec();
    let body: BodyStream<HttpClientError> = Box::pin(stream::once(async move { Ok(err_body) }));
    let resp = HttpStreamResponse {
        status: 429,
        headers: vec![("retry-after".to_owned(), "30".to_owned())],
        body,
    };
    let err = read_response(resp, "claude-sonnet-4", &HashMap::new(), &mut draft)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        VendorError::HttpStatus {
            status: 429,
            code: "rate_limit_error".to_owned(),
            message: "slow down".to_owned(),
            retry_after_secs: Some(30),
        }
    );
}

#[tokio::test]
async fn adapter_streams_the_draft_through_the_pool_and_asks_upstream_to_stream() {
    let log = Arc::new(KernelLog::default());
    let host = TestHost::with_log(&log).await;
    let kernel = host.kernel.clone();
    let plugin = pool_with_account(&host, Vendor::Claude, Vec::new()).await;
    let emoji = TEXT_STREAM.find("🌍").unwrap();
    let transport = ChunkTransport::sse(split_inside_bytes(
        TEXT_STREAM,
        &[9, emoji + 2, TEXT_STREAM.len() - 7],
    ));
    let claude = ClaudeAdapter::with_transport(Arc::clone(&transport) as Arc<dyn HttpTransport>)
        .with_stream_context(plugin.context_cell().clone());
    plugin.register_vendor(Arc::new(claude)).unwrap();

    let res: Value = kernel
        .call_service(
            SERVICE_NAME,
            "complete",
            Payload::json(&complete_req("anthropic", "claude-sonnet-4", "sess-live")).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(res["content"], "Héllo 🌍!");
    assert_eq!(res["finish_reason"], "end_turn");

    let sent = transport.requests();
    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["stream"], true);
    assert!(sent[0].url.ends_with("/v1/messages?beta=true"));

    let puts = stream_puts(&log);
    assert!(!puts.is_empty());
    assert!(puts.len() <= 4);
    for (namespace, key, value) in &puts {
        assert_eq!(namespace.as_str(), STREAM_NS);
        assert_eq!(key, "sess-live");
        assert!("Héllo 🌍!".starts_with(value.as_str().unwrap()));
    }
    assert_eq!(puts.last().unwrap().2, json!("Héllo 🌍!"));

    let deltas = log.events_on(topics::AGENT_DELTA);
    assert_eq!(deltas.len(), puts.len());
    let joined: String = deltas
        .iter()
        .map(|event| event["delta"].as_str().unwrap())
        .collect();
    assert_eq!(joined, "Héllo 🌍!");
    for (event, (_, _, value)) in deltas.iter().zip(&puts) {
        assert_eq!(event["session_id"], "sess-live");
        assert_eq!(event["text"], *value);
    }
    let updates = stream_updates(&log);
    assert_eq!(updates.len(), deltas.len());
    assert!(
        updates
            .iter()
            .all(|event| event == &json!({ "kind": "stream", "session_id": "sess-live" }))
    );
}
