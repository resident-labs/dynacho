#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::agent::{PreModelMessage, PreModelPayload, SystemPromptPayload, SystemPromptSection};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::llm::{CompleteReq, ModelConfig, ToolDef};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, RegisterToolReq};
use serde_json::{Value, json};

use crate::api::{self, ClientConfig, LinkForwardReq, LinkRoutes, LinkService};
use crate::host::{Host, HostError, HostFuture};

enum Reply {
    Status(u16, Value),
    Fail(&'static str),
}

struct FakeHost {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<HttpRequest>>,
    registered: Mutex<Vec<RegisterToolReq>>,
    unregistered: Mutex<Vec<String>>,
    tools_calls: Mutex<Vec<String>>,
    kv: Mutex<BTreeMap<(String, String), Value>>,
}

impl FakeHost {
    fn answering(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            requests: Mutex::new(Vec::new()),
            registered: Mutex::new(Vec::new()),
            unregistered: Mutex::new(Vec::new()),
            tools_calls: Mutex::new(Vec::new()),
            kv: Mutex::new(BTreeMap::new()),
        }
    }

    fn storage(&self, method: &str, input: &Value) -> Value {
        let key = (
            input["namespace"].as_str().unwrap_or("").to_owned(),
            input["key"].as_str().unwrap_or("").to_owned(),
        );
        let mut kv = self.kv.lock().unwrap_or_else(|err| err.into_inner());
        if method == "kv_put" {
            kv.insert(key, input["value"].clone());
            return json!({"ok": true});
        }
        json!({"value": kv.get(&key).cloned()})
    }

    fn sent(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .map(|req| serde_json::from_str(req.body.as_deref().unwrap_or("")).unwrap())
            .collect()
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if service == services::TOOLS {
            self.tools_calls
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(method.to_owned());
            if method == "register_tool" {
                let req: RegisterToolReq = serde_json::from_value(input).unwrap();
                self.registered
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push(req);
            } else if method == "unregister_plugin" {
                let plugin_id = input["plugin_id"].as_str().unwrap_or("").to_owned();
                self.unregistered
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push(plugin_id);
            }
            return Box::pin(async { Ok(Value::Null) });
        }
        if service == services::STORAGE {
            let out = self.storage(method, &input);
            return Box::pin(async move { Ok(out) });
        }
        if service != services::HTTP || method != "request" {
            return Box::pin(async { Err(HostError::new("unknown", "unexpected call")) });
        }
        let req: HttpRequest = match serde_json::from_value(input) {
            Ok(req) => req,
            Err(err) => {
                return Box::pin(async move { Err(HostError::new("decode", err.to_string())) });
            }
        };
        self.requests
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(req);
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .pop_front()
            .unwrap_or(Reply::Fail("no_reply"));
        Box::pin(async move {
            match reply {
                Reply::Fail(code) => Err(HostError::new(code, code)),
                Reply::Status(status, body) => {
                    let res = HttpResponse {
                        status,
                        headers: BTreeMap::new(),
                        body: body.to_string(),
                    };
                    serde_json::to_value(&res)
                        .map_err(|err| HostError::new("encode", err.to_string()))
                }
            }
        })
    }
}

mod applied_step;

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn config() -> ClientConfig {
    ClientConfig {
        bridge_url: "http://127.0.0.1:9999/".to_owned(),
        token: "tok-secret".to_owned(),
    }
}

fn tool(name: &str) -> ToolDef {
    ToolDef {
        name: name.to_owned(),
        description: format!("{name} tool"),
        parameters: json!({"type": "object"}),
    }
}

fn routes(list: Value) -> LinkRoutes {
    serde_json::from_value::<Vec<LinkService>>(list)
        .unwrap()
        .into()
}

fn services_list() -> Value {
    json!([
        {
            "service": "service.dyna_rooms",
            "defs": [tool("post"), tool("session")]
        },
        {
            "service": "service.dyna_ops",
            "defs": [tool("question")]
        }
    ])
}

#[test]
fn each_configure_registers_the_host_s_tools_in_the_same_order_after_clearing_the_old_ones() {
    let host = FakeHost::answering(vec![
        Reply::Status(200, json!({ "ok": true, "result": services_list() })),
        Reply::Status(200, json!({ "ok": true, "result": services_list() })),
    ]);
    let first = block_on(api::fetch_routes(&host, &config())).unwrap();
    block_on(api::register_tools(&host, &first));
    let second = block_on(api::fetch_routes(&host, &config())).unwrap();
    block_on(api::register_tools(&host, &second));
    let registered = host.registered.lock().unwrap();
    let half = registered.len() / 2;
    let names: Vec<&str> = registered.iter().map(|req| req.def.name.as_str()).collect();
    assert_eq!(names[..half], names[half..]);
    assert_eq!(names, ["post", "session", "question", "post", "session", "question"]);
    assert_eq!(
        *host.unregistered.lock().unwrap(),
        ["dyna.link-client", "dyna.link-client"]
    );
    assert_eq!(
        host.tools_calls.lock().unwrap().first().map(String::as_str),
        Some("unregister_plugin")
    );
}

#[test]
fn the_tools_list_registers_every_def_under_the_client_and_routes_each_invoke_to_its_owner() {
    let host = FakeHost::answering(vec![
        Reply::Status(200, json!({ "ok": true, "result": services_list() })),
        Reply::Status(
            200,
            json!({ "ok": true, "result": {"ok": true, "summary": "asked", "output": ""} }),
        ),
        Reply::Status(
            200,
            json!({ "ok": true, "result": {"ok": true, "summary": "posted", "output": ""} }),
        ),
    ]);
    let routes = block_on(api::fetch_routes(&host, &config())).unwrap();
    block_on(api::register_tools(&host, &routes));
    let registered = host.registered.lock().unwrap();
    let names: Vec<&str> = registered.iter().map(|req| req.def.name.as_str()).collect();
    assert_eq!(names, ["post", "session", "question"]);
    assert!(registered.iter().all(
        |req| req.plugin_id == "dyna.link-client" && req.service == "service.dyna_link_client"
    ));
    drop(registered);
    let question = block_on(api::invoke_tool(
        &host,
        &config(),
        &routes,
        InvokeToolReq {
            session_id: "s1".to_owned(),
            tool_name: "question".to_owned(),
            arguments: json!({"text": "why"}),
        },
    ))
    .unwrap();
    assert!(question.ok);
    let post = block_on(api::invoke_tool(
        &host,
        &config(),
        &routes,
        InvokeToolReq {
            session_id: "s1".to_owned(),
            tool_name: "post".to_owned(),
            arguments: json!({"text": "hi"}),
        },
    ))
    .unwrap();
    assert!(post.ok);
    let sent = host.sent();
    assert_eq!(sent[0]["service"], "host");
    assert_eq!(sent[0]["method"], "tools");
    assert_eq!(sent[1]["service"], "service.dyna_ops");
    assert_eq!(sent[1]["method"], "link_tool");
    assert_eq!(sent[1]["payload"]["tool_name"], "question");
    assert_eq!(sent[2]["service"], "service.dyna_rooms");
    assert_eq!(sent[2]["payload"]["arguments"]["text"], "hi");
}

#[test]
fn a_tool_nobody_offers_fails_without_a_link_call() {
    let host = FakeHost::answering(Vec::new());
    let routes = LinkRoutes::from(Vec::new());
    let res = block_on(api::invoke_tool(
        &host,
        &config(),
        &routes,
        InvokeToolReq {
            session_id: "s1".to_owned(),
            tool_name: "post".to_owned(),
            arguments: json!({}),
        },
    ))
    .unwrap();
    assert!(!res.ok);
    assert!(res.summary.contains("not offered"));
    assert!(host.sent().is_empty());
}

#[test]
fn a_refused_link_call_is_a_tool_failure_with_the_status() {
    let host = FakeHost::answering(vec![Reply::Status(
        401,
        json!({
            "ok": false, "code": "unauthorized", "message": "invalid link token"
        }),
    )]);
    let routes = routes(services_list());
    let res = block_on(api::invoke_tool(
        &host,
        &config(),
        &routes,
        InvokeToolReq {
            session_id: "s1".to_owned(),
            tool_name: "post".to_owned(),
            arguments: json!({}),
        },
    ))
    .unwrap();
    assert!(!res.ok);
    assert_eq!(res.summary, "link error (401): invalid link token");
}

#[test]
fn pre_model_posts_to_the_host_route_once_and_appends_its_messages() {
    let host = FakeHost::answering(vec![Reply::Status(
        200,
        json!({ "ok": true, "result": {"session_id": "s1", "turn_id": 1, "step": 0, "messages": [{"content": "live context"}, {"content": "prompt update"}]} }),
    )]);
    let updated = block_on(api::on_pre_model(
        &host,
        &config(),
        PreModelPayload {
            session_id: "s1".to_owned(),
            turn_id: 1,
            step: 0,
            messages: vec![PreModelMessage {
                content: "steered".to_owned(),
                images: Vec::new(),
                attachments: Vec::new(),
                visible: true,
            }],
        },
    ));
    let contents: Vec<&str> = updated
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(contents, ["steered", "live context", "prompt update"]);
    let sent = host.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["service"], "host");
    assert_eq!(sent[0]["method"], "pre_model");
    assert_eq!(sent[0]["payload"]["messages"].as_array().unwrap().len(), 1);
}

#[test]
fn pre_model_keeps_the_payload_when_the_host_does_not_answer() {
    let host = FakeHost::answering(vec![Reply::Status(
        500,
        json!({ "ok": false, "code": "link_error", "message": "boom" }),
    )]);
    let updated = block_on(api::on_pre_model(
        &host,
        &config(),
        PreModelPayload {
            session_id: "s1".to_owned(),
            turn_id: 1,
            step: 0,
            messages: Vec::new(),
        },
    ));
    assert!(updated.messages.is_empty());
}

fn section(id: &str, content: &str) -> SystemPromptSection {
    SystemPromptSection {
        id: id.to_owned(),
        priority: 10,
        content: content.to_owned(),
    }
}

fn box_prompt() -> SystemPromptPayload {
    SystemPromptPayload {
        session_id: "box-session".to_owned(),
        base: "You are Nacho.".to_owned(),
        sections: vec![section("nacho.projects", "Active project: box at /work")],
    }
}

#[test]
fn system_prompt_takes_the_hosts_base_and_sections_and_keeps_the_box_sections_by_id() {
    let host = FakeHost::answering(vec![Reply::Status(
        200,
        json!({ "ok": true, "result": {
            "session_id": "host-session",
            "base": "You are a Dyna agent.",
            "sections": [
                section("nacho.projects", "Active project: host at /home/owner/x"),
                section("dyna.context", "<dyna_time>02:00 UTC</dyna_time>"),
                section("dyna.agents-md", "AGENTS.md")
            ]
        }}),
    )]);
    let merged = block_on(api::on_system_prompt(&host, &config(), box_prompt())).unwrap();
    assert_eq!(merged.session_id, "box-session");
    assert_eq!(merged.base, "You are a Dyna agent.");
    let ids: Vec<&str> = merged.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["nacho.projects", "dyna.context", "dyna.agents-md"]);
    assert_eq!(merged.sections[0].content, "Active project: box at /work");
    let sent = host.sent();
    assert_eq!(sent[0]["service"], "host");
    assert_eq!(sent[0]["method"], "system_prompt");
    assert_eq!(sent[0]["payload"]["session_id"], "box-session");
}

#[test]
fn system_prompt_fails_after_three_tries_when_the_host_does_not_answer() {
    let host = FakeHost::answering(vec![
        Reply::Fail("http_connect"),
        Reply::Fail("http_connect"),
        Reply::Fail("http_connect"),
    ]);
    let err = block_on(api::on_system_prompt(&host, &config(), box_prompt())).unwrap_err();
    assert_eq!(err.code, "http_connect");
    assert_eq!(host.sent().len(), 3);
}

#[test]
fn system_prompt_passes_the_hosts_refusal_through_once() {
    let host = FakeHost::answering(vec![Reply::Status(
        500,
        json!({
            "ok": false, "code": "prompt_failed", "message": "a section failed"
        }),
    )]);
    let err = block_on(api::on_system_prompt(&host, &config(), box_prompt())).unwrap_err();
    assert_eq!(err.code, "prompt_failed");
    assert_eq!(err.message, "a section failed");
    assert_eq!(host.sent().len(), 1);
}

fn complete_req() -> CompleteReq {
    CompleteReq {
        config: ModelConfig {
            provider: "service.dyna_profiles".to_owned(),
            model: "default".to_owned(),
            base_url: None,
            api_key: None,
            account_id: None,
            max_tokens: None,
            reasoning_effort: None,
        },
        messages: Vec::new(),
        tools: Vec::new(),
        stream_session_id: None,
        headers: Default::default(),
    }
}

#[test]
fn complete_forwards_to_the_hosts_profiles_link_complete() {
    let host = FakeHost::answering(vec![Reply::Status(
        200,
        json!({ "ok": true, "result": {"content": "from host", "finish_reason": "stop"} }),
    )]);
    let res = block_on(api::complete(&host, &config(), complete_req())).unwrap();
    assert_eq!(res.content, "from host");
    let sent = host.sent();
    assert_eq!(sent[0]["service"], "service.dyna_profiles");
    assert_eq!(sent[0]["method"], "link_complete");
    assert_eq!(sent[0]["payload"]["config"]["model"], "default");
}

#[test]
fn complete_returns_the_hosts_error_code_and_message() {
    let host = FakeHost::answering(vec![Reply::Status(
        500,
        json!({"ok": false, "code": "no_profile", "message": "no profile to run on"}),
    )]);
    let err = block_on(api::complete(&host, &config(), complete_req())).unwrap_err();
    assert_eq!(err.code, "no_profile");
    assert_eq!(err.message, "no profile to run on");
    let gateway = FakeHost::answering(vec![Reply::Status(413, json!("length limit exceeded"))]);
    let err = block_on(api::complete(&gateway, &config(), complete_req())).unwrap_err();
    assert_eq!(err.code, "link_error");
    assert!(err.message.contains("413"));
}

#[test]
fn nothing_is_sent_while_the_client_is_not_configured() {
    let host = FakeHost::answering(Vec::new());
    let err = block_on(api::fetch_routes(&host, &ClientConfig::default())).unwrap_err();
    assert_eq!(err.code, "not_configured");
    assert!(host.sent().is_empty());
}

#[test]
fn call_forwards_service_method_and_payload_and_returns_json() {
    let host = FakeHost::answering(vec![Reply::Status(
        200,
        json!({ "ok": true, "result": { "from": { "kind": "owner", "name": "owner" } } }),
    )]);
    let req = LinkForwardReq {
        service: " service.dyna_rooms ".to_owned(),
        method: " link_interrupt ".to_owned(),
        payload: json!({ "extra": 1 }),
    };
    let res = block_on(api::call(&host, &config(), req)).unwrap();
    assert_eq!(res["from"]["kind"], "owner");
    let sent = host.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["service"], "service.dyna_rooms");
    assert_eq!(sent[0]["method"], "link_interrupt");
    assert_eq!(sent[0]["payload"], json!({ "extra": 1 }));
}

#[test]
fn call_returns_link_error_code_and_message() {
    let host = FakeHost::answering(vec![Reply::Status(
        403,
        json!({ "ok": false, "code": "forbidden", "message": "method not allowed" }),
    )]);
    let req = LinkForwardReq {
        service: "service.dyna_rooms".to_owned(),
        method: "link_wake".to_owned(),
        payload: json!({}),
    };
    let err = block_on(api::call(&host, &config(), req)).unwrap_err();
    assert_eq!(err.code, "forbidden");
    assert_eq!(err.message, "method not allowed");
}

#[test]
fn call_rejects_empty_service_or_method() {
    let host = FakeHost::answering(Vec::new());
    let empty_service = LinkForwardReq {
        service: "   ".to_owned(),
        method: "link_wake".to_owned(),
        payload: Value::Null,
    };
    let err = block_on(api::call(&host, &config(), empty_service)).unwrap_err();
    assert_eq!(err.code, "invalid_request");

    let empty_method = LinkForwardReq {
        service: "service.dyna_rooms".to_owned(),
        method: String::new(),
        payload: Value::Null,
    };
    let err = block_on(api::call(&host, &config(), empty_method)).unwrap_err();
    assert_eq!(err.code, "invalid_request");
    assert!(host.sent().is_empty());
}
