use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use dyna_accounts_contracts::{
    ACCOUNT_DELETE_CREDENTIALS, AccountState, AccountSummary, DeleteAccountCredentialsReq,
    NativeSessionOwner, REPORT_OUTCOME,
};
use serde_json::{Value, json};

use super::*;
use crate::accounts::{reconcile_missing_credentials, record_signin_completed};
use crate::agy::config::APP_DATA_DIR;
use crate::agy::login::TOKEN_FILE;
use crate::api;
use crate::events::{TurnProjection, project_update};
use crate::manifest::{ACCOUNTS_SERVICE, TOOLS_SERVICE};
use crate::mcp::{self, McpRegistry, SessionMcpAuth};
use crate::tool_telemetry::{Invocation, ToolCallTelemetry, ToolTelemetry};
use crate::vendor::SignInCompleted;

#[path = "mcp_parallel.rs"]
mod parallel;

pub(super) async fn post_mcp(url: &str, bearer: &str, body: Value) -> (u16, Value) {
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

fn make_mcp_auth() -> SessionMcpAuth {
    SessionMcpAuth {
        bearer: Some("secret123".to_owned()),
        vendor: FakeVendor::arc("fake-agy", true),
        in_flight: Arc::new(AtomicUsize::new(0)),
        policy_exclusions: Vec::new(),
        discovered_extra_mcp_tools: Vec::new(),
        direct_tool: None,
        owner: Some(NativeSessionOwner {
            provider_id: "fake-agy".to_owned(),
            account_id: "fixture-account".to_owned(),
            native_session_id: "fixture-owner".to_owned(),
        }),
        telemetry: Some(Arc::default()),
        mcp_tool_images_supported: Arc::default(),
    }
}

fn turn_req(sid: &str, provider: &str, model: &str) -> Value {
    json!({
        "session_id": sid,
        "turn_id": 1,
        "prompt": "hi",
        "images": [],
        "model_config": { "provider": provider, "model": model },
    })
}

#[tokio::test]
async fn mcp_sandbox_bearer_auth_and_roundtrip_via_tools_core() {
    let host = Arc::new(FakeHost::new());
    let registry = Arc::new(McpRegistry::default());
    let server = crate::tests::spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    registry.insert("s_remote".to_owned(), make_mcp_auth());
    registry.insert("s_local".to_owned(), make_mcp_auth());

    let remote_url = format!("http://{}/mcp/s_remote/sandbox", server.addr);
    let (status, unauth) = post_mcp(&remote_url, "wrong", json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    assert_eq!(status, 401);
    assert_eq!(unauth["error"], "unauthorized");

    let (_, list) = post_mcp(&remote_url, "secret123", json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["read_file"]);
    let list_calls = host.calls_to(TOOLS_SERVICE, "list_defs");
    assert_eq!(list_calls.len(), 1);
    assert_eq!(list_calls[0]["session_id"], "s_remote");

    let (_, remote_call) = post_mcp(
        &remote_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":" read_file ","arguments":{"path":"x","toolSummary":"strip"}}}),
    )
    .await;
    let remote_text = remote_call["result"]["content"][0]["text"].as_str().unwrap();
    assert!(remote_text.contains("tools-core:\"read_file\"") && !remote_text.contains("toolSummary"));
    let timing = registry.session_telemetry("s_remote").unwrap()
        .take(invocation("x"), true).unwrap();
    assert!(timing.mcp_started_at_ms > 0);
    assert!(timing.mcp_finished_at_ms >= timing.mcp_started_at_ms);

    let local_url = format!("http://{}/mcp/s_local/sandbox", server.addr);
    let (_, local_call) = post_mcp(
        &local_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"y"}}}),
    )
    .await;
    assert!(local_call["result"]["content"][0]["text"].as_str().unwrap().contains("tools-core:\"read_file\""));

    let invokes = host.calls_to(TOOLS_SERVICE, "invoke");
    assert_eq!(invokes.len(), 2);
    assert_eq!(invokes[0]["session_id"], "s_remote");
    assert_eq!(invokes[1]["session_id"], "s_local");
    assert!(host.calls_to(TOOLS_SERVICE, "get_session_tool_mode").is_empty());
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
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    let mut auth = make_mcp_auth();
    auth.policy_exclusions = excluded;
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

async fn setup_mode_mcp(sid: &str, mode: &str) -> (Arc<FakeHost>, crate::tests::TestSandboxServer, String) {
    let host = Arc::new(FakeHost::new());
    host.tool_defs.lock().unwrap().push(json!({
        "name": "code_exec",
        "description": "js",
        "parameters": { "type": "object" }
    }));
    host.session_tool_modes
        .lock()
        .unwrap()
        .insert(sid.to_owned(), mode.to_owned());
    let registry = Arc::new(McpRegistry::default());
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    registry.insert(sid.to_owned(), make_mcp_auth());
    let url = format!("http://{}/mcp/{sid}/sandbox", server.addr);
    (host, server, url)
}

#[tokio::test]
async fn mcp_sandbox_codemode_only_exposes_only_code_exec() {
    let (host, _server, url) = setup_mode_mcp("s_code", "codemode_only").await;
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
    assert_eq!(blocked["result"]["isError"], true);
    assert!(
        blocked["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("disabled in codemode_only tool mode")
    );
    assert!(host.calls_to(TOOLS_SERVICE, "get_session_tool_mode").is_empty());
}

#[tokio::test]
async fn mcp_sandbox_normal_mode_excludes_code_exec() {
    let (host, _server, url) = setup_mode_mcp("s_norm", "normal").await;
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
    assert_eq!(blocked["result"]["isError"], true);
    assert!(
        blocked["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("disabled in normal tool mode")
    );
    assert!(host.calls_to(TOOLS_SERVICE, "get_session_tool_mode").is_empty());
}

#[tokio::test]
async fn mcp_sandbox_fails_closed_when_tool_mode_lookup_errors() {
    let (_host, _server, url) = setup_mode_mcp("s_err", "error").await;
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

fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"sessionUpdate":"tool_call", "toolCallId":id, "title":name, "rawInput":arguments})
}

fn completion(id: &str, mut fields: Value) -> Value {
    fields["sessionUpdate"] = json!("tool_call_update");
    fields["toolCallId"] = json!(id);
    if fields.get("status").is_none() {
        fields["status"] = json!("completed");
    }
    fields
}

fn invocation(path: &str) -> Invocation {
    Invocation { name: "read_file".to_owned(), arguments: json!({"path":path}) }
}

fn recorded_output(output: &str, duration_ms: u64) -> ToolCallTelemetry {
    ToolCallTelemetry {
        ok: true,
        output: Some(output.to_owned()),
        backend_used: Some("incus".to_owned()),
        run_id: None,
        images: Vec::new(),
        duration_ms,
        mcp_started_at_ms: 1_000,
        mcp_finished_at_ms: 1_000 + duration_ms,
    }
}

async fn project_results<const N: usize>(
    host: &FakeHost, projection: &mut TurnProjection, updates: [Value; N],
) {
    for update in updates {
        project_update(host, "ses_r", &update, projection).await.unwrap();
    }
}

fn saved_results(host: &FakeHost) -> Vec<Value> {
    host.session_events.lock().unwrap().iter()
        .filter(|e| e["kind"] == "tool_result")
        .map(|e| e["payload"].clone()).collect()
}

#[tokio::test]
async fn a_missing_acp_result_saves_the_exact_capped_mcp_reply() {
    let host = Arc::new(FakeHost::new());
    let registry = Arc::new(McpRegistry::default());
    registry.insert("ses_r".to_owned(), make_mcp_auth());
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    let url = format!("http://{}/mcp/ses_r/sandbox", server.addr);
    let arguments = json!({"path":"🦊".repeat(4_000), "toolSummary":"read"});
    let (_, response) = post_mcp(&url, "secret123", json!({
        "jsonrpc":"2.0", "id":1, "method":"tools/call",
        "params":{"name":"read_file", "arguments":arguments},
    })).await;
    let reply = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(reply.contains("Tool output shortened") && reply.len() <= 9_000);
    let mut projection = TurnProjection::with_mcp(
        registry.session_telemetry("ses_r"), FakeVendor::arc("fake-agy", true),
    );
    project_results(&host, &mut projection, [
        call("sandbox", "Run mcp_sandbox_read_file", arguments),
        completion("sandbox", json!({})),
    ]).await;
    let results = saved_results(&host);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["call_id"], "sandbox");
    assert_eq!(results[0]["result"]["output"], reply);
}

#[tokio::test]
async fn uncapped_mcp_replies_are_retained_for_success_and_failure_within_the_bound() {
    let host = Arc::new(FakeHost::new());
    host.session_tool_modes
        .lock()
        .unwrap()
        .insert("ses_r".to_owned(), "normal".to_owned());
    let registry = Arc::new(McpRegistry::default());
    let mut auth = make_mcp_auth();
    auth.vendor = FakeVendor::arc("fake-vibe", false);
    let vendor = Arc::clone(&auth.vendor);
    registry.insert("ses_r".to_owned(), auth);
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    let url = format!("http://{}/mcp/ses_r/sandbox", server.addr);
    let mut projection = TurnProjection::with_mcp(registry.session_telemetry("ses_r"), vendor);
    for (tool, arguments, ok, retained) in [
        ("read_file", json!({"path":"short"}), true, true),
        ("code_exec", json!({"code":"1+1"}), false, true),
        ("read_file", json!({"path":"🦊".repeat(8_000)}), true, false),
    ] {
        let (_, response) = post_mcp(
            &url,
            "secret123",
            json!({
                "jsonrpc":"2.0", "id":1, "method":"tools/call",
                "params":{"name":tool, "arguments":arguments},
            }),
        )
        .await;
        assert_eq!(response["result"]["isError"], !ok);
        let reply = response["result"]["content"][0]["text"].as_str().unwrap();
        let name = format!("Run mcp_sandbox_{tool}");
        let status = if ok { "completed" } else { "failed" };
        project_results(
            &host,
            &mut projection,
            [
                call("sandbox", &name, arguments),
                completion("sandbox", json!({"status":status})),
            ],
        )
        .await;
        let results = saved_results(&host);
        let saved = results.last().unwrap();
        assert_eq!(saved["result"]["ok"], ok);
        assert!(saved["duration_ms"].is_u64());
        assert_eq!(saved["result"]["output"], if retained { reply } else { "" });
        if !retained {
            assert!(reply.len() > 16 * 1024);
        }
    }
}

#[tokio::test]
async fn the_first_substantive_vendor_output_wins_over_bridge_text() {
    let host = FakeHost::new();
    let telemetry = Arc::new(ToolTelemetry::default());
    let mut projection = TurnProjection::with_mcp(
        Some(Arc::clone(&telemetry)), FakeVendor::arc("fake-agy", true),
    );
    let tool = "Run mcp_sandbox_read_file";
    let mixed = json!([
        {"type":"content","content":{"type":"text","text":"Updated file"}},
        {"type":"diff","path":"a.rs","newText":"updated"},
    ]);
    let mixed_json = mixed.to_string();
    for (id, fields, expected) in [
        ("absent", json!({}), "bridge"),
        ("empty-content", json!({"content":[]}), "bridge"),
        ("empty-raw", json!({"rawOutput":{}}), "bridge"),
        ("populated-wrapper", json!({"rawOutput":{"ok":true,"output":"","summary":""}}), ""),
        ("null-raw", json!({"rawOutput":null,"content":[{"type":"text","text":"vendor"}]}), "vendor"),
        ("unknown-raw", json!({"rawOutput":{"data":"keep"}}), r#"{"data":"keep"}"#),
        ("mixed", json!({"content":mixed}), mixed_json.as_str()),
    ] {
        telemetry.begin(invocation(id)).unwrap().set(recorded_output("bridge", 5)).unwrap();
        project_results(&host, &mut projection, [
            call(id, tool, json!({"path":id})), completion(id, fields),
        ]).await;
        assert_eq!(saved_results(&host).last().unwrap()["result"]["output"], expected);
    }
}

#[tokio::test]
async fn exact_arguments_keep_distinct_results_attached_to_their_own_calls() {
    let host = FakeHost::new();
    let telemetry = Arc::new(ToolTelemetry::default());
    let mut projection = TurnProjection::with_mcp(Some(Arc::clone(&telemetry)), FakeVendor::arc("fake-agy", true));
    let a = telemetry.begin(invocation("a")).unwrap();
    let b = telemetry.begin(invocation("b")).unwrap();
    b.set(recorded_output("reply B", 12)).unwrap();
    a.set(recorded_output("reply A", 42)).unwrap();

    let tool = "Run mcp_sandbox_read_file";
    project_results(&host, &mut projection, [
        call("a", tool, json!({"path":"a"})),
        call("b", tool, json!({"path":"b"})),
        call("other", "mcp__dyna__read_file", json!({"path":"a"})),
        completion("other", json!({})),
        completion("a", json!({"rawOutput":"vendor A"})),
        completion("b", json!({})),
    ]).await;

    let results = saved_results(&host);
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["result"]["output"], "");
    assert!(results[0].get("duration_ms").is_none());
    assert_eq!(results[1]["result"]["output"], "vendor A");
    assert_eq!(results[1]["duration_ms"], 42);
    assert_eq!(results[2]["result"]["output"], "reply B");
    assert_eq!(results[2]["duration_ms"], 12);
    assert_eq!(results[2]["backend_used"], "incus");
}

#[tokio::test]
async fn identical_in_flight_invocations_do_not_borrow_output_or_timing() {
    let host = FakeHost::new();
    let telemetry = Arc::new(ToolTelemetry::default());
    let mut projection = TurnProjection::with_mcp(Some(Arc::clone(&telemetry)), FakeVendor::arc("fake-agy", true));
    let first = telemetry.begin(invocation("both")).unwrap();
    assert!(telemetry.begin(invocation("both")).is_none());
    first.set(recorded_output("first result", 5)).unwrap();

    let tool = "mcp_sandbox_read_file";
    project_results(&host, &mut projection, [
        call("a", tool, json!({"path":"both"})),
        completion("a", json!({})),
        call("b", tool, json!({"path":"both"})),
        completion("b", json!({"status":"failed","rawOutput":"vendor failure"})),
    ]).await;

    let results = saved_results(&host);
    assert_eq!(results[0]["result"]["output"], "");
    assert_eq!(results[1]["result"]["output"], "vendor failure");
    for result in results {
        assert!(result.get("duration_ms").is_none());
        assert!(result.get("backend_used").is_none());
    }
}

#[tokio::test]
async fn two_open_acp_calls_cannot_share_the_only_completed_bridge_reply() {
    let host = FakeHost::new();
    let telemetry = Arc::new(ToolTelemetry::default());
    let mut projection = TurnProjection::with_mcp(
        Some(Arc::clone(&telemetry)), FakeVendor::arc("fake-agy", true),
    );
    telemetry.begin(invocation("same")).unwrap().set(recorded_output("A", 40)).unwrap();
    let tool = "Run mcp_sandbox_read_file";
    project_results(&host, &mut projection, [
        call("a", tool, json!({"path":"same"})),
        call("b", tool, json!({"path":"same"})),
        completion("b", json!({})),
    ]).await;
    assert!(telemetry.begin(invocation("same")).is_none());
    project_results(&host, &mut projection, [completion("a", json!({}))]).await;

    let results = saved_results(&host);
    assert_eq!(results.len(), 2);
    for result in results {
        assert_eq!(result["result"]["output"], "");
        assert!(result.get("duration_ms").is_none());
        assert!(result.get("backend_used").is_none());
    }
}

struct RunIdHost {
    host: FakeHost,
    run_id: &'static str,
}

impl Host for RunIdHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            if service == TOOLS_SERVICE && method == "invoke" {
                return Ok(serde_json::to_value(nacho_contracts::tools::InvokeToolRes {
                    ok: true,
                    summary: "done".to_owned(),
                    output: "host-out".to_owned(),
                    file_path: None,
                    additions: 0,
                    deletions: 0,
                    backend_used: Some("sandbox".to_owned()),
                    run_id: Some(self.run_id.to_owned()),
                    exit_code: Some(0),
                    images: Vec::new(),
                })
                .unwrap());
            }
            self.host.call(service, method, input).await
        })
    }

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.host.emit(topic, data)
    }
}

#[tokio::test]
async fn acp_post_mcp_propagates_run_id_strips_vendor_spoof_and_omits_when_absent_or_ambiguous() {
    let inner = Arc::new(RunIdHost {
        host: FakeHost::new(),
        run_id: "j_acp_1",
    });
    let registry = Arc::new(McpRegistry::default());
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&inner), Arc::clone(&registry)).await;
    registry.insert("ses_r".to_owned(), make_mcp_auth());
    let telemetry = registry.session_telemetry("ses_r").unwrap();
    let url = format!("http://{}/mcp/ses_r/sandbox", server.addr);

    let (_, reply) = post_mcp(
        &url,
        "secret123",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "code_exec", "arguments": { "code": "one" } }
        }),
    )
    .await;
    assert_eq!(reply["result"]["isError"], false);

    let mut projection =
        TurnProjection::with_mcp(Some(Arc::clone(&telemetry)), FakeVendor::arc("fake-agy", true));
    let spoof = json!({
        "rawOutput": { "ok": true, "output": "done", "backend_used": "spoofed", "run_id": "j_spoofed" }
    });
    let tool = "Run mcp__sandbox__code_exec";
    project_results(&inner.host, &mut projection, [
        call("c_ok", tool, json!({ "code": "one" })),
        completion("c_ok", spoof.clone()),
        call("c_absent", tool, json!({ "code": "two" })),
        completion("c_absent", spoof.clone()),
    ]).await;

    let dup_inv = Invocation { name: "code_exec".to_owned(), arguments: json!({ "code": "dup" }) };
    let dup = telemetry.begin(dup_inv.clone()).unwrap();
    assert!(telemetry.begin(dup_inv).is_none());
    dup.set(ToolCallTelemetry {
        ok: true, duration_ms: 10, mcp_started_at_ms: 1_000, mcp_finished_at_ms: 1_010,
        output: Some("dup".to_owned()), backend_used: Some("sandbox".to_owned()),
        run_id: Some("j_dup".to_owned()),
        images: Vec::new(),
    }).unwrap();
    project_results(&inner.host, &mut projection, [
        call("c_dup_1", tool, json!({ "code": "dup" })),
        completion("c_dup_1", spoof),
    ]).await;

    let results = saved_results(&inner.host);
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["run_id"], "j_acp_1");
    assert_eq!(results[0]["backend_used"], "sandbox");
    assert!(results[0]["result"].get("run_id").is_none());
    assert!(results[0]["result"].get("backend_used").is_none());
    assert!(results[1].get("run_id").is_none() && results[1]["result"].get("run_id").is_none());
    assert!(results[2].get("run_id").is_none() && results[2]["result"].get("run_id").is_none());
}

#[test]
fn late_telemetry_from_an_old_attempt_cannot_match_in_the_next_attempt() {
    let registry = McpRegistry::default();
    registry.insert("ses_r".to_owned(), make_mcp_auth());
    let old = registry.session_telemetry("ses_r").unwrap();
    let invocation_in_progress = old.begin(invocation("a")).unwrap();
    let fresh = registry.reset_session_telemetry("ses_r").unwrap();
    invocation_in_progress.set(recorded_output("stale", 100)).unwrap();
    assert!(fresh.take(invocation("a"), true).is_none());
    assert_eq!(old.take(invocation("a"), true).unwrap().output.as_deref(), Some("stale"));
}

#[tokio::test]
async fn mcp_sandbox_forwards_code_exec_js_arguments_intact() {
    let host = Arc::new(FakeHost::new());
    let registry = Arc::new(McpRegistry::default());
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    registry.insert("s_box".to_owned(), make_mcp_auth());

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
    let invokes = host.calls_to(TOOLS_SERVICE, "invoke");
    let payload = invokes.last().unwrap();
    assert_eq!(payload["session_id"], "s_box");
    assert_eq!(payload["tool_name"], "code_exec");
    assert_eq!(payload["arguments"]["language"], "js");
    assert_eq!(payload["arguments"]["code"], "console.log(\"2\")");
    assert!(payload["arguments"].get("toolSummary").is_none());
}

#[tokio::test]
async fn mcp_bridge_routes_registered_managed_tool_via_tools_core_without_direct_runtime_calls() {
    let host = Arc::new(FakeHost::new());
    host.tool_defs.lock().unwrap().extend([
        json!({ "name": "managed_shell", "description": "registered managed tool", "parameters": {} }),
        json!({ "name": "github_whoami", "description": "excluded tool", "parameters": {} }),
    ]);
    let registry = Arc::new(McpRegistry::default());
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    let mut auth = make_mcp_auth();
    auth.policy_exclusions = vec!["github_*".to_owned()];
    registry.insert("s_managed".to_owned(), auth);

    let url = format!("http://{}/mcp/s_managed/sandbox", server.addr);
    let (_, list) = post_mcp(&url, "secret123", json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["read_file", "managed_shell"]);

    let (_, call) = post_mcp(
        &url,
        "secret123",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"managed_shell","arguments":{"cmd":"pwd","toolSummary":"drop"}}}),
    )
    .await;
    let text = call["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("tools-core:\"managed_shell\"") && !text.contains("toolSummary"));

    let (_, excluded) = post_mcp(
        &url,
        "secret123",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"github_whoami","arguments":{}}}),
    )
    .await;
    assert!(excluded["error"]["message"].as_str().unwrap().contains("excluded"));

    let invokes = host.calls_to(TOOLS_SERVICE, "invoke");
    assert_eq!(invokes.len(), 1);
    assert_eq!(invokes[0]["session_id"], "s_managed");
    assert_eq!(invokes[0]["tool_name"], "managed_shell");
}

#[tokio::test]
async fn mcp_bridge_enforces_exclusions_cross_session_isolation_ping_and_revocation() {
    let host = Arc::new(FakeHost::new());
    let registry = Arc::new(McpRegistry::default());
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    let mut auth_a = make_mcp_auth();
    auth_a.bearer = Some("token_a".to_owned());
    auth_a.policy_exclusions = vec!["github_*".to_owned()];
    let mut auth_b = make_mcp_auth();
    auth_b.bearer = Some("token_b".to_owned());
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

    registry.revoke_or_remove("s_a");
    let (revoked_status, _) =
        post_mcp(&url_a, "token_a", json!({"jsonrpc":"2.0","id":4,"method":"ping"})).await;
    assert_eq!(revoked_status, 401);
}

#[tokio::test]
async fn legacy_acp_sandbox_and_boxed_mcp_methods_are_removed() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state("legacy-sandbox", vec![FakeVendor::arc("fake-agy", true)], log);

    for method in [
        "set_session_sandbox",
        "set_default_sandbox",
        "compute_status",
        "sleep_compute",
        "pull_changes",
        "remote_git_status",
        "remote_git_diff",
        "boxed_mcp_available",
        "boxed_tool_exclusions",
        "issue_boxed_run",
        "revoke_boxed_run",
    ] {
        let err = api::dispatch(&state, &host, method, json!({ "session_id": "s_remote" }))
            .await
            .unwrap_err();
        assert_eq!(err.code, "unknown_method", "expected unknown_method for {method}");
    }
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

    let err = api::dispatch(&state, &host, "run_external_turn", turn_req("ses_sw", "fake-agy", "m"))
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

    let err = api::dispatch(&state, &host, "run_external_turn", turn_req("ses_q", "fake-agy", "m"))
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
async fn reconcile_marks_missing_credentials_expired() {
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
        crate::tests::test_process_runtime(),
    );

    reconcile_missing_credentials(&host, &state.vendors, &state.data_dir).await;
    for prefix in ["agy", "vibe", "claude"] {
        let accounts = host.accounts.lock().unwrap();
        assert_eq!(accounts[&format!("{prefix}_ok")].state, AccountState::Active);
        let missing = &accounts[&format!("{prefix}_missing")];
        assert_eq!(missing.state, AccountState::SignInExpired);
        assert_eq!(missing.reason.as_deref(), Some("Sign-in missing"));
    }
}

#[tokio::test]
async fn delete_credentials_only_removes_the_owning_vendors_directory_and_usage_source() {
    let id = "shared-id";
    let vibe = crate::vibe::PROVIDER_ID;
    let claude = crate::claude::PROVIDER_ID;
    let host = FakeHost::new();
    let state = test_state(
        "delete-credential-owner",
        vec![FakeVendor::arc(vibe, false), FakeVendor::arc(claude, false)],
        Arc::default(),
    );
    for provider_id in [vibe, claude] {
        write_cred_file(&state.data_dir, provider_id, id);
    }
    let remove = |body| api::dispatch(&state, &host, ACCOUNT_DELETE_CREDENTIALS, body);
    for (body, code) in [
        (json!({"account_id": id}), "decode"),
        (
            json!({"provider_id": "unknown", "account_id": id}),
            "unknown_provider",
        ),
        (
            json!({"provider_id": vibe, "account_id": ""}),
            "invalid_account_id",
        ),
    ] {
        assert_eq!(remove(body).await.unwrap_err().code, code);
        assert!(state.account_dir(vibe, id).is_dir());
        assert!(state.account_dir(claude, id).is_dir());
    }

    remove(
        encode(&DeleteAccountCredentialsReq {
            provider_id: vibe.to_owned(),
            account_id: id.to_owned(),
        })
        .unwrap(),
    )
    .await
    .unwrap();
    assert!(!state.account_dir(vibe, id).exists());
    assert!(
        state
            .account_dir(claude, id)
            .join(crate::claude::config::CREDENTIALS_FILE)
            .is_file()
    );
    assert_eq!(
        host.calls_to(crate::usage_sync::MODEL_USAGE_SERVICE, "remove_source"),
        [json!({"id": "account:mistral-vibe:shared-id"})]
    );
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

#[test]
fn registry_protects_in_flight_policy_across_replacements_clear_and_mode_flip() {
    use dyna_session_contracts::BoxedToolExclusionsStatus;

    let registry = McpRegistry::default();
    assert!(matches!(
        registry.boxed_tool_exclusions("unknown_s").status,
        BoxedToolExclusionsStatus::Denied { .. }
    ));

    let mut auth = make_mcp_auth();
    auth.policy_exclusions = vec!["secret_tool".to_owned(), "foo_*".to_owned()];
    auth.discovered_extra_mcp_tools = vec!["extra_dedup".to_owned()];
    registry.insert("s_acp".to_owned(), auth.clone());
    assert!(matches!(
        registry.boxed_tool_exclusions("s_acp").status,
        BoxedToolExclusionsStatus::Denied { .. }
    ));

    let (_, guard) = registry.enter_cli("s_acp", "secret123").unwrap();
    let bound = registry.boxed_tool_exclusions("s_acp");
    assert_eq!(
        bound.status,
        BoxedToolExclusionsStatus::Bound {
            policy_exclusions: vec!["secret_tool".to_owned(), "foo_*".to_owned()],
        }
    );

    assert_eq!(
        registry.begin_launch("s_acp", auth).err().unwrap().code,
        "provider_in_flight"
    );
    let mut diff_replacement = make_mcp_auth();
    diff_replacement.policy_exclusions = vec!["other".to_owned()];
    assert_eq!(
        registry
            .begin_launch("s_acp", diff_replacement)
            .err()
            .unwrap()
            .code,
        "provider_in_flight"
    );
    let mut narrow_flip = make_mcp_auth();
    narrow_flip.direct_tool = Some("code_exec".to_owned());
    assert_eq!(
        registry
            .begin_launch("s_acp", narrow_flip)
            .err()
            .unwrap()
            .code,
        "provider_in_flight"
    );

    registry.revoke_or_remove("s_acp");
    assert!(matches!(
        registry.boxed_tool_exclusions("s_acp").status,
        BoxedToolExclusionsStatus::Denied { .. }
    ));
    assert!(registry.enter_cli("s_acp", "secret123").is_none());

    drop(guard);
    assert!(matches!(
        registry.boxed_tool_exclusions("s_acp").status,
        BoxedToolExclusionsStatus::Denied { .. }
    ));
}

#[test]
fn registry_begin_unmount_revokes_and_refuses_new_admissions_immediately() {
    use dyna_session_contracts::BoxedToolExclusionsStatus;

    let registry = McpRegistry::default();
    registry.insert("s_drain".to_owned(), make_mcp_auth());
    let (_, guard) = registry.enter_cli("s_drain", "secret123").unwrap();

    registry.begin_unmount();
    assert!(registry.enter_cli("s_drain", "secret123").is_none());
    assert_eq!(
        registry
            .begin_launch("s_new", make_mcp_auth())
            .err()
            .unwrap()
            .code,
        "provider_unmounting"
    );
    assert!(matches!(
        registry.boxed_tool_exclusions("s_drain").status,
        BoxedToolExclusionsStatus::Denied { .. }
    ));

    drop(guard);
    assert!(matches!(
        registry.boxed_tool_exclusions("s_drain").status,
        BoxedToolExclusionsStatus::Denied { .. }
    ));
}
