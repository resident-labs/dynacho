use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream;
use serde_json::Value;

use crate::http_client::{
    DEFAULT_MAX_BODY_BYTES, HttpClientError, HttpMethod, HttpRequest, HttpStreamResponse,
    RedirectMode,
};
use crate::test_support::{TestHost, complete_req, stream_puts};
use crate::vendor::opencode_go::OpenCodeGoAdapter;
use crate::vendor::opencode_go_tests::{FakeHttp, KEY, ROOT, account, response};
use crate::vendor::{ErrorClassification, VendorAdapter, VendorError};

const OPENAI_JSON: &str = r#"{"choices":[{"message":{"content":"ok","tool_calls":[{"id":"a","function":{"name":"ping","arguments":"{}"}}]}}],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#;
const ANTHROPIC_JSON: &str = r#"{"content":[{"type":"text","text":"ok"},{"type":"tool_use","id":"a","name":"ping","input":{}}],"usage":{"input_tokens":7,"output_tokens":3}}"#;
const GEMINI_JSON: &str = r#"{"candidates":[{"content":{"parts":[{"text":"ok"},{"functionCall":{"name":"ping","args":{}}}]}}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":3}}"#;

const JSON_ROUTES: &[(&str, &str, &str, &str)] = &[
    (
        "glm-5.3",
        "/openai/v1/chat/completions",
        "authorization",
        OPENAI_JSON,
    ),
    (
        "minimax-m3.1-flash",
        "/openai/v1/chat/completions",
        "authorization",
        OPENAI_JSON,
    ),
    (
        " ClAuDe-test ",
        "/anthropic/v1/messages",
        "x-api-key",
        ANTHROPIC_JSON,
    ),
    (
        "qwen_future",
        "/anthropic/v1/messages",
        "x-api-key",
        ANTHROPIC_JSON,
    ),
    (
        "minimax-m2.7",
        "/anthropic/v1/messages",
        "x-api-key",
        ANTHROPIC_JSON,
    ),
    (
        "minimax-m3",
        "/anthropic/v1/messages",
        "x-api-key",
        ANTHROPIC_JSON,
    ),
    (
        " GeMiNi-new_2.1 ",
        "/google/v1beta/models/GeMiNi-new_2.1:generateContent",
        "x-goog-api-key",
        GEMINI_JSON,
    ),
];

#[tokio::test]
async fn json_routes_use_the_pool_root_key_and_owned_headers() {
    for &(model, route, key_header, body) in JSON_ROUTES {
        let fake = FakeHttp::buffered(Ok(response(200, body.as_bytes())));
        let adapter = OpenCodeGoAdapter::new(fake.clone(), ROOT);
        let mut req = complete_req("opencode-go", model, "ignored");
        req.stream_session_id = None;
        req.config.api_key = Some("ignored-caller-key".to_owned());
        req.config.base_url = Some("https://caller.test".to_owned());
        for header in [
            "Authorization",
            "aUtHoRiZaTiOn",
            "X-API-KEY",
            "x-GooG-API-Key",
            "X-OpenCode-Session",
            "x-opencode-session",
            "X-Foo",
        ] {
            req.headers
                .insert(header.to_owned(), "ignored-header".to_owned());
        }
        let res = adapter.complete(&account(), req).await.unwrap();
        assert_eq!(res.content, "ok", "{model}");
        assert_eq!(res.tool_calls[0].name, "ping");
        let usage = res.usage.unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (7, 3));
        let request = fake.request(true);
        let url = format!("{}inference/go{route}", ROOT);
        if key_header == "x-goog-api-key" {
            assert_eq!(request.url, format!("{url}?key={KEY}"));
        } else {
            assert_eq!(request.url, url);
            let outgoing: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(
                outgoing["model"], model,
                "the original model is used in the body"
            );
            assert!(outgoing.get("stream").is_none());
        }
        assert_owned_headers(&request, key_header);
    }
}

fn assert_owned_headers(request: &HttpRequest, key_header: &str) {
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.redirect, RedirectMode::None);
    assert_eq!(request.max_body_bytes, DEFAULT_MAX_BODY_BYTES);
    let header_values = |name: &str| {
        request
            .headers
            .entries()
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect::<Vec<_>>()
    };
    let key = if key_header == "authorization" {
        format!("Bearer {KEY}")
    } else {
        KEY.to_owned()
    };
    assert_eq!(header_values(key_header), [key.as_str()]);
    assert_eq!(
        header_values("x-opencode-session"),
        [fallback_header().as_str()]
    );
    assert!(
        request
            .headers
            .entries()
            .iter()
            .all(|(_, value)| value != "ignored-header")
    );
}

fn fallback_header() -> String {
    let mut hash = DefaultHasher::new();
    Some(KEY.to_owned()).hash(&mut hash);
    format!("nacho-{:016x}", hash.finish())
}

#[tokio::test]
async fn a_blank_session_keeps_streaming_but_uses_the_fallback_header_and_no_draft() {
    let host = TestHost::new().await;
    let fake = FakeHttp::streamed(HttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body: Box::pin(stream::iter([Ok(OPENAI_JSON.as_bytes().to_vec())])),
    });
    let adapter = OpenCodeGoAdapter::new(fake.clone(), ROOT).with_context(host.capture_context());
    let res = adapter
        .complete(&account(), complete_req("opencode-go", "glm-5.3", "  "))
        .await
        .unwrap();
    assert_eq!(res.content, "ok");
    let request = fake.request(true);
    assert_eq!(
        request.headers.get_ci("x-opencode-session"),
        Some(fallback_header().as_str())
    );
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["stream"], true);
    assert!(stream_puts(&host.log).is_empty());
}

#[tokio::test]
async fn gemini_rejects_path_delimiters_before_any_http_request() {
    let adapter = OpenCodeGoAdapter::new(Arc::new(FakeHttp::default()), ROOT);
    for suffix in [
        "/other",
        "\\other",
        "?x=y",
        "#fragment",
        "%2f",
        ":rpc",
        "two words",
        "🧀",
    ] {
        let model = format!("gemini-{suffix}");
        let req = complete_req("opencode-go", &model, "sid");
        let err = adapter.complete(&account(), req).await.unwrap_err();
        assert_eq!(
            err,
            VendorError::Other("invalid OpenCode Go Gemini model ID".to_owned())
        );
        assert!(!err.to_string().contains(&model));
    }
}

#[tokio::test]
async fn http_failures_preserve_retry_hints_only_on_429() {
    let quota = ErrorClassification::QuotaRefusal {
        retry_after: None,
        model_scoped: false,
    };
    let host = TestHost::new().await;
    for (status, kind) in [
        (401, ErrorClassification::Unauthorized),
        (402, quota),
        (
            429,
            ErrorClassification::QuotaRefusal {
                retry_after: Some(Duration::from_secs(99)),
                model_scoped: false,
            },
        ),
        (503, ErrorClassification::Transient),
        (404, ErrorClassification::Fatal),
    ] {
        let body = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{KEY}\"}}}}]}}\n");
        let fake = FakeHttp::streamed(HttpStreamResponse {
            status,
            headers: vec![("retry-after".to_owned(), "99".to_owned())],
            body: Box::pin(stream::iter([Ok(body.into_bytes())])),
        });
        let adapter = OpenCodeGoAdapter::new(fake, ROOT).with_context(host.capture_context());
        let err = adapter
            .complete(&account(), complete_req("opencode-go", "glm-5.3", "sid"))
            .await
            .unwrap_err();
        assert_eq!(adapter.classify_error(&err), kind);
        assert_eq!(
            err,
            VendorError::HttpStatus {
                status,
                code: format!("http_{status}"),
                message: format!("OpenCode Go returned HTTP {status}"),
                retry_after_secs: (status == 429).then_some(99),
            }
        );
    }
    assert!(stream_puts(&host.log).is_empty());
}

#[tokio::test]
async fn http_failures_classify_without_polling_the_body() {
    let host = TestHost::new().await;
    for (status, kind) in [
        (
            429,
            ErrorClassification::QuotaRefusal {
                retry_after: None,
                model_scoped: false,
            },
        ),
        (503, ErrorClassification::Transient),
    ] {
        let fake = FakeHttp::streamed(HttpStreamResponse {
            status,
            headers: Vec::new(),
            body: Box::pin(stream::poll_fn(|_| panic!("non-2xx body was polled"))),
        });
        let adapter = OpenCodeGoAdapter::new(fake, ROOT).with_context(host.capture_context());
        let err = adapter
            .complete(&account(), complete_req("opencode-go", "glm-5.3", "sid"))
            .await
            .unwrap_err();
        assert_eq!(adapter.classify_error(&err), kind);
        assert_eq!(
            err,
            VendorError::HttpStatus {
                status,
                code: format!("http_{status}"),
                message: format!("OpenCode Go returned HTTP {status}"),
                retry_after_secs: None,
            }
        );
    }
    assert!(stream_puts(&host.log).is_empty());
}

#[tokio::test]
async fn completion_429_preserves_numeric_retry_hints() {
    for streamed in [true, false] {
        for (hint, expected) in [
            (("Retry-After", "7"), Some(7)),
            (("retry-after-ms", "1500"), Some(2)),
            (("retry-after", "18446744073709551615"), Some(600)),
            (("retry-after", KEY), None),
        ] {
            let headers = vec![(hint.0.to_owned(), hint.1.to_owned())];
            let fake = if streamed {
                FakeHttp::streamed(HttpStreamResponse {
                    status: 429,
                    headers,
                    body: Box::pin(stream::poll_fn(|_| panic!("non-2xx body was polled"))),
                })
            } else {
                let mut reply = response(429, KEY.as_bytes());
                reply.headers = headers;
                FakeHttp::buffered(Ok(reply))
            };
            let adapter = OpenCodeGoAdapter::new(fake, ROOT);
            let mut req = complete_req("opencode-go", "glm-5.3", "sid");
            if !streamed {
                req.stream_session_id = None;
            }
            let err = adapter.complete(&account(), req).await.unwrap_err();
            assert_eq!(
                err,
                VendorError::HttpStatus {
                    status: 429,
                    code: "http_429".to_owned(),
                    message: "OpenCode Go returned HTTP 429".to_owned(),
                    retry_after_secs: expected,
                }
            );
            assert_eq!(
                adapter.classify_error(&err),
                ErrorClassification::QuotaRefusal {
                    retry_after: expected.map(Duration::from_secs),
                    model_scoped: false,
                }
            );
        }
    }
}

#[tokio::test]
async fn non_streaming_completion_classifies_429_before_reading_the_body() {
    let fake = FakeHttp::streamed(HttpStreamResponse {
        status: 429,
        headers: vec![("Retry-After".to_owned(), "30".to_owned())],
        body: Box::pin(stream::poll_fn(|_| panic!("non-2xx body was polled"))),
    });
    let adapter = OpenCodeGoAdapter::new(fake, ROOT);
    let mut req = complete_req("opencode-go", "glm-5.3", "unused");
    req.stream_session_id = None;
    let err = adapter.complete(&account(), req).await.unwrap_err();
    assert_eq!(
        err,
        VendorError::HttpStatus {
            status: 429,
            code: "http_429".to_owned(),
            message: "OpenCode Go returned HTTP 429".to_owned(),
            retry_after_secs: Some(30),
        }
    );
}

#[tokio::test]
async fn a_transport_failure_with_a_sensitive_url_is_redacted() {
    let fake = FakeHttp::buffered(Err(HttpClientError::Transport(format!("{ROOT}?key={KEY}"))));
    let adapter = OpenCodeGoAdapter::new(fake, ROOT);
    let mut req = complete_req("opencode-go", "gemini-test", "unused");
    req.stream_session_id = None;
    let err = adapter.complete(&account(), req).await.unwrap_err();
    assert_eq!(
        err,
        VendorError::Network("OpenCode Go HTTP request failed".to_owned())
    );
    assert_eq!(adapter.classify_error(&err), ErrorClassification::Transient);
}
