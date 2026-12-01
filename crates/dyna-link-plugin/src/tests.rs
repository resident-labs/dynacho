use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::agent::SystemPromptPayload;
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_contracts::topics;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::api::{self, CallMeta, LinkState};
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::http;
use crate::manifest::SERVICE;
use crate::models::{
    AllowRes, EndpointRes, LinkEnvelope, MintTokenRes, RevokeSessionRes, TokenRecord,
};
use crate::store;

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    forwarded: Mutex<Vec<(String, String, LinkEnvelope)>>,
    emitted: Mutex<Vec<(String, Value)>>,
    failing: Vec<&'static str>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            _ => {
                let env: LinkEnvelope = decode(input)?;
                if self.failing.contains(&service) {
                    return Err(HostError::new("service_not_found", service));
                }
                self.forwarded
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((service.to_owned(), method.to_owned(), env.clone()));
                if method == "link_tool_defs" {
                    return Ok(json!([{
                        "name": format!("{service}-tool"),
                        "description": "forwarded",
                        "parameters": {"type": "object"}
                    }]));
                }
                Ok(json!({
                    "echo_session": env.session_id,
                    "echo_room": env.room_id,
                    "echo_payload": env.payload
                }))
            }
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let value = guard.get(&(req.namespace, req.key)).cloned();
        encode(&KvGetRes { value })
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let req: KvListReq = decode(input)?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let entries = guard
            .iter()
            .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
            .map(|((_, k), v)| KvEntry {
                key: k.clone(),
                value: v.clone(),
            })
            .collect();
        encode(&KvListRes { entries })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        self.kv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((req.namespace, req.key), req.value);
        Ok(json!({ "ok": true }))
    }

    fn kv_delete(&self, input: Value) -> Result<Value, HostError> {
        let req: KvDeleteReq = decode(input)?;
        self.kv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(req.namespace, req.key));
        Ok(json!({ "ok": true }))
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let res = self.handle(service, method, input);
        Box::pin(async move { res })
    }

    fn now_ms(&self) -> i64 {
        1_700_000_000_000
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        let mut payload: SystemPromptPayload = decode(data).unwrap();
        self.emitted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((topic.to_owned(), serde_json::to_value(&payload).unwrap()));
        payload.base = "You are a Dyna agent.".to_owned();
        let out = serde_json::to_value(&payload).unwrap();
        Box::pin(async move { Ok(out) })
    }
}

async fn call_link(
    state: &LinkState,
    host: &FakeHost,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let meta = CallMeta {
        service: SERVICE,
        method,
    };
    api::dispatch(state, host, meta, input).await
}

async fn send_raw_http(
    addr: std::net::SocketAddr,
    raw_req: &str,
) -> Result<String, std::io::Error> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(raw_req.as_bytes()).await?;
    let mut out = Vec::new();
    stream.read_to_end(&mut out).await?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

async fn revoke_as_rooms(state: &LinkState, host: &FakeHost, session_id: &str) -> RevokeSessionRes {
    let res = call_link(
        state,
        host,
        "revoke_session",
        json!({ "session_id": session_id }),
    )
    .await
    .unwrap();
    decode(res).unwrap()
}

#[tokio::test]
async fn mint_and_revoke_round_trip() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();
    let mint_req = json!({ "room_id": "r1", "session_id": "s1" });

    let minted: MintTokenRes = decode(
        call_link(&state, &host, "mint_token", mint_req)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(minted.url, "http://127.0.0.1:9999");
    assert_eq!(minted.token.len(), 64);

    let ep: EndpointRes = decode(
        call_link(&state, &host, "endpoint", Value::Null)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ep.url, "http://127.0.0.1:9999");

    assert_eq!(revoke_as_rooms(&state, &host, "s1").await.revoked, 1);
    assert_eq!(revoke_as_rooms(&state, &host, "s1").await.revoked, 0);
}

#[tokio::test]
async fn allow_rejects_self_and_records_the_owner_plugin() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();

    assert_eq!(
        call_link(
            &state,
            &host,
            "allow",
            json!({"plugin_id": "dyna.rooms", "service": SERVICE, "methods": ["mint_token"]}),
        )
        .await
        .unwrap_err()
        .code,
        "forbidden"
    );
    let ok: AllowRes = decode(
        call_link(
            &state,
            &host,
            "allow",
            json!({"plugin_id": "dyna.rooms", "service": "service.dyna_rooms", "methods": ["link_tool"]}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(ok.allowed);
    let record = crate::store::get_allow(&host, "service.dyna_rooms")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.owner_plugin, "dyna.rooms");
}

#[tokio::test]
async fn link_call_enforces_auth_allowlist_envelope_stamping_and_revocation() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();
    let minted: MintTokenRes = decode(
        call_link(
            &state,
            &host,
            "mint_token",
            json!({"room_id": "room_1", "session_id": "ses_worker"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let _ = call_link(
        &state,
        &host,
        "allow",
        json!({"plugin_id": "dyna.rooms", "service": "service.dyna_rooms", "methods": ["link_tool"]}),
    )
    .await
    .unwrap();

    let body = serde_json::to_vec(&json!({
        "service": "service.dyna_rooms",
        "method": "link_tool",
        "payload": {"session_id": "spoofed", "tool_name": "post"}
    }))
    .unwrap();
    assert_eq!(http::handle_link_call(&host, None, &body).await.0, 401);

    let auth = format!("Bearer {}", minted.token);
    let blocked = serde_json::to_vec(
        &json!({"service": "service.storage", "method": "kv_get", "payload": {}}),
    )
    .unwrap();
    assert_eq!(
        http::handle_link_call(&host, Some(&auth), &blocked).await.0,
        403
    );

    let (status, resp) = http::handle_link_call(&host, Some(&auth), &body).await;
    assert_eq!(status, 200);
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["result"]["echo_session"], "ses_worker");
    assert_eq!(resp["result"]["echo_room"], "room_1");

    let _ = call_link(
        &state,
        &host,
        "revoke_session",
        json!({"session_id": "ses_worker"}),
    )
    .await
    .unwrap();
    assert_eq!(
        http::handle_link_call(&host, Some(&auth), &body).await.0,
        401
    );
}

#[tokio::test]
async fn plugin_deactivated_removes_owned_allowlist_entries() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();
    let _ = call_link(
        &state,
        &host,
        "allow",
        json!({"plugin_id": "dyna.rooms", "service": "service.dyna_rooms", "methods": ["link_tool"]}),
    )
    .await
    .unwrap();
    let _ = call_link(
        &state,
        &host,
        "allow",
        json!({"plugin_id": "dyna.goals", "service": "service.dyna_goals", "methods": ["set"]}),
    )
    .await
    .unwrap();

    let removed = api::on_plugin_deactivated(&state, &host, "dyna.rooms")
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert!(
        crate::store::get_allow(&host, "service.dyna_rooms")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        crate::store::get_allow(&host, "service.dyna_goals")
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn loopback_http_health_and_call_round_trip() {
    let host = Arc::new(FakeHost::default());
    let server = http::spawn_server("127.0.0.1:0", Arc::clone(&host))
        .await
        .unwrap();
    let state = LinkState::new(format!("http://{}", server.addr));
    let minted: MintTokenRes = decode(
        call_link(
            &state,
            &host,
            "mint_token",
            json!({"room_id": "r_http", "session_id": "s_http"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let _ = call_link(
        &state,
        &host,
        "allow",
        json!({"plugin_id": "dyna.rooms", "service": "service.dyna_rooms", "methods": ["link_tool"]}),
    )
    .await
    .unwrap();

    let health = send_raw_http(
        server.addr,
        &format!(
            "GET /link/health HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            server.addr
        ),
    )
    .await
    .unwrap();
    assert!(health.contains("200 OK") && health.contains("\"ok\":true"));

    let payload = json!({
        "service": "service.dyna_rooms",
        "method": "link_tool",
        "payload": {"ping": 1}
    })
    .to_string();
    let req = format!(
        "POST /link/call HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        server.addr,
        minted.token,
        payload.len(),
        payload
    );
    let resp = send_raw_http(server.addr, &req).await.unwrap();
    assert!(resp.contains("200 OK") && resp.contains("\"echo_session\":\"s_http\""));
}

#[tokio::test]
async fn mint_token_rejects_session_ids_with_a_colon() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();
    let err = call_link(
        &state,
        &host,
        "mint_token",
        json!({ "room_id": "r1", "session_id": "a:b" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "invalid_input");
}

async fn mint_as_rooms(state: &LinkState, host: &FakeHost, session_id: &str) -> TokenRecord {
    let minted: MintTokenRes = decode(
        call_link(
            state,
            host,
            "mint_token",
            json!({"room_id": "r1", "session_id": session_id}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    store::get_token_by_raw(host, &minted.token)
        .await
        .unwrap()
        .unwrap()
}

async fn allow_service(state: &LinkState, host: &FakeHost, service: &str, methods: Value) {
    call_link(
        state,
        host,
        "allow",
        json!({"plugin_id": "dyna.test", "service": service, "methods": methods}),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn host_tools_skips_a_service_whose_defs_fail_and_keeps_the_rest() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost {
        failing: vec!["service.dyna_ops"],
        ..Default::default()
    };
    allow_service(
        &state,
        &host,
        "service.dyna_ops",
        json!(["link_tool", "link_tool_defs"]),
    )
    .await;
    allow_service(
        &state,
        &host,
        "service.dyna_rooms",
        json!(["link_tool", "link_tool_defs"]),
    )
    .await;
    let token = mint_as_rooms(&state, &host, "s1").await;
    let listed: Vec<api::LinkToolDefs> = decode(
        api::host_route(&host, &token, "tools", Value::Null)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].service, "service.dyna_ops");
    assert!(listed[0].defs.is_empty());
    assert_eq!(listed[0].methods, ["link_tool", "link_tool_defs"]);
    assert_eq!(listed[1].service, "service.dyna_rooms");
    assert_eq!(listed[1].defs[0].name, "service.dyna_rooms-tool");
}

#[tokio::test]
async fn host_tools_collects_the_defs_of_every_allowlisted_service_sorted_by_name() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();
    allow_service(
        &state,
        &host,
        "service.dyna_ops",
        json!(["link_tool", "link_tool_defs"]),
    )
    .await;
    allow_service(
        &state,
        &host,
        "service.dyna_rooms",
        json!(["link_tool", "link_pre_model", "link_tool_defs"]),
    )
    .await;
    allow_service(
        &state,
        &host,
        "service.dyna_profiles",
        json!(["link_complete"]),
    )
    .await;
    let token = mint_as_rooms(&state, &host, "s1").await;
    let listed: Vec<api::LinkToolDefs> = decode(
        api::host_route(&host, &token, "tools", Value::Null)
            .await
            .unwrap(),
    )
    .unwrap();
    let names: Vec<&str> = listed.iter().map(|s| s.service.as_str()).collect();
    assert_eq!(
        names,
        [
            "service.dyna_ops",
            "service.dyna_profiles",
            "service.dyna_rooms"
        ]
    );
    assert_eq!(listed[0].defs[0].name, "service.dyna_ops-tool");
    assert_eq!(listed[1].defs.len(), 0);
    assert_eq!(listed[1].methods, ["link_complete"]);
    assert_eq!(listed[2].defs[0].name, "service.dyna_rooms-tool");
    assert_eq!(
        listed[2].methods,
        ["link_tool", "link_pre_model", "link_tool_defs"]
    );
    let forwarded = host.forwarded.lock().unwrap();
    assert_eq!(forwarded.len(), 2);
    assert_eq!(forwarded[0].1, "link_tool_defs");
    assert_eq!(forwarded[0].2.session_id, "s1");
}

#[tokio::test]
async fn host_system_prompt_emits_for_the_token_session_with_the_box_base_and_no_box_sections() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();
    let token = mint_as_rooms(&state, &host, "s1").await;
    let answer = api::host_route(
        &host,
        &token,
        "system_prompt",
        json!({
            "session_id": "box-local-id",
            "base": "You are Nacho.",
            "sections": [{"id": "nacho.projects", "priority": 10, "content": "Active project: box"}]
        }),
    )
    .await
    .unwrap();
    let payload: SystemPromptPayload = decode(answer).unwrap();
    assert_eq!(payload.base, "You are a Dyna agent.");
    assert!(payload.sections.is_empty(), "{:?}", payload.sections);
    let emitted = host.emitted.lock().unwrap();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].0, topics::AGENT_SYSTEM_PROMPT);
    let sent: SystemPromptPayload = decode(emitted[0].1.clone()).unwrap();
    assert_eq!(sent.session_id, "s1");
    assert_eq!(sent.base, "You are Nacho.");
    assert!(
        sent.sections.is_empty(),
        "the box's sections reached the host: {:?}",
        sent.sections
    );
}

#[tokio::test]
async fn host_route_rejects_unknown_methods() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();
    let token = mint_as_rooms(&state, &host, "s1").await;
    let err = api::host_route(&host, &token, "steer", Value::Null)
        .await
        .unwrap_err();
    assert_eq!(err.code, "unknown_method");
}

#[tokio::test]
async fn loopback_http_serves_the_host_route_before_the_allowlist() {
    let host = Arc::new(FakeHost::default());
    let server = http::spawn_server("127.0.0.1:0", Arc::clone(&host))
        .await
        .unwrap();
    let state = LinkState::new(format!("http://{}", server.addr));
    let minted: MintTokenRes = decode(
        call_link(
            &state,
            &host,
            "mint_token",
            json!({"room_id": "r_http", "session_id": "s_http"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let payload = json!({ "service": "host", "method": "tools", "payload": null }).to_string();
    let req = format!(
        "POST /link/call HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        server.addr,
        minted.token,
        payload.len(),
        payload
    );
    let resp = send_raw_http(server.addr, &req).await.unwrap();
    assert!(
        resp.contains("200 OK") && resp.contains("\"result\":[]"),
        "{resp}"
    );
    let forged = json!({ "service": "host", "method": "tools", "payload": null }).to_string();
    let req = format!(
        "POST /link/call HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        server.addr,
        forged.len(),
        forged
    );
    let resp = send_raw_http(server.addr, &req).await.unwrap();
    assert!(resp.contains("401 Unauthorized"), "{resp}");
}
