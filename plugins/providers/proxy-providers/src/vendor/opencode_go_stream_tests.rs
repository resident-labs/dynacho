use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{StreamExt, stream};
use nacho_contracts::llm::CompleteRes;
use nacho_contracts::topics;
use serde_json::json;
use tokio::sync::{Notify, oneshot};

use crate::http_client::{DEFAULT_MAX_BODY_BYTES, HttpClientError, HttpStreamResponse};
use crate::line_buffer::LineBuffer;
use crate::test_support::{TestHost, complete_req, stream_puts};
use crate::vendor::opencode_go::OpenCodeGoAdapter;
use crate::vendor::opencode_go_tests::{FakeHttp, KEY, ROOT, account};
use crate::vendor::opencode_go_transport::GeminiStreamCheck;
use crate::vendor::{ErrorClassification, VendorAdapter, VendorError};

const OPENAI_SSE: &[&str] = &[
    r#"{"choices":[{"delta":{"content":"🧀","reasoning_content":"hidden"}}]}"#,
    r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"ping","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#,
    r#"{"choices":[{"delta":{"content":"!"}}]}"#,
];
const ANTHROPIC_SSE: &[&str] = &[
    r#"{"type":"message_start","message":{"usage":{"input_tokens":7}}}"#,
    r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","text":"hidden"}}"#,
    r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"🧀"}}"#,
    r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"c","name":"ping","input":{}}}"#,
    r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
    r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}"#,
    r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"!"}}"#,
];
const GEMINI_SSE: &[&str] = &[
    r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"hidden"},{"text":"🧀"}]}}]}"#,
    r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"ping","args":{}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":3}}"#,
    r#"{"candidates":[{"content":{"parts":[{"text":"!"}]}}]}"#,
];

#[tokio::test]
async fn streaming_codecs_publish_only_text_and_parse_final_tools_and_usage() {
    let cases = [
        ("glm-5.3", "/openai/v1/chat/completions", OPENAI_SSE),
        ("claude-test", "/anthropic/v1/messages", ANTHROPIC_SSE),
        (
            "gemini-test",
            "/google/v1beta/models/gemini-test:streamGenerateContent",
            GEMINI_SSE,
        ),
    ];
    for (model, path, frames) in cases {
        let host = TestHost::new().await;
        let chunks = split_sse_frames(frames);
        let fake = FakeHttp::streamed(HttpStreamResponse {
            status: 200,
            headers: Vec::new(),
            body: Box::pin(stream::iter(chunks.map(Ok))),
        });
        let adapter =
            OpenCodeGoAdapter::new(fake.clone(), ROOT).with_context(host.capture_context());
        let req = complete_req("opencode-go", model, " sid-9 ");
        let res = adapter.complete(&account(), req).await.unwrap();
        assert_eq!(res.content, "🧀!");
        assert_eq!(res.tool_calls.len(), 1);
        assert_eq!(res.tool_calls[0].name, "ping");
        assert_eq!(res.tool_calls[0].arguments, "{}");
        let usage = res.usage.unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (7, 3));
        let request = fake.request(true);
        assert_eq!(request.headers.get_ci("x-opencode-session"), Some("sid-9"));
        let mut url = format!("{}inference/go{path}", ROOT);
        if model == "gemini-test" {
            url.push_str(&format!("?alt=sse&key={KEY}"));
        }
        assert_eq!(request.url, url);
        let deltas = host.log.events_on(topics::AGENT_DELTA);
        assert_eq!(
            deltas[0],
            json!({"session_id":"sid-9","delta":"🧀","text":"🧀"})
        );
        assert_eq!(
            deltas[1],
            json!({"session_id":"sid-9","delta":"!","text":"🧀!"})
        );
        assert_eq!(deltas.len(), 2);
    }
}

fn split_sse_frames(frames: &[&str]) -> [Vec<u8>; 2] {
    let body = format!(
        ": keepalive\r\n\r\nevent: update\r\n\r\ndata: {}",
        frames.join("\r\n\r\ndata: ")
    );
    let split = body.find('🧀').unwrap() + 1;
    [
        body.as_bytes()[..split].to_vec(),
        body.as_bytes()[split..].to_vec(),
    ]
}

#[tokio::test]
async fn stop_drops_an_idle_stream_and_never_parses_a_truncated_response() {
    for (chunk, expected) in [
        (
            b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: {".as_slice(),
            "partial",
        ),
        (b"data: {".as_slice(), ""),
    ] {
        let host = TestHost::new().await;
        let (dropped_tx, dropped_rx) = oneshot::channel::<()>();
        let idle = Arc::new(Notify::new());
        let body_idle = idle.clone();
        let body =
            stream::once(async move { Ok(chunk.to_vec()) }).chain(stream::once(async move {
                body_idle.notify_one();
                let result = pending::<Result<Vec<u8>, HttpClientError>>().await;
                let _ = dropped_tx.send(());
                result
            }));
        let fake = FakeHttp::streamed(HttpStreamResponse {
            status: 200,
            headers: Vec::new(),
            body: Box::pin(body),
        });
        let adapter =
            OpenCodeGoAdapter::new(fake.clone(), ROOT).with_context(host.capture_context());
        let acct = account();
        let reply = adapter.complete(&acct, complete_req("opencode-go", "glm-5.3", "sid"));
        let stop = async {
            idle.notified().await;
            let puts = stream_puts(&host.log);
            if expected.is_empty() {
                assert!(puts.is_empty());
            } else {
                assert_eq!(puts[0].2, json!(expected));
            }
            host.storage.seed("loop_cancel", "sid", json!(true));
            assert!(dropped_rx.await.is_err(), "the body stream was dropped");
        };
        let (res, ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(reply, stop) })
                .await
                .unwrap();
        let res = res.unwrap();
        assert_eq!(res.content, expected);
        assert!(res.tool_calls.is_empty());
        assert!(res.usage.is_none());
        fake.request(true);
    }
}

async fn complete_openai_stream(body: &str) -> Result<CompleteRes, VendorError> {
    let fake = FakeHttp::streamed(HttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body: Box::pin(stream::iter([Ok(body.as_bytes().to_vec())])),
    });
    OpenCodeGoAdapter::new(fake, ROOT)
        .complete(&account(), complete_req("opencode-go", "glm-5.3", "sid"))
        .await
}

#[tokio::test]
async fn openai_stream_rejects_eof_without_a_terminal_marker() {
    for body in [
        r#"data: {"choices":[{"delta":{"content":"partial"},"finish_reason":null}]}"#,
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"ping","arguments":"{}"}}]},"finish_reason":""}]}"#,
        r#"data: {"choices":[{"delta":{"content":"partial"},"finish_reason":" \t "}]}"#,
    ] {
        let err = complete_openai_stream(body).await.unwrap_err();
        assert_eq!(
            err,
            VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
        );
    }
}

#[tokio::test]
async fn openai_stream_accepts_terminal_markers_and_json_fallback() {
    let delta = r#"data: {"choices":[{"delta":{"content":"ok"}}]}"#;
    let finish = r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#;
    let usage = r#"data: {"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#;
    for body in [
        format!("{delta}\n\ndata:[DONE]"),
        format!("{delta}\n\n{usage}\n\n{finish}"),
        r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#.to_owned(),
    ] {
        let res = complete_openai_stream(&body).await.unwrap();
        assert_eq!(res.content, "ok");
        assert_eq!(res.finish_reason, "stop");
    }
    let res = complete_openai_stream(&format!("{delta}\n\n{finish}\n\n{usage}"))
        .await
        .unwrap();
    let usage = res.usage.unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (7, 3));
}

#[tokio::test]
async fn openai_stream_stops_at_done_and_keeps_usage_after_finish() {
    for trailer in [
        "",
        "data: {malformed}\n\n",
        "{\"error\":{\"message\":\"after done\"}}\n",
    ] {
        let chunks = [
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\ndata: [DO",
        ];
        let tail = format!("NE]\r\n\r\n{trailer}");
        let body = stream::iter(chunks.into_iter().map(|chunk| Ok(chunk.as_bytes().to_vec())))
            .chain(stream::iter([
                Ok(tail.into_bytes()),
                Err(HttpClientError::Transport("read after [DONE]".to_owned())),
            ]));
        let fake = FakeHttp::streamed(HttpStreamResponse {
            status: 200,
            headers: Vec::new(),
            body: Box::pin(body),
        });
        let res = OpenCodeGoAdapter::new(fake, ROOT)
            .complete(&account(), complete_req("opencode-go", "glm-5.3", "sid"))
            .await
            .unwrap();
        assert_eq!(res.content, "ok");
        assert_eq!(res.finish_reason, "stop");
        let usage = res.usage.unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (7, 3));
    }
}

#[tokio::test]
async fn openai_stream_reports_in_band_error_without_exposing_details() {
    let finish = r#"data: {"choices":[{"delta":{"content":"partial"},"finish_reason":"stop"}]}"#;
    let error = r#"data: {"error":{"message":"private-detail","type":"server_error"}}"#;
    for ending in ["", "\r\n\r\ndata: [DONE]\n\n"] {
        let err = complete_openai_stream(&format!("{finish}\n\n{error}{ending}"))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
        );
    }
}

#[tokio::test]
async fn openai_stream_rejects_a_bare_json_error_after_sse_output() {
    let finish = r#"data: {"choices":[{"delta":{"content":"partial"},"finish_reason":"stop"}]}"#;
    let error = json!({"error": {"message": "private-detail", "type": "server_error"}});
    for bare in [error.to_string(), serde_json::to_string_pretty(&error).unwrap()] {
        for ending in ["", "\n\ndata: [DONE]\n\n"] {
            let err = complete_openai_stream(&format!("{finish}\n\n{bare}{ending}"))
                .await
                .unwrap_err();
            assert_eq!(
                err,
                VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
            );
        }
    }
}

#[tokio::test]
async fn openai_stream_reports_a_complete_error_without_waiting_for_eof() {
    let body = stream::iter([
        Ok(b"data: {\"error\":".to_vec()),
        Ok(b"{\"message\":\"private-detail\"}}\n\n".to_vec()),
    ])
    .chain(stream::pending());
    let fake = FakeHttp::streamed(HttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body: Box::pin(body),
    });
    let adapter = OpenCodeGoAdapter::new(fake, ROOT);
    let acct = account();
    let err = tokio::time::timeout(
        Duration::from_secs(1),
        adapter.complete(&acct, complete_req("opencode-go", "glm-5.3", "sid")),
    )
    .await
    .expect("complete error frame should not wait for EOF")
    .unwrap_err();
    assert_eq!(
        err,
        VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
    );
    assert_eq!(adapter.classify_error(&err), ErrorClassification::Transient);
}

#[tokio::test]
async fn anthropic_stream_retains_the_first_frame_after_a_split_bom() {
    let raw = concat!(
        "\u{feff}data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"first\"}}\r\n\r\n",
        "data: {\"type\":\"message_stop\"}\r\n\r\ndata: {malformed}\r\n\r\n",
    );
    let bytes = raw.as_bytes();
    let body = stream::iter([
        Ok(bytes[..1].to_vec()),
        Ok(bytes[1..2].to_vec()),
        Ok(bytes[2..].to_vec()),
        Err(HttpClientError::Transport("late reset".to_owned())),
    ]);
    let fake = FakeHttp::streamed(HttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body: Box::pin(body),
    });
    let res = OpenCodeGoAdapter::new(fake, ROOT)
        .complete(&account(), complete_req("opencode-go", "claude-test", "sid"))
        .await
        .unwrap();
    assert_eq!(res.content, "first");
}

#[tokio::test]
async fn anthropic_stream_stops_at_message_stop_and_keeps_usage() {
    let chunks = [
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\nevent: message_stop\r\ndata: {\"type\":\"message_st",
        "op\"}\r\n\r\ndata: {malformed}\n\n",
    ];
    let body = stream::iter(
        chunks
            .into_iter()
            .map(|chunk| Ok(chunk.as_bytes().to_vec()))
            .chain([Err(HttpClientError::Transport("late reset".to_owned()))]),
    );
    let fake = FakeHttp::streamed(HttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body: Box::pin(body),
    });
    let res = OpenCodeGoAdapter::new(fake, ROOT)
        .complete(&account(), complete_req("opencode-go", "claude-test", "sid"))
        .await
        .unwrap();
    assert_eq!(res.content, "ok");
    assert_eq!(res.finish_reason, "end_turn");
    let usage = res.usage.unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (7, 3));
}

#[tokio::test]
async fn anthropic_stream_rejects_eof_without_a_terminal_signal() {
    for body in [
        r#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"partial"}}"#,
        concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"c\",\"name\":\"ping\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\"}}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\" \"}}",
        ),
    ] {
        let fake = FakeHttp::streamed(HttpStreamResponse {
            status: 200,
            headers: Vec::new(),
            body: Box::pin(stream::iter([Ok(body.as_bytes().to_vec())])),
        });
        let adapter = OpenCodeGoAdapter::new(fake, ROOT);
        let err = adapter
            .complete(&account(), complete_req("opencode-go", "claude-test", "sid"))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
        );
        assert_eq!(adapter.classify_error(&err), ErrorClassification::Transient);
    }
}

#[tokio::test]
async fn anthropic_stream_rejects_a_bare_json_error_before_message_stop() {
    let text = r#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"partial"}}"#;
    let finish = r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#;
    let error = r#"{"type":"error","error":{"type":"overloaded_error","message":"private-detail"}}"#;
    for ending in ["", "\n\ndata: {\"type\":\"message_stop\"}\n\n"] {
        let body = format!("{text}\n\n{finish}\n\n{error}{ending}");
        let fake = FakeHttp::streamed(HttpStreamResponse {
            status: 200,
            headers: Vec::new(),
            body: Box::pin(stream::iter([Ok(body.into_bytes())])),
        });
        let adapter = OpenCodeGoAdapter::new(fake, ROOT);
        let err = adapter
            .complete(&account(), complete_req("opencode-go", "claude-test", "sid"))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
        );
    }
}

#[tokio::test]
async fn anthropic_stream_reports_an_error_with_or_without_eof() {
    let prefix = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\nevent: error\r\n";
    let error = r#"data: {"type":"error","error":{"type":"overloaded_error","message":"private-detail"}}"#;
    for close in [true, false] {
        let ending = if close { "" } else { "\r\n\r\n" };
        let body = stream::iter([
            Ok(prefix.as_bytes().to_vec()),
            Ok(format!("{error}{ending}").into_bytes()),
        ])
        .chain(stream::poll_fn(move |_| {
            if close {
                std::task::Poll::Ready(None)
            } else {
                std::task::Poll::Pending
            }
        }));
        let fake = FakeHttp::streamed(HttpStreamResponse {
            status: 200,
            headers: Vec::new(),
            body: Box::pin(body),
        });
        let adapter = OpenCodeGoAdapter::new(fake, ROOT);
        let acct = account();
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            adapter.complete(&acct, complete_req("opencode-go", "claude-test", "sid")),
        )
        .await
        .expect("a complete error should not wait for EOF")
        .unwrap_err();
        assert_eq!(
            err,
            VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
        );
        assert_eq!(adapter.classify_error(&err), ErrorClassification::Transient);
    }
}

async fn complete_gemini_stream(body: &str) -> Result<CompleteRes, VendorError> {
    let fake = FakeHttp::streamed(HttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body: Box::pin(stream::iter([Ok(body.as_bytes().to_vec())])),
    });
    OpenCodeGoAdapter::new(fake, ROOT)
        .complete(&account(), complete_req("opencode-go", "gemini-test", "sid"))
        .await
}

#[tokio::test]
async fn gemini_stream_requires_a_finish_reason_for_candidate_output() {
    for reason in [json!(null), json!(" "), json!("FINISH_REASON_UNSPECIFIED")] {
        let chunk = json!({ "candidates": [
            { "content": { "parts": [{ "text": "partial" }] }, "finishReason": reason },
            { "finishReason": "STOP" }
        ] });
        let err = complete_gemini_stream(&format!("data: {chunk}")).await.unwrap_err();
        assert_eq!(
            err,
            VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
        );
    }
}

#[tokio::test]
async fn gemini_stream_keeps_usage_and_candidate_less_responses() {
    let res = complete_gemini_stream(concat!(
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
        "data: {\"usageMetadata\":{\"promptTokenCount\":7,\"candidatesTokenCount\":3}}",
    ))
    .await
    .unwrap();
    assert_eq!(res.content, "ok");
    assert_eq!(res.finish_reason, "STOP");
    let usage = res.usage.unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (7, 3));

    let blocked = complete_gemini_stream(r#"data: {"promptFeedback":{"blockReason":"SAFETY"}}"#)
        .await
        .unwrap();
    assert!(blocked.content.is_empty());
}

#[tokio::test]
async fn gemini_stream_rejects_in_band_errors_without_exposing_details() {
    let error = r#"data: {"error":{"code":503,"message":"private-detail","status":"UNAVAILABLE"}}"#;
    let text = r#"data: {"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}"#;
    let stopped = r#"data: {"candidates":[{"finishReason":"STOP"}]}"#;
    for body in [
        error.to_owned(),
        format!("{text}\n\n{error}\n\n{stopped}"),
        format!("{text}\n\n{stopped}\n\n{error}"),
    ] {
        let err = complete_gemini_stream(&body).await.unwrap_err();
        assert_eq!(
            err,
            VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
        );
    }
}

#[tokio::test]
async fn gemini_stream_reports_a_complete_error_without_waiting_for_eof() {
    let body = stream::iter([
        Ok(b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}\n\n".to_vec()),
        Ok(b"data: {\"error\":{\"code\":503,".to_vec()),
        Ok(b"\"message\":\"private-detail\"}}\n\n".to_vec()),
    ])
    .chain(stream::pending());
    let fake = FakeHttp::streamed(HttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body: Box::pin(body),
    });
    let adapter = OpenCodeGoAdapter::new(fake, ROOT);
    let acct = account();
    let err = tokio::time::timeout(
        Duration::from_secs(1),
        adapter.complete(&acct, complete_req("opencode-go", "gemini-test", "sid")),
    )
    .await
    .expect("complete error frame should not wait for EOF")
    .unwrap_err();
    assert_eq!(
        err,
        VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
    );
}

#[tokio::test(start_paused = true)]
async fn gemini_stream_reports_a_bare_error_without_waiting_for_eof() {
    let body = stream::iter([
        Ok(b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}\n\n".to_vec()),
        Ok(b"{\"error\":{\"code\":503,".to_vec()),
        Ok(b"\"message\":\"private-detail\"}}\r\n".to_vec()),
    ])
    .chain(stream::pending());
    let fake = FakeHttp::streamed(HttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body: Box::pin(body),
    });
    let adapter = OpenCodeGoAdapter::new(fake, ROOT);
    let acct = account();
    let err = tokio::time::timeout(
        Duration::from_secs(1),
        adapter.complete(&acct, complete_req("opencode-go", "gemini-test", "sid")),
    )
    .await
    .expect("complete bare error should not wait for EOF")
    .unwrap_err();
    assert_eq!(
        err,
        VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
    );
    assert_eq!(adapter.classify_error(&err), ErrorClassification::Transient);
}

#[tokio::test]
async fn gemini_stream_keeps_nested_error_objects_in_bare_tool_arguments() {
    let body = concat!(
        r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"ping","args":{"items":["#,
        "\n",
        r#"  {"error":{"message":"ordinary tool data"}}"#,
        "\n",
        r#"]}}}]},"finishReason":"STOP"}]}"#,
    );
    let res = complete_gemini_stream(body).await.unwrap();
    assert_eq!(res.tool_calls.len(), 1);
    assert_eq!(res.tool_calls[0].name, "ping");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&res.tool_calls[0].arguments).unwrap(),
        json!({"items": [{"error": {"message": "ordinary tool data"}}]})
    );
}

#[test]
fn gemini_checker_preserves_array_wrapped_tool_arguments_through_eof() {
    let raw = concat!(
        r#"[{"candidates":[{"content":{"parts":[{"functionCall":{"name":"ping","args":{"items":["#,
        "\n",
        r#"  {"error":{"message":"ordinary tool data"}}"#,
        "\n",
        r#"]}}}]},"finishReason":"STOP"}]}]"#,
    );
    let mut check = GeminiStreamCheck::default();
    let mut lines = LineBuffer::default();
    let mut body = Vec::new();
    let mut offset = 0;
    for chunk in raw.as_bytes().chunks(7) {
        lines
            .push(chunk, Some(&mut body), |line| {
                let result = check.line(line, offset);
                offset += line.len() + 1;
                result
            })
            .unwrap();
    }
    check
        .line(&lines.take_pending(Some(&mut body)), offset)
        .unwrap();
    check.finish(&body).unwrap();
    assert_eq!(body, raw.as_bytes());
}

#[tokio::test]
async fn gemini_stream_rejects_a_bare_json_error_after_sse_output() {
    let completed = r#"data: {"candidates":[{"content":{"parts":[{"text":"partial"}]},"finishReason":"STOP"}]}"#;
    let error = json!({"error": {"code": 503, "message": "private-detail", "status": "UNAVAILABLE"}});
    for bare in [error.to_string(), serde_json::to_string_pretty(&error).unwrap()] {
        let err = complete_gemini_stream(&format!("{completed}\n\n{bare}\n"))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
        );
    }
}

#[tokio::test]
async fn malformed_eof_without_stop_is_a_redacted_codec_error() {
    let fake = FakeHttp::streamed(HttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body: Box::pin(stream::iter([Ok(
            format!("data: {{\"private\":\"{KEY}").into_bytes()
        )])),
    });
    let adapter = OpenCodeGoAdapter::new(fake, ROOT);
    let err = adapter
        .complete(&account(), complete_req("opencode-go", "glm-5.3", "sid"))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        VendorError::Network("OpenCode Go returned an unreadable completion".to_owned())
    );
    assert_eq!(adapter.classify_error(&err), ErrorClassification::Transient);
}

#[tokio::test]
async fn stream_body_limits_and_read_errors_surface_safely() {
    for (fault, message) in [
        (
            HttpClientError::BodyTooLarge(DEFAULT_MAX_BODY_BYTES),
            "OpenCode Go response exceeded the size limit",
        ),
        (
            HttpClientError::Transport(format!("{ROOT}?key={KEY}")),
            "OpenCode Go HTTP request failed",
        ),
    ] {
        let fake = FakeHttp::streamed(HttpStreamResponse {
            status: 200,
            headers: Vec::new(),
            body: Box::pin(stream::iter([Err(fault)])),
        });
        let adapter = OpenCodeGoAdapter::new(fake.clone(), ROOT);
        let err = adapter
            .complete(
                &account(),
                complete_req("opencode-go", "gemini-test", "sid"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, VendorError::Network(message.to_owned()));
        assert_eq!(fake.request(true).max_body_bytes, DEFAULT_MAX_BODY_BYTES);
    }
}
