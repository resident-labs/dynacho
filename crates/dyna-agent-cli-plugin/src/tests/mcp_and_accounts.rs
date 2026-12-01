use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use axum::routing::post;
use axum::{Json, Router};
use dyna_accounts_contracts::{
    ACCOUNT_CLEAR_LIMIT, ACCOUNTS_SNAPSHOT, AccountAction, AccountState, AccountsSnapshot,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::*;
use crate::api;
use crate::manifest::{
    PODMAN_SERVICE, PROFILES_SERVICE, ROOMS_SERVICE, TOOLS_SERVICE, TOPIC_ACCOUNT_SWITCH,
};
use crate::mcp::{self, McpRegistry, SessionMcpAuth};

async fn spawn_fake_link() -> (String, tokio::sync::oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/link/call",
        post(|Json(body): Json<Value>| async move {
            match (body["service"].as_str(), body["method"].as_str()) {
                (Some("host"), Some("tools")) => Json(json!({
                    "ok": true,
                    "result": [{
                        "service": ROOMS_SERVICE,
                        "defs": [{ "name": "post", "description": "post", "parameters": { "type": "object" } }]
                    }]
                })),
                (Some(ROOMS_SERVICE), Some("link_tool")) => Json(json!({
                    "ok": true,
                    "result": {
                        "ok": true,
                        "summary": "posted",
                        "output": format!("dyna:{}:{}", body["payload"]["tool_name"], body["payload"]["arguments"])
                    }
                })),
                _ => Json(json!({ "ok": false, "code": "unknown", "message": "unknown" })),
            }
        }),
    );
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    (format!("http://{addr}"), tx)
}

async fn post_mcp(url: &str, bearer: &str, body: Value) -> (u16, Value) {
    let http = wreq::Client::builder().build().unwrap();
    let resp = http
        .request(wreq::Method::POST, url)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(serde_json::to_vec(&body).unwrap())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let json = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
    (status, json)
}

fn make_mcp_auth(boxed: bool, link_url: &str) -> SessionMcpAuth {
    SessionMcpAuth {
        bearer: "secret123".to_owned(),
        boxed,
        link_url: link_url.to_owned(),
        link_token: "tok".to_owned(),
        vendor: FakeVendor::arc("fake-agy", true),
        in_flight: Arc::new(AtomicUsize::new(0)),
        dyna_tool_services: Arc::new(Mutex::new(HashMap::new())),
    }
}

fn turn_req(sid: &str, profile: &str) -> Value {
    json!({
        "session_id": sid,
        "prompt": "hi",
        "images": [],
        "model_config": { "provider": PROFILES_SERVICE, "model": profile },
        "max_steps": 12,
    })
}

async fn snapshot(state: &AgentCliState, host: &FakeHost) -> AccountsSnapshot {
    decode(
        api::dispatch(state, host, ACCOUNTS_SNAPSHOT, Value::Null)
            .await
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn mcp_dyna_roundtrip_and_bearer_auth() {
    let host = Arc::new(FakeHost::new());
    let (link_url, _link_stop) = spawn_fake_link().await;
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    registry.insert("s_box".to_owned(), make_mcp_auth(true, &link_url));

    let dyna_url = format!("http://{}/mcp/s_box/dyna", server.addr);
    let (status, unauth) = post_mcp(
        &dyna_url,
        "wrong",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(unauth["error"], "unauthorized");

    let (_, list) = post_mcp(
        &dyna_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await;
    assert_eq!(list["result"]["tools"][0]["name"], "post");

    let (_, call) = post_mcp(
        &dyna_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"post","arguments":{"text":"hi","toolSummary":"drop me"}}}),
    )
    .await;
    let text = call["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("dyna:\"post\"") && !text.contains("toolSummary"));
}

#[tokio::test]
async fn mcp_box_roundtrip_for_boxed_and_host_sessions() {
    let host = Arc::new(FakeHost::new());
    let (link_url, _link_stop) = spawn_fake_link().await;
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    registry.insert("s_box".to_owned(), make_mcp_auth(true, &link_url));
    registry.insert("s_host".to_owned(), make_mcp_auth(false, &link_url));

    let dyna_url = format!("http://{}/mcp/s_box/dyna", server.addr);
    let _ = post_mcp(&dyna_url, "secret123", json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;

    let box_url = format!("http://{}/mcp/s_box/box", server.addr);
    let (_, box_list) = post_mcp(&box_url, "secret123", json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let names: Vec<&str> = box_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["read_file"]);

    let (_, box_call) = post_mcp(
        &box_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"x","toolSummary":"strip"}}}),
    )
    .await;
    let box_text = box_call["result"]["content"][0]["text"].as_str().unwrap();
    assert!(box_text.contains("box:\"read_file\"") && !box_text.contains("toolSummary"));
    assert!(!host.calls_to(PODMAN_SERVICE, "box_call_service").is_empty());

    let host_url = format!("http://{}/mcp/s_host/box", server.addr);
    let (_, host_call) = post_mcp(
        &host_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"y"}}}),
    )
    .await;
    assert!(host_call["result"]["content"][0]["text"].as_str().unwrap().contains("host:\"read_file\""));
    assert!(!host.calls_to(TOOLS_SERVICE, "invoke").is_empty());
}

#[tokio::test]
async fn usage_limit_emits_account_switch_and_clear_limit_removes_hold() {
    let host = FakeHost::new();
    host.set_profile("neon", "fake-agy", "m");
    seed_account(&host, "acct_1", "fake-agy", true).await;
    seed_account(&host, "acct_2", "fake-agy", false).await;
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes
        .lock()
        .unwrap()
        .push_back(Err("QUOTA_RESET:1700003600".to_owned()));
    let state = test_state("switch", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let err = api::dispatch(&state, &host, "run_turn", turn_req("ses_sw", "neon"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "account_switch");
    assert!(
        host.events
            .lock()
            .unwrap()
            .iter()
            .any(|(topic, data)| topic == TOPIC_ACCOUNT_SWITCH && data["from_account_id"] == "acct_1")
    );

    let snap = snapshot(&state, &host).await;
    let acct1 = snap.accounts.iter().find(|a| a.id == "acct_1").unwrap();
    assert!(acct1.state_detail.as_deref().unwrap().starts_with("limit reached, resumes "));
    assert!(acct1.actions.contains(&AccountAction::ClearLimit));

    let _ = api::dispatch(&state, &host, ACCOUNT_CLEAR_LIMIT, json!({ "account_id": "acct_1" }))
        .await
        .unwrap();
    let after = snapshot(&state, &host).await;
    let acct1_after = after.accounts.iter().find(|a| a.id == "acct_1").unwrap();
    assert!(acct1_after.state_detail.is_none());
    assert!(!acct1_after.actions.contains(&AccountAction::ClearLimit));
}

#[tokio::test]
async fn restricted_error_quarantines_without_switching() {
    let host = FakeHost::new();
    host.set_profile("neon", "fake-agy", "m");
    seed_account(&host, "acct_1", "fake-agy", true).await;
    seed_account(&host, "acct_2", "fake-agy", false).await;
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes
        .lock()
        .unwrap()
        .push_back(Err("RESTRICTED_403".to_owned()));
    let state = test_state("restrict", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let err = api::dispatch(&state, &host, "run_turn", turn_req("ses_q", "neon"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "account_restricted");
    assert!(
        !host
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|(topic, _)| topic == TOPIC_ACCOUNT_SWITCH)
    );
    let snap = snapshot(&state, &host).await;
    let acct1 = snap.accounts.iter().find(|a| a.id == "acct_1").unwrap();
    assert_eq!(acct1.state, AccountState::Quarantined);
}
