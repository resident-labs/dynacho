use std::future::pending;
use std::sync::{Arc, Mutex};

use futures_util::stream;
use nacho_contracts::topics;
use nacho_kernel::{BoxFuture, Payload};
use serde_json::{Value, json};

use crate::SERVICE_NAME;
use crate::http_client::BodyStream;
use crate::stop_watch::StopWatch;
use crate::store::{AccountRecord, AccountState, SecretString, TokenGrant, Vendor};
use crate::stream_draft::{STREAM_NS, StreamDraft};
use crate::test_support::{
    KernelLog, TestHost, complete_req, pool_with_account, stream_puts, stream_updates,
};
use crate::vendor::VendorError;
use crate::vendor::codex::{
    CodexAdapter, CodexHttpRequest, CodexHttpResponse, CodexHttpStreamResponse, CodexTransport,
    classify_codex_vendor_error,
};
use crate::vendor::codex_stream::{CodexSseStream, parse_codex_sse_response, read_response};
use crate::vendor::{ErrorClassification, VendorAdapter};

struct QueueTransport {
    requests: Mutex<Vec<CodexHttpRequest>>,
    responses: Mutex<Vec<CodexHttpResponse>>,
}

impl QueueTransport {
    fn with_response(response: CodexHttpResponse) -> Arc<Self> {
        Self::with_responses(vec![response])
    }

    fn with_responses(responses: Vec<CodexHttpResponse>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses),
        })
    }

    fn requests(&self) -> Vec<CodexHttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl CodexTransport for QueueTransport {
    fn execute<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpResponse, VendorError>> {
        self.requests.lock().unwrap().push(req);
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop()
            .ok_or_else(|| VendorError::Other("unexpected extra request".to_owned()));
        Box::pin(async move { next })
    }
}

fn sse_response(status: u16, body: &str) -> CodexHttpResponse {
    CodexHttpResponse {
        status,
        headers: vec![("content-type".to_owned(), "text/event-stream".to_owned())],
        body: body.as_bytes().to_vec(),
    }
}

fn account() -> AccountRecord {
    AccountRecord {
        id: "acc-codex-stream".to_owned(),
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
        vendor_meta_json: "{}".to_owned(),
        quarantine_reason: None,
        updated_at: 1_700_000_000,
    }
}

const TEXT_STREAM: &str = concat!(
    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
    "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\"}}\n\n",
    "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"delta\":\"Héllo \"}\n\n",
    "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"delta\":\"🌍!\"}\n\n",
    "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Héllo 🌍!\"}]}}\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[{\"id\":\"msg_1\",\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Héllo 🌍!\"}]}],\"usage\":{\"input_tokens\":12,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":4}}}}\n\n",
);

const REASONING_THEN_TEXT: &str = concat!(
    "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\"}}\n\n",
    "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"output_index\":0,\"delta\":\"Thinking hard\"}\n\n",
    "data: {\"type\":\"response.reasoning_text.delta\",\"item_id\":\"rs_1\",\"output_index\":0,\"delta\":\"still thinking\"}\n\n",
    "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":1,\"delta\":\"Answer\"}\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Thinking hard\"}]},{\"id\":\"msg_1\",\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Answer\"}]}],\"usage\":{\"input_tokens\":30,\"output_tokens\":9}}}\n\n",
);

const TOOL_CALL_STREAM: &str = concat!(
    "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"read_file\"}}\n\n",
    "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":0,\"delta\":\"{\\\"path\\\":\"}\n\n",
    "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":0,\"delta\":\" \\\"a.rs\\\"}\"}\n\n",
    "data: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_1\",\"output_index\":0,\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}],\"usage\":{\"input_tokens\":20,\"output_tokens\":8}}}\n\n",
);

fn feed(
    raw: &str,
    cuts: &[usize],
) -> (
    Vec<String>,
    Result<nacho_contracts::llm::CompleteRes, VendorError>,
) {
    let account = account();
    let bytes = raw.as_bytes();
    let mut stream = CodexSseStream::new(&account, &[], 1_700_000_000);
    let mut deltas = Vec::new();
    let mut start = 0;
    let mut cuts = cuts.to_vec();
    cuts.push(bytes.len());
    for cut in cuts {
        match stream.push_chunk(&bytes[start..cut]) {
            Ok(delta) if !delta.is_empty() => deltas.push(delta),
            Ok(_) => {}
            Err(failure) => return (deltas, Err(failure.err)),
        }
        start = cut;
    }
    (deltas, stream.finish().map_err(|failure| failure.err))
}

#[test]
fn text_deltas_split_mid_line_and_mid_char_reach_the_draft_once() {
    let emoji = TEXT_STREAM.find("🌍").unwrap();
    let (deltas, res) = feed(TEXT_STREAM, &[23, emoji + 3, TEXT_STREAM.len() - 40]);
    let res = res.unwrap();
    assert_eq!(deltas, ["Héllo ", "🌍!"]);
    assert_eq!(res.content, "Héllo 🌍!");
    assert_eq!(res.finish_reason, "stop");
    assert!(res.tool_calls.is_empty());
    let usage = res.usage.unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (12, 5));
    assert_eq!((usage.cache_read, usage.cache_write), (4, 0));
    let whole =
        parse_codex_sse_response(TEXT_STREAM.as_bytes(), &account(), 1_700_000_000).unwrap();
    assert_eq!(whole.content, "Héllo 🌍!");
}

#[test]
fn leading_utf8_bom_does_not_hide_the_first_sse_delta() {
    let raw = concat!(
        "\u{feff}data: {\"type\":\"response.output_text.delta\",\"delta\":\"first\"}\r\n\r\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\r\n\r\n",
    );
    let (deltas, result) = feed(raw, &[1, 2, 6]);
    assert_eq!(deltas, ["first"]);
    assert_eq!(result.unwrap().content, "first");
}

#[test]
fn bom_is_ignored_only_at_stream_start_even_without_a_final_newline() {
    let terminal = r#"data: {"type":"response.completed","response":{"output":[]}}"#;
    assert!(feed(&format!("\u{feff}{terminal}"), &[2]).1.is_ok());
    assert!(feed(&format!(": keepalive\n\n\u{feff}{terminal}"), &[]).1.is_err());
}

#[test]
fn terminal_refusal_fills_a_blank_reply_without_replacing_normal_text() {
    for (text, expected) in [("", "I can't help."), ("An answer.", "An answer.")] {
        let terminal = json!({
            "type": "response.completed",
            "response": {"output": [{"id": "msg_1", "type": "message", "content": [
                {"type": "output_text", "text": text},
                {"type": "refusal", "refusal": "I can't help."},
            ]}]},
        });
        let raw = format!("data: {terminal}\n\n");
        let (deltas, res) = feed(&raw, &[]);
        assert!(deltas.is_empty());
        let res = res.unwrap();
        assert_eq!(res.content, expected);
        assert_eq!(res.finish_reason, "stop");
    }
}

#[test]
fn reasoning_deltas_stay_out_of_the_draft_and_content() {
    let (deltas, res) = feed(REASONING_THEN_TEXT, &[10, 200, 201]);
    let res = res.unwrap();
    assert_eq!(deltas.concat(), "Answer");
    assert_eq!(res.content, "Answer");
    assert_eq!(res.usage.unwrap().completion_tokens, 9);
}

#[test]
fn function_call_arguments_split_across_chunks_are_joined() {
    let cut = TOOL_CALL_STREAM
        .find("function_call_arguments.delta")
        .unwrap()
        + 90;
    let (deltas, res) = feed(TOOL_CALL_STREAM, &[cut, cut + 20]);
    let res = res.unwrap();
    assert!(deltas.concat().is_empty());
    assert_eq!(res.content, "");
    assert_eq!(res.finish_reason, "tool_calls");
    assert_eq!(res.tool_calls.len(), 1);
    assert_eq!(res.tool_calls[0].id, "call_1");
    assert_eq!(res.tool_calls[0].name, "read_file");
    assert_eq!(res.tool_calls[0].arguments, r#"{"path":"a.rs"}"#);
}

#[test]
fn terminal_tool_calls_recover_missing_arguments_by_call_id() {
    let raw = concat!(
        r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"lookup"}}"#,
        "\n\n",
        r#"data: {"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"key\":1}"}"#,
        "\n\n",
        r#"data: {"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_2","call_id":"call_2","name":"lookup"}}"#,
        "\n\n",
        r#"data: {"type":"response.function_call_arguments.done","item_id":"fc_2","arguments":"{\"key\":2}"}"#,
        "\n\n",
    );
    let mut terminal = json!({
        "type": "response.completed",
        "response": {"output": [
            {"type": "function_call", "call_id": "call_2", "name": "lookup"},
            {"type": "function_call", "call_id": "call_1", "name": "lookup", "arguments": "{}"},
            {"type": "function_call", "call_id": "call_3", "name": "lookup", "arguments": ""},
        ]},
    });
    let (_, result) = feed(&format!("{raw}data: {terminal}\n\n"), &[]);
    let res = result.unwrap();
    assert_eq!(res.finish_reason, "tool_calls");
    let calls: Vec<_> = res
        .tool_calls
        .iter()
        .map(|call| (call.id.as_str(), call.arguments.as_str()))
        .collect();
    assert_eq!(
        calls,
        [("call_2", r#"{"key":2}"#), ("call_1", "{}"), ("call_3", "")]
    );

    let output = terminal["response"]["output"].as_array_mut().unwrap();
    output.push(output[0].clone());
    let (_, result) = feed(&format!("{raw}data: {terminal}\n\n"), &[]);
    let res = result.unwrap();
    let calls: Vec<_> = res
        .tool_calls
        .iter()
        .map(|call| (call.id.as_str(), call.arguments.as_str()))
        .collect();
    assert_eq!(
        calls,
        [("call_2", ""), ("call_1", "{}"), ("call_3", ""), ("call_2", "")]
    );
}

#[test]
fn terminal_tool_calls_do_not_recover_unfinalized_or_incomplete_arguments() {
    let added = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"lookup"}}"#;
    let delta = r#"data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{}"}"#;
    let done = r#"data: {"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{}"}"#;
    for (event_type, response_status, item_status, args_frame, explicit_empty) in [
        ("response.completed", "completed", "completed", delta, false),
        ("response.incomplete", "incomplete", "incomplete", delta, false),
        ("response.done", "incomplete", "completed", done, false),
        ("response.completed", "completed", "incomplete", done, false),
        ("response.completed", "completed", "in_progress", done, false),
        ("response.completed", "completed", "completed", done, true),
    ] {
        let mut item = json!({
            "type": "function_call", "call_id": "call_1", "name": "lookup", "status": item_status,
        });
        if explicit_empty {
            item["arguments"] = json!("");
        }
        let terminal = json!({
            "type": event_type,
            "response": {"status": response_status, "output": [item]},
        });
        let (_, result) = feed(&format!("{added}\n\n{args_frame}\n\ndata: {terminal}\n\n"), &[]);
        assert_eq!(result.unwrap().tool_calls[0].arguments, "", "{terminal}");
    }
}

#[test]
fn response_done_preserves_incomplete_finish_reasons() {
    for (reason, expected) in [
        ("max_output_tokens", "length"),
        ("content_filter", "content_filter"),
    ] {
        let terminal = json!({
            "type": "response.done",
            "response": {
                "status": "incomplete",
                "incomplete_details": {"reason": reason},
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "partial"}]}],
            },
        });
        let (_, result) = feed(&format!("data: {terminal}\n\n"), &[]);
        let res = result.unwrap();
        assert_eq!(res.content, "partial");
        assert_eq!(res.finish_reason, expected);
    }
}

#[test]
fn token_limited_reasoning_only_reply_is_not_a_blank_success() {
    for event_type in ["response.incomplete", "response.done"] {
        let terminal = json!({
            "type": event_type,
            "response": {
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "output": [{"type": "reasoning", "summary": []}],
            },
        });
        let reasoning = r#"data: {"type":"response.reasoning_summary_text.delta","delta":"hidden"}"#;
        let (_, result) = feed(&format!("{reasoning}\n\ndata: {terminal}\n\n"), &[]);
        assert!(matches!(
            result.unwrap_err(),
            VendorError::HttpStatus { status: 502, code, .. } if code == "stream_truncated"
        ));
    }
}

#[test]
fn response_done_rejects_empty_incomplete_reply() {
    let raw = r#"data: {"type":"response.done","response":{"status":"incomplete","output":[]}}"#;
    let (_, result) = feed(raw, &[]);
    assert!(matches!(
        result.unwrap_err(),
        VendorError::HttpStatus { status: 502, code, .. } if code == "stream_truncated"
    ));
}

#[test]
fn upstream_cancellation_does_not_report_partial_text_as_success() {
    for event_type in ["response.done", "response.cancelled"] {
        let terminal = json!({"type": event_type, "response": {"status": "cancelled"}});
        let delta = r#"data: {"type":"response.output_text.delta","delta":"partial"}"#;
        let raw = format!("{delta}\n\ndata: {terminal}\n\n");
        let (deltas, result) = feed(&raw, &[delta.len() + 2]);
        assert_eq!(deltas, ["partial"]);
        let err = result.unwrap_err();
        assert!(matches!(
            &err,
            VendorError::HttpStatus { status: 502, code, message, .. }
                if code == "stream_truncated" && message == "upstream cancelled the response"
        ));
        assert_eq!(classify_codex_vendor_error(&err), ErrorClassification::Fatal);
    }
}

#[test]
fn response_done_preserves_explicit_failure() {
    let failed = concat!(
        "data: {\"type\":\"response.done\",\"response\":{\"status\":\"failed\",",
        "\"error\":{\"type\":\"authentication_error\"}}}\n\n",
    );
    let err = parse_codex_sse_response(failed.as_bytes(), &account(), 1_700_000_000).unwrap_err();
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Unauthorized
    );

    let completed = concat!(
        "data: {\"type\":\"response.done\",\"response\":{\"status\":\"completed\",",
        "\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n",
    );
    let res = parse_codex_sse_response(completed.as_bytes(), &account(), 1_700_000_000).unwrap();
    assert_eq!(res.content, "ok");
    assert_eq!(res.finish_reason, "stop");
}

#[test]
fn null_error_fields_do_not_mask_terminal_authentication_errors() {
    for frame in [
        r#"{"type":"response.failed","response":{"error":null},"error":{"type":"authentication_error"}}"#,
        r#"{"type":"error","error":null,"code":"invalid_api_key"}"#,
    ] {
        let body = format!("data: {frame}\n\n");
        let err = parse_codex_sse_response(body.as_bytes(), &account(), 1_700_000_000).unwrap_err();
        assert_eq!(
            classify_codex_vendor_error(&err),
            ErrorClassification::Unauthorized,
            "{frame}"
        );
    }
}

#[test]
fn statusless_terminal_context_error_preserves_compaction_retry() {
    let raw = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"invalid_prompt\",\"message\":\"The input exceeds the maximum number of tokens allowed: private detail\"}}}\n\n";
    let (_, result) = feed(raw, &[20]);
    let err = result.unwrap_err();
    assert_eq!(
        err.to_string(),
        "upstream http 502 (context_too_large): Codex request exceeded the context limit"
    );
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Transient
    );
}

#[test]
fn statusless_terminal_type_only_context_error_preserves_compaction_retry() {
    let raw = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"context_length_exceeded\",\"message\":\"Please shorten your input\"}}}\n\n";
    let (_, result) = feed(raw, &[20]);
    let err = result.unwrap_err();
    assert_eq!(
        err.to_string(),
        "upstream http 502 (context_too_large): Codex request exceeded the context limit"
    );
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Transient
    );
}

#[test]
fn terminal_stream_errors_preserve_numeric_status_from_the_envelope() {
    for (event, expected, classification) in [
        (
            json!({"type": "error", "status_code": 429, "error": {"message": "private detail"}}),
            429,
            ErrorClassification::QuotaRefusal {
                retry_after: None,
                model_scoped: false,
            },
        ),
        (
            json!({"type": "response.failed", "status_code": 403, "response": {
                "status": "failed", "error": {"message": "private detail"},
            }}),
            403,
            ErrorClassification::Fatal,
        ),
        (
            json!({"type": "error", "status_code": 429, "error": {"status": 400}}),
            400,
            ErrorClassification::Fatal,
        ),
    ] {
        let (_, result) = feed(&format!("data: {event}\n\n"), &[]);
        let err = result.unwrap_err();
        assert!(
            matches!(err, VendorError::HttpStatus { status, .. } if status == expected),
            "{err}"
        );
        assert_eq!(classify_codex_vendor_error(&err), classification);
    }
}

#[test]
fn error_and_failed_events_classify_like_http_errors_and_truncation_is_fatal() {
    let invalid = "data: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"bad request\"}}\n\n";
    let (_, err) = feed(invalid, &[30]);
    let err = err.unwrap_err();
    assert_eq!(
        err,
        VendorError::HttpStatus {
            status: 400,
            code: "http_400".to_owned(),
            message: "Codex upstream error (HTTP 400)".to_owned(),
            retry_after_secs: None,
        }
    );
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Fatal
    );

    let encoded = "data: {\"type\":\"error\",\"error\":{\"code\":\"synthetic-code\",\"message\":\"synthetic-detail\"}}\n\n";
    let (_, result) = feed(encoded, &[20]);
    assert_eq!(
        result.unwrap_err().to_string(),
        "upstream http 502 (http_502): Codex upstream error (HTTP 502)"
    );

    let failed = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"usage_limit_reached\",\"message\":\"limit reached\"}}}\n\n";
    let (_, err) = feed(failed, &[15, 60]);
    let err = err.unwrap_err();
    assert!(matches!(
        err,
        VendorError::HttpStatus { status: 429, ref code, .. }
            if code.as_str() == "usage_limit_reached"
    ));
    assert!(matches!(
        classify_codex_vendor_error(&err),
        ErrorClassification::QuotaRefusal {
            model_scoped: false,
            ..
        }
    ));

    let (_, truncated) = feed(
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"partial\"}\n\n",
        &[],
    );
    let truncated = truncated.unwrap_err();
    assert!(matches!(
        truncated,
        VendorError::HttpStatus { status: 502, ref code, .. }
            if code.as_str() == "stream_truncated"
    ));
    assert_eq!(
        classify_codex_vendor_error(&truncated),
        ErrorClassification::Fatal
    );

    let (_, after_terminal) = feed(
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"late\"}}\n\n",
        &[],
    );
    assert!(after_terminal.is_ok());
}

#[tokio::test]
async fn terminal_rate_limit_uses_response_retry_hint_unless_a_reset_is_provided() {
    for (error, header, expected) in [
        (
            json!({ "type": "usage_limit_reached" }),
            ("Retry-After-Ms", "1500"),
            2,
        ),
        (
            json!({ "type": "usage_limit_reached", "resets_in_seconds": 30 }),
            ("Retry-After-Ms", "1500"),
            30,
        ),
        (
            json!({ "code": "usage_limit_reached" }),
            ("Retry-After", "5"),
            5,
        ),
    ] {
        let frame = json!({ "type": "response.failed", "response": { "error": error } });
        let adapter = CodexAdapter::new(QueueTransport::with_response(CodexHttpResponse {
            status: 200,
            headers: vec![(header.0.to_owned(), header.1.to_owned())],
            body: format!("data: {frame}\n\n").into_bytes(),
        }));
        let err = adapter
            .complete(&account(), complete_req("openai", "gpt-5.4-codex", "sid"))
            .await
            .unwrap_err();
        assert_eq!(
            classify_codex_vendor_error(&err),
            ErrorClassification::QuotaRefusal {
                retry_after: Some(std::time::Duration::from_secs(expected)),
                model_scoped: false,
            }
        );
    }
}

#[test]
fn terminal_string_rate_limit_uses_the_retry_after_header() {
    let account = account();
    let headers = [("Retry-After".to_owned(), "12".to_owned())];
    for (event, expected) in [
        (json!({"type": "error", "error": " Rate_Limit_Exceeded "}), 429),
        (
            json!({"type": "response.failed", "response": {"error": "rate_limit_exceeded"}}),
            429,
        ),
        (json!({"type": "error", "status_code": 403, "error": "rate_limit_exceeded"}), 403),
        (json!({"type": "error", "code": "other", "error": "rate_limit_exceeded"}), 502),
        (
            json!({
                "type": "response.failed", "code": "model_at_capacity",
                "response": {"error": "rate_limit_exceeded"},
            }),
            502,
        ),
    ] {
        let mut stream = CodexSseStream::new(&account, &headers, 1_700_000_000);
        let err = stream
            .push_chunk(format!("data: {event}\n\n").as_bytes())
            .unwrap_err()
            .err;
        assert!(
            matches!(&err, VendorError::HttpStatus { status, .. } if *status == expected),
            "{err}"
        );
        if expected == 429 {
            assert_eq!(
                classify_codex_vendor_error(&err),
                ErrorClassification::QuotaRefusal {
                    retry_after: Some(std::time::Duration::from_secs(12)),
                    model_scoped: false,
                }
            );
        }
    }
}

#[test]
fn terminal_string_quota_errors_keep_their_own_reset_hint() {
    for (frame, expected) in [
        (json!({"type": "response.failed", "response": {
            "error": "usage_limit_reached", "resets_in_seconds": 30
        }}), Some(30)),
        (json!({"type": "error", "error": " Usage_Limit_Reached ", "resets_at": 1_700_000_060}), Some(60)),
        (json!({"type": "response.failed", "response": {
            "error": "usage_limit_reached"
        }, "resets_in_seconds": 30}), None),
        (json!({"type": "response.failed", "response": {
            "error": "usage_limit_reached", "code": "rate_limit_exceeded", "resets_in_seconds": 30
        }}), None),
    ] {
        let raw = format!("data: {frame}\n\n");
        let (_, result) = feed(&raw, &[]);
        assert_eq!(
            classify_codex_vendor_error(&result.unwrap_err()),
            ErrorClassification::QuotaRefusal {
                retry_after: expected.map(std::time::Duration::from_secs),
                model_scoped: false,
            }
        );
    }
}

#[tokio::test(start_paused = true)]
async fn read_response_rejects_done_without_terminal_payload_before_eof() {
    use futures_util::StreamExt;

    let resp = CodexHttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body: Box::pin(
            stream::iter([
                Ok(concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
                    "data: [DO",
                )
                .as_bytes()
                .to_vec()),
                Ok(b"NE]\r\n\r\n".to_vec()),
            ])
            .chain(stream::pending()),
        ),
    };
    let account = account();
    let mut draft = StreamDraft::new(&crate::context_cell::ContextCell::new(), None);
    let mut stop = StopWatch::new(None);
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        read_response(resp, &account, 1_700_000_000, &mut draft, &mut stop),
    )
    .await
    .expect("the done marker ends the read before EOF")
    .unwrap_err();
    assert!(matches!(
        err.err,
        VendorError::HttpStatus { status: 502, code, .. } if code == "stream_truncated"
    ));
}

#[tokio::test]
async fn read_response_flushes_the_draft_without_reading_past_terminal() {
    let host = TestHost::new().await;
    let log = host.log.clone();
    let cell = host.capture_context();
    let account = account();
    let emoji = TEXT_STREAM.find("🌍").unwrap();
    let bytes = TEXT_STREAM.as_bytes();
    let chunks = [&bytes[..emoji + 3], &bytes[emoji + 3..]];
    let mut items = chunks.map(|chunk| Ok(chunk.to_vec())).to_vec();
    items[1].as_mut().unwrap().extend_from_slice(b"data: [DONE]\n\n");
    items.push(Err(VendorError::Network("late reset".to_owned())));
    let body: BodyStream<VendorError> = Box::pin(stream::iter(items));
    let resp = CodexHttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body,
    };
    let mut draft =
        StreamDraft::new(&cell, Some("sess-read")).with_interval(std::time::Duration::MAX);
    let res = read_response(
        resp,
        &account,
        1_700_000_000,
        &mut draft,
        &mut StopWatch::new(None),
    )
    .await
    .unwrap();
    assert_eq!(res.content, "Héllo 🌍!");
    assert_eq!(draft.text(), "Héllo 🌍!");
    let puts = log.puts();
    assert_eq!(puts.last().unwrap().2, json!("Héllo 🌍!"));
    assert!(
        puts.iter()
            .all(|(namespace, key, _)| namespace == STREAM_NS && key == "sess-read")
    );
}

#[tokio::test]
async fn adapter_streams_the_draft_through_the_pool_and_collects_error_bodies() {
    let log = Arc::new(KernelLog::default());
    let host = TestHost::with_log(&log).await;
    let kernel = host.kernel.clone();
    let plugin = pool_with_account(&host, Vendor::Codex, Vec::new()).await;
    let transport = QueueTransport::with_response(sse_response(200, TEXT_STREAM));
    let codex = CodexAdapter::new(Arc::clone(&transport) as Arc<dyn CodexTransport>)
        .with_stream_context(plugin.context_cell().clone());
    plugin.register_vendor(Arc::new(codex)).unwrap();

    let res: Value = kernel
        .call_service(
            SERVICE_NAME,
            "complete",
            Payload::json(&complete_req("openai", "gpt-5.4-codex", "sess-codex")).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(res["content"], "Héllo 🌍!");
    assert_eq!(res["finish_reason"], "stop");
    let sent = transport.requests();
    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["stream"], true);
    assert_eq!(sent[0].header("Accept"), Some("text/event-stream"));

    let puts = stream_puts(&log);
    assert_eq!(puts.len(), 1);
    assert_eq!(
        puts[0],
        (
            STREAM_NS.to_owned(),
            "sess-codex".to_owned(),
            json!("Héllo 🌍!")
        )
    );
    let deltas = log.events_on(topics::AGENT_DELTA);
    assert_eq!(deltas.len(), 1);
    assert_eq!(
        deltas[0],
        json!({ "session_id": "sess-codex", "delta": "Héllo 🌍!", "text": "Héllo 🌍!" })
    );
    assert_eq!(
        stream_updates(&log),
        vec![json!({ "kind": "stream", "session_id": "sess-codex" })]
    );
}

#[tokio::test]
async fn adapter_collects_non_2xx_bodies_and_classifies_them() {
    let unauthorized = QueueTransport::with_response(CodexHttpResponse {
        status: 401,
        headers: Vec::new(),
        body: br#"{"error":{"type":"auth_unavailable","message":"token expired"}}"#.to_vec(),
    });
    let adapter = CodexAdapter::new(Arc::clone(&unauthorized) as Arc<dyn CodexTransport>);
    let err = adapter
        .complete(
            &account(),
            complete_req("openai", "gpt-5.4-codex", "sess-codex"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        VendorError::HttpStatus {
            status: 401,
            code: "auth_unavailable".to_owned(),
            message: "Codex authentication failed".to_owned(),
            retry_after_secs: None,
        }
    );
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Unauthorized
    );
}

struct IdleCodexTransport {
    status: u16,
    headers: Vec<(String, String)>,
    chunk: Option<Vec<u8>>,
    idle: Arc<tokio::sync::Notify>,
    dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl CodexTransport for IdleCodexTransport {
    fn execute<'a>(
        &'a self,
        _req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpResponse, VendorError>> {
        Box::pin(async { Err(VendorError::Other("unexpected buffered request".to_owned())) })
    }

    fn execute_stream<'a>(
        &'a self,
        _req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpStreamResponse, VendorError>> {
        use futures_util::StreamExt;
        let idle = Arc::clone(&self.idle);
        let dropped = self.dropped.lock().unwrap().take();
        let chunk = self.chunk.clone();
        let status = self.status;
        let headers = self.headers.clone();
        Box::pin(async move {
            let hang = async move {
                let _guard = dropped;
                idle.notify_one();
                pending::<()>().await;
            };
            let Some(chunk) = chunk else {
                hang.await;
                unreachable!();
            };
            let body: BodyStream<VendorError> =
                Box::pin(stream::iter([Ok(chunk)]).chain(stream::once(async move {
                    hang.await;
                    unreachable!()
                })));
            Ok(CodexHttpStreamResponse {
                status,
                headers,
                body,
            })
        })
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_401_body_classifies_from_status_after_two_seconds() {
    use std::time::Duration;

    let adapter = CodexAdapter::new(Arc::new(IdleCodexTransport {
        status: 401,
        headers: Vec::new(),
        chunk: Some(Vec::new()),
        idle: Arc::new(tokio::sync::Notify::new()),
        dropped: Mutex::new(None),
    }));
    let started = tokio::time::Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(3),
        adapter.complete(&account(), complete_req("openai", "gpt-5.4-codex", "sid")),
    )
    .await
    .expect("401 classified before outer deadline")
    .unwrap_err();
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert!(matches!(err, VendorError::HttpStatus { status: 401, .. }));
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Unauthorized
    );
}

#[tokio::test(start_paused = true)]
async fn stalled_quota_error_body_preserves_retry_hint() {
    use std::time::Duration;

    for status in [402, 429] {
        let adapter = CodexAdapter::new(Arc::new(IdleCodexTransport {
            status,
            headers: vec![("Retry-After-Ms".to_owned(), "1500".to_owned())],
            chunk: Some(Vec::new()),
            idle: Arc::new(tokio::sync::Notify::new()),
            dropped: Mutex::new(None),
        }));
        let started = tokio::time::Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(3),
            adapter.complete(&account(), complete_req("openai", "gpt-5.4-codex", "sid")),
        )
        .await
        .expect("quota refusal classified before outer deadline")
        .unwrap_err();
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert!(matches!(err, VendorError::HttpStatus { status: got, .. } if got == status));
        assert_eq!(
            classify_codex_vendor_error(&err),
            ErrorClassification::QuotaRefusal {
                retry_after: Some(Duration::from_secs(2)),
                model_scoped: false,
            }
        );
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_completion_error_body_preserves_status() {
    use std::time::Duration;

    for (status, code, classification) in [
        (400, "http_400", ErrorClassification::Fatal),
        (403, "http_403", ErrorClassification::Fatal),
        (408, "http_408", ErrorClassification::Fatal),
        (413, "context_too_large", ErrorClassification::Fatal),
        (503, "http_503", ErrorClassification::Transient),
    ] {
        let adapter = CodexAdapter::new(Arc::new(IdleCodexTransport {
            status,
            headers: Vec::new(),
            chunk: Some(b"{".to_vec()),
            idle: Arc::new(tokio::sync::Notify::new()),
            dropped: Mutex::new(None),
        }));
        let started = tokio::time::Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            adapter.complete(&account(), complete_req("openai", "gpt-5.4-codex", "sid")),
        )
        .await
        .unwrap_or_else(|_| panic!("HTTP {status} was not classified before the outer deadline"))
        .unwrap_err();
        let expected_ms = if status == 503 { 4_500 } else { 2_000 };
        assert_eq!(started.elapsed(), Duration::from_millis(expected_ms));
        assert!(matches!(
            &err,
            VendorError::HttpStatus { status: got, code: got_code, .. }
                if *got == status && got_code == code
        ));
        assert_eq!(classify_codex_vendor_error(&err), classification);
    }
}

#[tokio::test]
async fn forbidden_completion_with_complete_auth_body_still_requires_refresh() {
    let transport = QueueTransport::with_response(CodexHttpResponse {
        status: 403,
        headers: Vec::new(),
        body: br#"{"error":{"type":"invalid_api_key"}}"#.to_vec(),
    });
    let adapter = CodexAdapter::new(transport);
    let err = adapter
        .complete(&account(), complete_req("openai", "gpt-5.4-codex", "sid"))
        .await
        .unwrap_err();
    assert!(matches!(&err, VendorError::HttpStatus { status: 403, .. }));
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Unauthorized
    );
}

#[tokio::test]
async fn bad_request_with_complete_body_keeps_context_limit_diagnostic() {
    let transport = QueueTransport::with_response(CodexHttpResponse {
        status: 400,
        headers: Vec::new(),
        body: br#"{"error":{"code":"context_length_exceeded"}}"#.to_vec(),
    });
    let adapter = CodexAdapter::new(transport.clone());
    let err = adapter
        .complete(&account(), complete_req("openai", "gpt-5.4-codex", "sid"))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        VendorError::HttpStatus { status: 400, code, .. } if code == "context_too_large"
    ));
    assert_eq!(transport.requests().len(), 1);
}

#[tokio::test]
async fn server_error_with_complete_body_keeps_model_capacity_cooldown() {
    let transport = QueueTransport::with_response(CodexHttpResponse {
        status: 503,
        headers: vec![("Retry-After".to_owned(), "7".to_owned())],
        body: br#"{"error":{"code":"model_at_capacity"}}"#.to_vec(),
    });
    let adapter = CodexAdapter::new(transport);
    let err = adapter
        .complete(&account(), complete_req("openai", "gpt-5.4-codex", "sid"))
        .await
        .unwrap_err();
    assert_eq!(
        classify_codex_vendor_error(&err),
        ErrorClassification::Cooldown {
            duration: std::time::Duration::from_secs(7),
            model_scoped: true,
        }
    );
}

#[tokio::test]
async fn stop_drops_idle_codex_io_and_preserves_partial_text() {
    let terminal = TEXT_STREAM
        .find("data: {\"type\":\"response.completed")
        .unwrap();
    for (status, chunk, expected) in [
        (200, None, ""),
        (
            200,
            Some(TEXT_STREAM.as_bytes()[..terminal].to_vec()),
            "Héllo 🌍!",
        ),
        (401, Some(b"{".to_vec()), ""),
        (429, None, ""),
        (429, Some(b"{\"error\":".to_vec()), ""),
        (503, None, ""),
        (503, Some(b"{\"error\":".to_vec()), ""),
    ] {
        let host = TestHost::new().await;
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let idle = Arc::new(tokio::sync::Notify::new());
        let adapter = CodexAdapter::new(Arc::new(IdleCodexTransport {
            status,
            headers: Vec::new(),
            chunk,
            idle: Arc::clone(&idle),
            dropped: Mutex::new(Some(dropped_tx)),
        }))
        .with_stream_context(host.capture_context());
        let acct = account();
        let reply = adapter.complete(&acct, complete_req("openai", "gpt-5.4-codex", "sid"));
        let stop = async {
            idle.notified().await;
            host.storage.seed("loop_cancel", "sid", json!(true));
            assert!(
                dropped_rx.await.is_err(),
                "pending upstream I/O was dropped"
            );
        };
        let (res, ()) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(reply, stop)
        })
        .await
        .expect("stopped while upstream was idle");
        let res = res.unwrap();
        assert_eq!(res.content, expected);
        assert!(res.tool_calls.is_empty());
        assert!(res.usage.is_none());
        assert_eq!(res.finish_reason, "stop");
        let puts = stream_puts(&host.log);
        assert_eq!(
            puts.last().map(|put| put.2.clone()),
            (!expected.is_empty()).then(|| json!(expected))
        );
    }
}
