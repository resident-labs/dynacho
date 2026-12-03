use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use dyna_accounts_contracts::{
    ACCOUNT_DELETE_CREDENTIALS, AccountState, AccountSummary, REPORT_OUTCOME,
};
use sandbox_contracts::{METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL};
use serde_json::{Value, json};

use super::*;
use crate::accounts::{reconcile_missing_credentials, record_signin_completed};
use crate::agy::config::APP_DATA_DIR;
use crate::agy::login::TOKEN_FILE;
use crate::api;
use crate::manifest::{ACCOUNTS_SERVICE, TOOLS_SERVICE};
use crate::mcp::{self, McpRegistry, SessionMcpAuth};
use crate::vendor::SignInCompleted;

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

fn make_mcp_auth(sandbox_service: Option<&str>) -> SessionMcpAuth {
    SessionMcpAuth {
        bearer: "secret123".to_owned(),
        sandbox_service: sandbox_service.map(str::to_owned),
        vendor: FakeVendor::arc("fake-agy", true),
        in_flight: Arc::new(AtomicUsize::new(0)),
        excluded_tools: Vec::new(),
        routes: Arc::new(std::sync::RwLock::new(None)),
        telemetry: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
    }
}

fn turn_req(sid: &str, provider: &str, model: &str) -> Value {
    json!({
        "session_id": sid,
        "prompt": "hi",
        "images": [],
        "model_config": { "provider": provider, "model": model },
        "max_steps": 12,
    })
}

#[tokio::test]
async fn mcp_sandbox_bearer_auth_and_roundtrip_for_remote_and_local_sessions() {
    let host = Arc::new(FakeHost::new());
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    registry.insert("s_remote".to_owned(), make_mcp_auth(Some(FAKE_SANDBOX_SERVICE)));
    registry.insert("s_local".to_owned(), make_mcp_auth(None));

    let remote_url = format!("http://{}/mcp/s_remote/sandbox", server.addr);
    let (status, unauth) = post_mcp(
        &remote_url,
        "wrong",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(unauth["error"], "unauthorized");

    let (_, list) = post_mcp(
        &remote_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["read_file"]);

    let (_, remote_call) = post_mcp(
        &remote_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"x","toolSummary":"strip"}}}),
    )
    .await;
    let remote_text = remote_call["result"]["content"][0]["text"].as_str().unwrap();
    assert!(remote_text.contains("sandbox:\"read_file\"") && !remote_text.contains("toolSummary"));
    assert!(!host.calls_to(FAKE_SANDBOX_SERVICE, METHOD_SANDBOX_INVOKE_TOOL).is_empty());

    let local_url = format!("http://{}/mcp/s_local/sandbox", server.addr);
    let (_, local_call) = post_mcp(
        &local_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"y"}}}),
    )
    .await;
    assert!(local_call["result"]["content"][0]["text"].as_str().unwrap().contains("host:\"read_file\""));
    assert!(!host.calls_to(TOOLS_SERVICE, "invoke").is_empty());
}

#[tokio::test]
async fn mcp_sandbox_excludes_extra_mcp_server_tools_and_glob_patterns() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let extra_addr = listener.local_addr().unwrap();
    let extra_reply = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": { "tools": [{ "name": "post", "inputSchema": {} }, { "name": "session", "inputSchema": {} }] }
    });
    let extra_app = axum::Router::new().route(
        "/extra/mcp",
        axum::routing::post(move || {
            let reply = extra_reply.clone();
            async move { axum::Json(reply) }
        }),
    );
    let extra_task = tokio::spawn(async move {
        let _ = axum::serve(listener, extra_app).await;
    });

    let specs = vec![
        json!({ "name": "sandbox", "type": "http", "url": "http://127.0.0.1:9/mcp/s/sandbox" }),
        json!({
            "name": "extra",
            "type": "http",
            "url": format!("http://{extra_addr}/extra/mcp"),
            "headers": [{ "name": "Authorization", "value": "Bearer tok" }],
        }),
    ];
    let mut excluded = mcp::discover_extra_mcp_tools(&specs).await;
    assert_eq!(excluded, vec!["post".to_owned(), "session".to_owned()]);
    excluded.push("github_*".to_owned());
    extra_task.abort();

    let host = Arc::new(FakeHost::new());
    host.tool_defs.lock().unwrap().extend([
        json!({ "name": "post", "description": "dup", "parameters": {} }),
        json!({ "name": "session", "description": "dup", "parameters": {} }),
        json!({ "name": "github_whoami", "description": "nacho gh", "parameters": {} }),
        json!({ "name": "write_file", "description": "fs", "parameters": {} }),
    ]);
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    let mut auth = make_mcp_auth(None);
    auth.excluded_tools = excluded;
    registry.insert("s_dedup".to_owned(), auth);

    let url = format!("http://{}/mcp/s_dedup/sandbox", server.addr);
    let (_, list) = post_mcp(&url, "secret123", json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["read_file", "write_file"]);
}

async fn setup_mode_mcp(sid: &str, mode: &str) -> (mcp::McpServerHandle, String) {
    let host = Arc::new(FakeHost::new());
    host.sandbox_tools.lock().unwrap().push(json!({
        "name": "code_exec",
        "description": "js",
        "parameters": { "type": "object" }
    }));
    host.session_tool_modes
        .lock()
        .unwrap()
        .insert(sid.to_owned(), mode.to_owned());
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    registry.insert(sid.to_owned(), make_mcp_auth(Some(FAKE_SANDBOX_SERVICE)));
    let url = format!("http://{}/mcp/{sid}/sandbox", server.addr);
    (server, url)
}

#[tokio::test]
async fn mcp_sandbox_codemode_only_exposes_only_code_exec() {
    let (_server, url) = setup_mode_mcp("s_code", "codemode_only").await;
    let (_, list) = post_mcp(&url, "secret123", json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["code_exec"]);

    let (_, blocked) = post_mcp(
        &url,
        "secret123",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"a.py"}}}),
    )
    .await;
    assert!(
        blocked["error"]["message"]
            .as_str()
            .unwrap()
            .contains("disabled in codemode_only tool mode")
    );
}

#[tokio::test]
async fn mcp_sandbox_normal_mode_excludes_code_exec() {
    let (_server, url) = setup_mode_mcp("s_norm", "normal").await;
    let (_, list) = post_mcp(&url, "secret123", json!({"jsonrpc":"2.0","id":3,"method":"tools/list"})).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(!names.contains(&"code_exec"));
    assert!(names.contains(&"read_file"));

    let (_, blocked) = post_mcp(
        &url,
        "secret123",
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"code_exec","arguments":{"code":"1+1"}}}),
    )
    .await;
    assert!(
        blocked["error"]["message"]
            .as_str()
            .unwrap()
            .contains("disabled in normal tool mode")
    );
}

#[tokio::test]
async fn mcp_sandbox_fails_closed_when_tool_mode_lookup_errors() {
    let (_server, url) = setup_mode_mcp("s_err", "error").await;
    let (_, list) = post_mcp(&url, "secret123", json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    assert!(
        list["error"]["message"]
            .as_str()
            .unwrap()
            .contains("tool mode storage unavailable")
    );
    let (_, call) = post_mcp(
        &url,
        "secret123",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_file","arguments":{}}}),
    )
    .await;
    assert!(
        call["error"]["message"]
            .as_str()
            .unwrap()
            .contains("tool mode storage unavailable")
    );
}

#[tokio::test]
async fn project_tool_result_attaches_name_backend_and_duration_from_mcp_telemetry() {
    let host = FakeHost::new();
    let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
        mcp::ToolCallTelemetry {
            name: "code_exec".to_owned(),
            backend_used: Some("cf-container".to_owned()),
            duration_ms: 412,
            ..Default::default()
        },
    ])));
    let mut state = crate::events::TurnProjection {
        mcp_telemetry: Some(queue),
        ..crate::events::TurnProjection::default()
    };
    crate::events::project_update(
        &host,
        "ses_t",
        &json!({
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc_1",
                "title": "mcp__sandbox__code_exec",
                "rawInput": { "code": "1+1" }
            }
        }),
        &mut state,
    )
    .await
    .unwrap();
    crate::events::project_update(
        &host,
        "ses_t",
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc_1",
                "status": "completed",
                "rawOutput": "2"
            }
        }),
        &mut state,
    )
    .await
    .unwrap();
    let events = host.session_events.lock().unwrap();
    let tool_res = events
        .iter()
        .find(|e| e["kind"] == "tool_result")
        .unwrap();
    assert_eq!(tool_res["payload"]["name"], "mcp__sandbox__code_exec");
    assert_eq!(tool_res["payload"]["backend_used"], "cf-container");
    assert_eq!(tool_res["payload"]["duration_ms"], 412);
}

#[tokio::test]
async fn project_tool_result_ignores_unrelated_tool_and_reset_clears_stale_telemetry() {
    let host = FakeHost::new();
    let registry = McpRegistry::default();
    registry.insert("ses_r".to_owned(), make_mcp_auth(Some(FAKE_SANDBOX_SERVICE)));
    let queue = registry.session_telemetry("ses_r").unwrap();
    queue.lock().unwrap().push_back(mcp::ToolCallTelemetry {
        name: "code_exec".to_owned(),
        backend_used: Some("cf-container".to_owned()),
        duration_ms: 99,
        ..Default::default()
    });
    let mut state = crate::events::TurnProjection {
        mcp_telemetry: Some(Arc::clone(&queue)),
        ..crate::events::TurnProjection::default()
    };
    for update in [
        json!({"update":{"sessionUpdate":"tool_call","toolCallId":"tc_other","title":"mcp__dyna__post","rawInput":{}}}),
        json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_other","status":"completed","rawOutput":"ok"}}),
        json!({"update":{"sessionUpdate":"tool_call","toolCallId":"tc_box","title":"mcp__sandbox__code_exec","rawInput":{}}}),
        json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_box","status":"completed","rawOutput":"2"}}),
    ] {
        crate::events::project_update(&host, "ses_r", &update, &mut state)
            .await
            .unwrap();
    }
    let results: Vec<Value> = host
        .session_events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "tool_result")
        .cloned()
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["payload"]["name"], "mcp__dyna__post");
    assert!(results[0]["payload"].get("backend_used").is_none());
    assert!(results[0]["payload"].get("duration_ms").is_none());
    assert_eq!(results[1]["payload"]["name"], "mcp__sandbox__code_exec");
    assert_eq!(results[1]["payload"]["backend_used"], "cf-container");
    assert_eq!(results[1]["payload"]["duration_ms"], 99);

    queue.lock().unwrap().push_back(mcp::ToolCallTelemetry {
        name: "read_file".to_owned(),
        backend_used: Some("do-vfs".to_owned()),
        duration_ms: 5,
        ..Default::default()
    });
    let fresh = registry.reset_session_telemetry("ses_r").unwrap();
    assert!(fresh.lock().unwrap().is_empty());
}

#[tokio::test]
async fn project_tool_result_matches_run_prefixed_acp_titles_and_emits_stage_timing() {
    let host = FakeHost::new();
    let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
        mcp::ToolCallTelemetry {
            name: "run_command".to_owned(),
            backend_used: Some("incus".to_owned()),
            duration_ms: 9_120,
            mcp_setup_ms: 4,
            backend_ms: 9_116,
            started_at_ms: 1_796_316_762_000,
            finished_at_ms: 1_796_316_771_120,
            in_flight: 1,
            target: Some("sandbox".to_owned()),
        },
        mcp::ToolCallTelemetry {
            name: "pr".to_owned(),
            duration_ms: 1_015,
            mcp_setup_ms: 2,
            backend_ms: 1_013,
            in_flight: 1,
            target: Some("host".to_owned()),
            ..Default::default()
        },
    ])));
    let mut state = crate::events::TurnProjection {
        mcp_telemetry: Some(queue),
        ..crate::events::TurnProjection::default()
    };
    for update in [
        json!({"update":{"sessionUpdate":"tool_call","toolCallId":"tc_cmd","title":"Run mcp_sandbox_run_command","rawInput":{"command":"echo SECRET_CMD"}}}),
        json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_cmd","status":"completed","rawOutput":null}}),
        json!({"update":{"sessionUpdate":"tool_call","toolCallId":"tc_pr","title":"Run mcp_sandbox_pr","rawInput":{"action":"status"}}}),
        json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_pr","status":"completed","rawOutput":null}}),
    ] {
        crate::events::project_update(&host, "ses_agy", &update, &mut state).await.unwrap();
    }
    let results: Vec<Value> = host.session_events.lock().unwrap().iter()
        .filter(|e| e["kind"] == "tool_result").cloned().collect();
    assert_eq!(results.len(), 2);
    let cmd = &results[0]["payload"];
    assert_eq!(cmd["backend_used"], "incus");
    assert_eq!(cmd["duration_ms"], 9_120);
    assert_eq!(cmd["timing"]["mcp_setup_ms"], 4);
    assert_eq!(cmd["timing"]["backend_ms"], 9_116);
    assert_eq!(cmd["timing"]["started_at_ms"], 1_796_316_762_000_u64);
    assert_eq!(cmd["timing"]["finished_at_ms"], 1_796_316_771_120_u64);
    assert_eq!(cmd["timing"]["in_flight"], 1);
    assert_eq!(cmd["timing"]["target"], "sandbox");
    assert!(cmd["timing"]["acp_ms"].is_u64());
    assert!(!cmd["timing"].to_string().contains("SECRET_CMD"));
    assert_eq!(results[1]["payload"]["duration_ms"], 1_015);
    assert_eq!(results[1]["payload"]["timing"]["target"], "host");
}

#[tokio::test]
async fn mcp_tools_call_records_stage_telemetry_and_in_flight_count() {
    let host = Arc::new(FakeHost::new());
    host.tool_defs.lock().unwrap().push(json!({
        "name": "pr",
        "description": "pr tool",
        "parameters": {}
    }));
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    registry.insert("s_tel".to_owned(), make_mcp_auth(Some(FAKE_SANDBOX_SERVICE)));

    let url = format!("http://{}/mcp/s_tel/sandbox", server.addr);
    let _ = post_mcp(
        &url,
        "secret123",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"a.rs"}}}),
    )
    .await;
    let _ = post_mcp(
        &url,
        "secret123",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"pr","arguments":{"action":"status"}}}),
    )
    .await;

    let queue = registry.session_telemetry("s_tel").unwrap();
    let entries: Vec<mcp::ToolCallTelemetry> = queue.lock().unwrap().iter().cloned().collect();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "read_file");
    assert_eq!(entries[0].target.as_deref(), Some("sandbox"));
    assert_eq!(entries[0].in_flight, 1);
    assert!(entries[0].started_at_ms > 0);
    assert!(entries[0].finished_at_ms >= entries[0].started_at_ms);
    assert_eq!(entries[1].name, "pr");
    assert_eq!(entries[1].target.as_deref(), Some("host"));
    assert_eq!(entries[1].in_flight, 1);
}

#[tokio::test]
async fn mcp_sandbox_forwards_code_exec_js_arguments_intact() {
    let host = Arc::new(FakeHost::new());
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    registry.insert("s_box".to_owned(), make_mcp_auth(Some(FAKE_SANDBOX_SERVICE)));

    let url = format!("http://{}/mcp/s_box/sandbox", server.addr);
    let (_, call) = post_mcp(
        &url,
        "secret123",
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "code_exec",
                "arguments": {
                    "code": "console.log(\"2\")",
                    "language": "js",
                    "description": "Print 2",
                    "toolSummary": "drop"
                }
            }
        }),
    )
    .await;
    assert_eq!(call["result"]["isError"], false);
    let invokes = host.calls_to(FAKE_SANDBOX_SERVICE, METHOD_SANDBOX_INVOKE_TOOL);
    let payload = invokes.last().unwrap();
    assert_eq!(payload["tool_name"], "code_exec");
    assert_eq!(payload["arguments"]["language"], "js");
    assert_eq!(payload["arguments"]["code"], "console.log(\"2\")");
    assert!(payload["arguments"].get("toolSummary").is_none());
}

#[tokio::test]
async fn mcp_bridge_merges_sandbox_and_host_tools_and_blocks_host_workspace_builtins() {
    let host = Arc::new(FakeHost::new());
    host.tool_defs.lock().unwrap().extend([
        json!({ "name": "write_file", "description": "host write", "parameters": {} }),
        json!({ "name": "edit_file", "description": "host edit", "parameters": {} }),
        json!({ "name": "search_files", "description": "host search", "parameters": {} }),
        json!({ "name": "run_command", "description": "host shell", "parameters": {} }),
        json!({ "name": "code_exec", "description": "host code", "parameters": {} }),
        json!({ "name": "post", "description": "post to room", "parameters": {} }),
        json!({ "name": "session", "description": "manage sessions", "parameters": {} }),
    ]);
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    registry.insert("s_merged".to_owned(), make_mcp_auth(Some(FAKE_SANDBOX_SERVICE)));

    let url = format!("http://{}/mcp/s_merged/sandbox", server.addr);
    let (_, list) = post_mcp(&url, "secret123", json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["read_file", "post", "session"]);
    assert_eq!(tools[0]["description"], "read");

    let (_, host_call) = post_mcp(
        &url,
        "secret123",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"post","arguments":{"text":"hi","toolSummary":"drop"}}}),
    )
    .await;
    let host_text = host_call["result"]["content"][0]["text"].as_str().unwrap();
    assert!(host_text.contains("host:\"post\"") && !host_text.contains("toolSummary"));
    let host_invokes = host.calls_to(TOOLS_SERVICE, "invoke");
    assert_eq!(host_invokes.len(), 1);
    assert_eq!(host_invokes[0]["session_id"], "s_merged");
    assert_eq!(host_invokes[0]["tool_name"], "post");

    let (_, sandbox_call) = post_mcp(
        &url,
        "secret123",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"a.rs"}}}),
    )
    .await;
    assert!(
        sandbox_call["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("sandbox:\"read_file\"")
    );
    let (_, leak_check) = post_mcp(
        &url,
        "secret123",
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"edit_file","arguments":{"path":"a.rs"}}}),
    )
    .await;
    assert!(
        leak_check["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("sandbox:\"edit_file\"")
    );
    assert_eq!(host.calls_to(TOOLS_SERVICE, "invoke").len(), 1);
}

#[tokio::test]
async fn mcp_bridge_lazy_routes_host_tool_before_list_and_falls_back_when_sandbox_unsupported() {
    let host = Arc::new(FakeHost::new());
    host.tool_defs.lock().unwrap().push(json!({
        "name": "post",
        "description": "post to room",
        "parameters": {}
    }));
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    registry.insert("s_lazy".to_owned(), make_mcp_auth(Some(FAKE_SANDBOX_SERVICE)));
    registry.insert(
        "s_fallback".to_owned(),
        make_mcp_auth(Some("service.runtime.no_sandbox_contract")),
    );

    let lazy_url = format!("http://{}/mcp/s_lazy/sandbox", server.addr);
    let (_, call) = post_mcp(
        &lazy_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"post","arguments":{"text":"early"}}}),
    )
    .await;
    assert!(call["result"]["content"][0]["text"].as_str().unwrap().contains("host:\"post\""));

    let fallback_url = format!("http://{}/mcp/s_fallback/sandbox", server.addr);
    let (_, list) = post_mcp(
        &fallback_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["read_file", "post"]);

    let (_, fb_call) = post_mcp(
        &fallback_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"x"}}}),
    )
    .await;
    assert!(fb_call["result"]["content"][0]["text"].as_str().unwrap().contains("host:\"read_file\""));
}

#[tokio::test]
async fn mcp_bridge_enforces_exclusions_cross_session_isolation_ping_and_revocation() {
    let host = Arc::new(FakeHost::new());
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    let mut auth_a = make_mcp_auth(None);
    auth_a.bearer = "token_a".to_owned();
    auth_a.excluded_tools = vec!["github_*".to_owned()];
    let mut auth_b = make_mcp_auth(None);
    auth_b.bearer = "token_b".to_owned();
    registry.insert("s_a".to_owned(), auth_a);
    registry.insert("s_b".to_owned(), auth_b);

    let url_a = format!("http://{}/mcp/s_a/sandbox", server.addr);
    let url_b = format!("http://{}/mcp/s_b/sandbox", server.addr);

    let (status, _) = post_mcp(&url_b, "token_a", json!({"jsonrpc":"2.0","id":1,"method":"ping"})).await;
    assert_eq!(status, 401);

    let (status, ping) = post_mcp(&url_a, "token_a", json!({"jsonrpc":"2.0","id":2,"method":"ping"})).await;
    assert_eq!(status, 200);
    assert_eq!(ping["result"], json!({}));

    let (_, excluded) = post_mcp(
        &url_a,
        "token_a",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"github_whoami","arguments":{}}}),
    )
    .await;
    assert!(excluded["error"]["message"].as_str().unwrap().contains("excluded"));

    registry.remove("s_a");
    let (revoked_status, _) =
        post_mcp(&url_a, "token_a", json!({"jsonrpc":"2.0","id":4,"method":"ping"})).await;
    assert_eq!(revoked_status, 401);
}

#[tokio::test]
async fn sandbox_routing_respects_per_session_binding_without_eager_ensure() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state("sandbox-route", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let _ = api::dispatch(
        &state,
        &host,
        "set_session_sandbox",
        json!({ "session_id": "s_remote", "runtime_id": "fake-sandbox" }),
    )
    .await
    .unwrap();
    let _ = api::dispatch(&state, &host, "run_turn", turn_req("s_remote", "fake-agy", "m"))
        .await
        .unwrap();
    assert!(host.calls_to(FAKE_SANDBOX_SERVICE, METHOD_SANDBOX_ENSURE).is_empty());

    let status = api::dispatch(
        &state,
        &host,
        "compute_status",
        json!({ "session_id": "s_remote" }),
    )
    .await
    .unwrap();
    assert_eq!(status["state"], "awake");

    let local_status = api::dispatch(
        &state,
        &host,
        "compute_status",
        json!({ "session_id": "s_local" }),
    )
    .await
    .unwrap();
    assert_eq!(local_status["state"], "none");

    let _ = api::dispatch(&state, &host, "clear", json!({ "session_id": "s_remote" }))
        .await
        .unwrap();
    let _ = api::dispatch(&state, &host, "clear", json!({ "session_id": "s_local" }))
        .await
        .unwrap();
    let clears = host.calls_to(FAKE_SANDBOX_SERVICE, "clear");
    assert_eq!(clears.len(), 1);
    assert_eq!(clears[0]["session_id"], "s_remote");
}

#[tokio::test]
async fn usage_limit_returns_structured_rate_limited_without_reporting() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes
        .lock()
        .unwrap()
        .push_back(Err("QUOTA_RESET:1700003600".to_owned()));
    let state = test_state("switch", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let err = api::dispatch(&state, &host, "run_turn", turn_req("ses_sw", "fake-agy", "m"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "rate_limited");
    assert!(host.calls_to(ACCOUNTS_SERVICE, REPORT_OUTCOME).is_empty());
    assert!(host.calls_to(ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT).is_empty());
}

#[tokio::test]
async fn restricted_error_returns_account_restricted_without_reporting() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes
        .lock()
        .unwrap()
        .push_back(Err("RESTRICTED_403".to_owned()));
    let state = test_state("restrict", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let err = api::dispatch(&state, &host, "run_turn", turn_req("ses_q", "fake-agy", "m"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "account_restricted");
    assert!(host.calls_to(ACCOUNTS_SERVICE, REPORT_OUTCOME).is_empty());
}

fn seed_with_state(host: &FakeHost, id: &str, provider: &str, state: AccountState) {
    host.accounts.lock().unwrap().insert(
        id.to_owned(),
        AccountSummary {
            id: id.to_owned(),
            provider_id: provider.to_owned(),
            label: format!("Label {id}"),
            identity: String::new(),
            state,
            reason: None,
            created_at: 1,
            updated_at: 1,
        },
    );
}

fn write_cred_file(data_dir: &Path, provider: &str, id: &str) {
    let path = match provider {
        "antigravity" => data_dir
            .join(provider)
            .join("accounts")
            .join(id)
            .join(APP_DATA_DIR)
            .join(TOKEN_FILE),
        "mistral-vibe" => data_dir.join(provider).join("accounts").join(id).join(".env"),
        "claude-code" => data_dir
            .join(provider)
            .join("accounts")
            .join(id)
            .join(crate::claude::config::CREDENTIALS_FILE),
        other => panic!("unexpected provider {other}"),
    };
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"cred").unwrap();
}

#[tokio::test]
async fn reconcile_marks_missing_credentials_expired_and_delete_credentials_removes_dir() {
    let host = FakeHost::new();
    let dir = temp_data_dir("reconcile-creds");
    for (provider, prefix) in [
        ("antigravity", "agy"),
        ("mistral-vibe", "vibe"),
        ("claude-code", "claude"),
    ] {
        let healthy = format!("{prefix}_ok");
        let missing = format!("{prefix}_missing");
        seed_with_state(&host, &healthy, provider, AccountState::Active);
        seed_with_state(&host, &missing, provider, AccountState::Active);
        write_cred_file(&dir, provider, &healthy);
    }
    let state = AgentCliState::new(
        dir.clone(),
        vec![
            Arc::new(crate::AgyVendor::new(dir.join("agy"), "dyna-agy-hook")),
            Arc::new(crate::VibeVendor::new(dir.join("vibe-acp"))),
            Arc::new(crate::ClaudeVendor::new(dir.join("claude"))),
        ],
    );

    reconcile_missing_credentials(&host, &state.vendors, &state.data_dir).await;
    for prefix in ["agy", "vibe", "claude"] {
        let accounts = host.accounts.lock().unwrap();
        assert_eq!(accounts[&format!("{prefix}_ok")].state, AccountState::Active);
        let missing = &accounts[&format!("{prefix}_missing")];
        assert_eq!(missing.state, AccountState::SignInExpired);
        assert_eq!(missing.reason.as_deref(), Some("Sign-in missing"));
    }

    let _ = api::dispatch(
        &state,
        &host,
        ACCOUNT_DELETE_CREDENTIALS,
        json!({ "account_id": "agy_ok" }),
    )
    .await
    .unwrap();
    assert!(!dir.join("antigravity").join("accounts").join("agy_ok").exists());
}

async fn finish_signin(
    host: &FakeHost,
    id: &str,
    provider: &str,
    default_prefix: &str,
    label: Option<&str>,
) {
    record_signin_completed(
        host,
        &SignInCompleted {
            account_id: id.to_owned(),
            provider_id: provider.to_owned(),
            label: label.map(str::to_owned),
            identity: String::new(),
        },
        default_prefix,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn signin_generates_numbered_default_labels_and_reuses_lowest_gap() {
    let host = FakeHost::new();
    for (provider, prefix, expected) in [
        ("antigravity", "agy", "Antigravity"),
        ("mistral-vibe", "vibe", "Mistral Vibe"),
        ("claude-code", "claude", "Claude Code"),
    ] {
        let (id1, id2, id3) = (
            format!("{prefix}_aaa111"),
            format!("{prefix}_bbb222"),
            format!("{prefix}_ccc333"),
        );
        finish_signin(&host, &id1, provider, expected, None).await;
        finish_signin(&host, &id2, provider, expected, Some("   ")).await;
        assert_eq!(host.accounts.lock().unwrap()[&id1].label, format!("{expected} 1"));
        assert_eq!(host.accounts.lock().unwrap()[&id2].label, format!("{expected} 2"));

        host.accounts.lock().unwrap().remove(&id1);
        finish_signin(&host, &id3, provider, expected, None).await;
        finish_signin(&host, &id2, provider, expected, None).await;
        assert_eq!(host.accounts.lock().unwrap()[&id3].label, format!("{expected} 1"));
        assert_eq!(host.accounts.lock().unwrap()[&id2].label, format!("{expected} 2"));
    }
}
