use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::agent::PreModelPayload;
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::llm::{CompleteReq, ModelConfig};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolReq;
use serde_json::{Value, json};

use crate::api::{self, ClientConfig};
use crate::host::{Host, HostError, HostFuture};

struct FakeHttpHost {
    status: u16,
    body: String,
    seen: Mutex<Vec<HttpRequest>>,
}

impl Host for FakeHttpHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if service != services::HTTP || method != "request" {
            return Box::pin(async { Err(HostError::new("unknown", "unexpected call")) });
        }
        let req: HttpRequest = match serde_json::from_value(input) {
            Ok(req) => req,
            Err(err) => return Box::pin(async move { Err(HostError::new("decode", err.to_string())) }),
        };
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).push(req);
        let res = HttpResponse {
            status: self.status,
            headers: BTreeMap::new(),
            body: self.body.clone(),
        };
        let encoded = serde_json::to_value(&res)
            .map_err(|err| HostError::new("encode", err.to_string()));
        Box::pin(async move { encoded })
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

#[test]
fn invoke_tool_forwards_over_service_http_with_bearer() {
    let host = FakeHttpHost {
        status: 200,
        body: json!({
            "ok": true,
            "result": {"ok": true, "summary": "post sent", "output": "{}"}
        })
        .to_string(),
        seen: Mutex::new(Vec::new()),
    };
    let cfg = ClientConfig {
        bridge_url: "http://127.0.0.1:9999/".to_owned(),
        token: "tok-secret".to_owned(),
        room_id: "r1".to_owned(),
        session_id: "s1".to_owned(),
    };
    let res = block_on(api::invoke_tool(
        &host,
        &cfg,
        InvokeToolReq {
            session_id: "ignored".to_owned(),
            tool_name: "post".to_owned(),
            arguments: json!({"text": "hi"}),
        },
    ))
    .unwrap();
    assert!(res.ok);
    let seen = host.seen.lock().unwrap();
    assert_eq!(seen[0].url, "http://127.0.0.1:9999/link/call");
    assert_eq!(
        seen[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer tok-secret")
    );
    let sent: Value = serde_json::from_str(seen[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(sent["service"], "service.dyna_rooms");
    assert_eq!(sent["method"], "link_tool");
    assert_eq!(sent["payload"]["tool_name"], "post");
}

fn link_config() -> ClientConfig {
    ClientConfig {
        bridge_url: "http://127.0.0.1:9999".to_owned(),
        token: "tok-secret".to_owned(),
        room_id: "r1".to_owned(),
        session_id: "s1".to_owned(),
    }
}

fn complete_req() -> CompleteReq {
    CompleteReq {
        config: ModelConfig {
            provider: "service.dyna_profiles".to_owned(),
            model: "default".to_owned(),
            base_url: None,
            api_key: None,
            max_tokens: None,
            reasoning_effort: None,
        },
        messages: Vec::new(),
        tools: Vec::new(),
        stream_session_id: None,
    }
}

#[test]
fn complete_forwards_to_the_hosts_profiles_link_complete() {
    let host = FakeHttpHost {
        status: 200,
        body: json!({
            "ok": true,
            "result": {"content": "from host", "finish_reason": "stop"}
        })
        .to_string(),
        seen: Mutex::new(Vec::new()),
    };
    let res = block_on(api::complete(&host, &link_config(), complete_req())).unwrap();
    assert_eq!(res.content, "from host");
    let seen = host.seen.lock().unwrap();
    assert_eq!(seen[0].url, "http://127.0.0.1:9999/link/call");
    let sent: Value = serde_json::from_str(seen[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(sent["service"], "service.dyna_profiles");
    assert_eq!(sent["method"], "link_complete");
    assert_eq!(sent["payload"]["config"]["model"], "default");
}

#[test]
fn complete_returns_the_hosts_error_code_and_message() {
    let host = FakeHttpHost {
        status: 500,
        body: json!({"ok": false, "code": "no_profile", "message": "no profile to run on"}).to_string(),
        seen: Mutex::new(Vec::new()),
    };
    let err = block_on(api::complete(&host, &link_config(), complete_req())).unwrap_err();
    assert_eq!(err.code, "no_profile");
    assert_eq!(err.message, "no profile to run on");
    let gateway = FakeHttpHost {
        status: 413,
        body: "length limit exceeded".to_owned(),
        seen: Mutex::new(Vec::new()),
    };
    let err = block_on(api::complete(&gateway, &link_config(), complete_req())).unwrap_err();
    assert_eq!(err.code, "link_error");
    assert!(err.message.contains("413"));
}

#[test]
fn pre_model_appends_returned_messages_over_service_http() {
    let host = FakeHttpHost {
        status: 200,
        body: json!({
            "ok": true,
            "result": {"append": [{"content": "live context"}]}
        })
        .to_string(),
        seen: Mutex::new(Vec::new()),
    };
    let cfg = ClientConfig {
        bridge_url: "http://127.0.0.1:9999".to_owned(),
        token: "tok-secret".to_owned(),
        room_id: "r1".to_owned(),
        session_id: "s1".to_owned(),
    };
    let updated = block_on(api::on_pre_model(
        &host,
        &cfg,
        PreModelPayload {
            session_id: "s1".to_owned(),
            turn_id: 1,
            step: 0,
            messages: Vec::new(),
        },
    ));
    assert_eq!(updated.messages.len(), 1);
    assert_eq!(updated.messages[0].content, "live context");
    let seen = host.seen.lock().unwrap();
    assert_eq!(seen[0].url, "http://127.0.0.1:9999/link/call");
    let sent: Value = serde_json::from_str(seen[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(sent["service"], "service.dyna_rooms");
    assert_eq!(sent["method"], "link_pre_model");
}
