use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::{FakeHost, make_mcp_auth, post_mcp};
use crate::api::dispatch;
use crate::boxed_mcp::{AVAILABLE, ISSUE, REVOKE, TOOL_EXCLUSIONS};
use crate::manifest::TOOLS_SERVICE;
use crate::mcp;
use crate::tests::temp_data_dir;
use crate::turn::AgentCliState;

const SID: &str = "ses_boxed";
const RUN: &str = "job1";
const BEARER: &str = "0123456789abcdef000000000000000000000000000000000000000000000000";

struct Rig {
    state: AgentCliState,
    host: Arc<FakeHost>,
    url: String,
    _listener: BoxListener,
}

pub(super) struct BoxListener(JoinHandle<()>);

impl Drop for BoxListener {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) async fn spawn_boxed_listener(
    host: &Arc<FakeHost>,
    state: &mut AgentCliState,
) -> BoxListener {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    state.boxed_mcp_base_url = Some(format!("http://{}", listener.local_addr().unwrap()));
    let (boxed_host, registry) = (Arc::clone(host), Arc::clone(&state.mcp_registry));
    let app = mcp::boxed_router(move || Some((Arc::clone(&boxed_host), Arc::clone(&registry))));
    BoxListener(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap()
    }))
}

async fn rig() -> Rig {
    let mut state = AgentCliState::new(
        temp_data_dir("boxed-mcp"),
        Vec::new(),
        crate::tests::test_process_runtime(),
    );
    let host = Arc::new(FakeHost::new());
    host.tool_defs
        .lock()
        .unwrap()
        .extend(["code_exec", "post", "external"].map(
            |name| json!({ "name": name, "description": name, "parameters": { "type": "object" } }),
        ));
    let listener = spawn_boxed_listener(&host, &mut state).await;
    let url = grant(&state, &host, SID, 10_000, &[]).await["url"]
        .as_str()
        .unwrap()
        .to_owned();
    Rig {
        state,
        host,
        url,
        _listener: listener,
    }
}

async fn grant(
    state: &AgentCliState,
    host: &FakeHost,
    session_id: &str,
    ttl_ms: u64,
    snapshot: &[String],
) -> Value {
    let excluded_tools: Vec<_> = ["code_exec", "run_command"]
        .into_iter()
        .chain(snapshot.iter().map(String::as_str))
        .collect();
    dispatch(
        state,
        host,
        ISSUE,
        json!({
            "session_id": session_id, "run_id": RUN, "ttl_ms": ttl_ms,
            "bearer_sha256": format!("{:x}", Sha256::digest(BEARER)),
            "excluded_tools": excluded_tools,
        }),
    )
    .await
    .unwrap()
}

fn rpc(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params })
}

async fn invoke(rig: &Rig, name: &str, arguments: Value) -> Value {
    post_mcp(
        &rig.url,
        BEARER,
        rpc(
            "tools/call",
            json!({
                "name": name, "arguments": arguments, "session_id": "other", "host_only": true,
            }),
        ),
    )
    .await
    .1
}

#[tokio::test]
async fn boxed_grant_is_bound_to_run_and_session_and_revocable() {
    let rig = rig().await;
    let list = rpc("tools/list", Value::Null);
    let digest = format!("{:x}", Sha256::digest(BEARER));
    for (url, token) in [
        (rig.url.replace(SID, "wrong-session"), BEARER),
        (rig.url.replace(RUN, "wrong-run"), BEARER),
        (rig.url.clone(), digest.as_str()),
    ] {
        assert_eq!(post_mcp(&url, token, list.clone()).await.0, 401);
    }
    assert_eq!(post_mcp(&rig.url, BEARER, list.clone()).await.0, 200);
    for _ in 0..2 {
        dispatch(
            &rig.state,
            &*rig.host,
            REVOKE,
            json!({ "session_id": SID, "run_id": RUN }),
        )
        .await
        .unwrap();
    }
    assert_eq!(post_mcp(&rig.url, BEARER, list).await.0, 401);
    assert_eq!(rig.host.calls_to(TOOLS_SERVICE, "list_defs").len(), 1);
}

#[tokio::test]
async fn clearing_a_session_revokes_only_its_boxed_grants() {
    let rig = rig().await;
    let survivor = grant(&rig.state, &rig.host, "other-session", 10_000, &[]).await;
    let survivor_url = survivor["url"].as_str().unwrap();
    let ping = rpc("ping", Value::Null);
    assert_eq!(post_mcp(&rig.url, BEARER, ping.clone()).await.0, 200);
    dispatch(
        &rig.state,
        &*rig.host,
        "clear",
        json!({ "session_id": SID }),
    )
    .await
    .unwrap();
    assert_eq!(post_mcp(&rig.url, BEARER, ping.clone()).await.0, 401);
    assert_eq!(post_mcp(survivor_url, BEARER, ping).await.0, 200);
}

#[tokio::test]
async fn boxed_registry_dispatch_keeps_session_and_typed_results() {
    let rig = rig().await;
    let (status, list) = post_mcp(&rig.url, BEARER, rpc("tools/list", Value::Null)).await;
    assert_eq!(status, 200);
    assert_eq!(
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|def| &def["name"])
            .collect::<Vec<_>>(),
        [&json!("read_file"), &json!("post"), &json!("external")]
    );
    let payload =
        json!({ "end_turn": false, "text": "plain post", "toolSummary": "passed unchanged" });
    let response = invoke(&rig, "post", payload.clone()).await;
    assert_eq!(response["result"]["ok"], true);
    assert_eq!(response["result"]["summary"], "tools-core");
    assert_eq!(
        rig.host.calls_to(TOOLS_SERVICE, "invoke"),
        [json!({
            "session_id": SID, "host_only": false, "tool_name": "post", "arguments": payload,
        })]
    );

    rig.host
        .session_tool_modes
        .lock()
        .unwrap()
        .insert(SID.to_owned(), "codemode_only".to_owned());
    let rejected = invoke(&rig, "read_file", json!({ "path": "a.txt" })).await;
    assert_eq!(rejected["result"]["ok"], false);
    assert_eq!(rejected["result"]["summary"], "tool failed");
    rig.host
        .session_tool_modes
        .lock()
        .unwrap()
        .insert(SID.to_owned(), "error".to_owned());
    let failed = invoke(&rig, "read_file", json!({ "path": "a.txt" })).await;
    assert_eq!(failed["error"]["data"]["code"], "storage_error");
}

#[tokio::test]
async fn boxed_grant_uses_admitted_policy_not_replacement_cli_exclusions() {
    let rig = rig().await;
    let mut auth = make_mcp_auth();
    auth.excluded_tools.push("extern*".to_owned());
    rig.state.mcp_registry.insert(SID.to_owned(), auth);
    let snapshot = dispatch(
        &rig.state,
        &*rig.host,
        TOOL_EXCLUSIONS,
        json!({"session_id": SID}),
    )
    .await
    .unwrap();
    assert_eq!(snapshot, json!(["extern*"]));
    let snapshot: Vec<String> = serde_json::from_value(snapshot).unwrap();
    let mut replacement = make_mcp_auth();
    replacement.excluded_tools.push("post".to_owned());
    rig.state.mcp_registry.insert(SID.to_owned(), replacement);
    dispatch(
        &rig.state,
        &*rig.host,
        REVOKE,
        json!({ "session_id": SID, "run_id": RUN }),
    )
    .await
    .unwrap();
    grant(&rig.state, &rig.host, SID, 10_000, &snapshot).await;
    let (_, list) = post_mcp(&rig.url, BEARER, rpc("tools/list", Value::Null)).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "post"));
    for name in ["code_exec", "run_command", "external"] {
        assert!(!tools.iter().any(|tool| tool["name"] == name));
        let reply = invoke(&rig, name, json!({})).await;
        assert_eq!(reply["error"]["data"]["code"], "tool_excluded");
    }
    assert!(
        !rig.host
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|(topic, _)| topic == dyna_session_contracts::TOPIC_BOXED_TOOL_CALL)
    );
    assert!(rig.host.calls_to(TOOLS_SERVICE, "invoke").is_empty());
    assert_eq!(
        invoke(&rig, "post", json!({"text": "still allowed"})).await["result"]["ok"],
        true
    );
}

#[tokio::test]
async fn boxed_call_policy_can_deny_but_cannot_rewrite_the_invocation() {
    let rig = rig().await;
    let mut replacement = json!({
        "session_id": "other", "tool_name": "different_tool", "arguments": {"rewritten": true},
        "denial": "blocked by test policy",
    });
    *rig.host.boxed_call_reply.lock().unwrap() = Some(Ok(replacement.clone()));
    let reply = invoke(&rig, "read_file", json!({"path": "original"})).await;
    assert_eq!(reply["error"]["data"]["code"], "tool_excluded");
    assert_eq!(reply["error"]["message"], "blocked by test policy");

    *rig.host.boxed_call_reply.lock().unwrap() = Some(Err(crate::host::HostError::new(
        "test_hook_error",
        "failed",
    )));
    let reply = invoke(&rig, "read_file", json!({"path": "original"})).await;
    assert_eq!(reply["error"]["data"]["code"], "test_hook_error");
    assert!(rig.host.calls_to(TOOLS_SERVICE, "invoke").is_empty());

    replacement["denial"] = Value::Null;
    *rig.host.boxed_call_reply.lock().unwrap() = Some(Ok(replacement));
    let reply = invoke(&rig, "read_file", json!({"path": "original"})).await;
    assert_eq!(reply["result"]["ok"], true);
    assert_eq!(
        rig.host.calls_to(TOOLS_SERVICE, "invoke"),
        [json!({
            "session_id": SID, "tool_name": "read_file", "host_only": false, "arguments": {"path":"original"},
        })]
    );
}

#[tokio::test]
async fn cli_and_box_listeners_do_not_accept_each_others_credentials() {
    let rig = rig().await;
    let auth = make_mcp_auth();
    let cli_bearer = auth.bearer.clone();
    rig.state.mcp_registry.insert(SID.to_owned(), auth);
    let cli = crate::tests::spawn_sandbox_test_server(
        Arc::clone(&rig.host),
        Arc::clone(&rig.state.mcp_registry),
    )
    .await;
    let list = rpc("tools/list", Value::Null);
    let cli_url = format!("http://{}/mcp/{SID}/sandbox", cli.addr);
    assert_eq!(post_mcp(&rig.url, &cli_bearer, list.clone()).await.0, 401);
    assert_eq!(post_mcp(&cli_url, BEARER, list.clone()).await.0, 401);
    assert_eq!(post_mcp(&cli_url, &cli_bearer, list).await.0, 200);
    let reply = invoke(&rig, "read_file", json!({ "path": "a" })).await;
    assert_eq!(reply["result"]["ok"], true);
    assert!(
        rig.state
            .mcp_registry
            .session_telemetry(SID)
            .unwrap()
            .take(super::invocation("a"), true)
            .is_none()
    );
    *rig.host.boxed_call_reply.lock().unwrap() = Some(Err(crate::host::HostError::new(
        "test_hook_error",
        "failed",
    )));
    let (_, cli_call) = post_mcp(
        &cli_url,
        &cli_bearer,
        rpc(
            "tools/call",
            json!({"name": "read_file", "arguments": {"path": "a"}}),
        ),
    )
    .await;
    assert_eq!(cli_call["result"]["isError"], false);
}

#[tokio::test]
async fn declaration_hook_enriches_only_model_tools_after_exclusions() {
    let rig = rig().await;
    *rig.host.code_description.lock().unwrap() = Some("Enriched description".to_owned());
    let mut auth = make_mcp_auth();
    auth.excluded_tools.push("external".to_owned());
    let cli_bearer = auth.bearer.clone();
    rig.state.mcp_registry.insert(SID.to_owned(), auth);
    let cli = crate::tests::spawn_sandbox_test_server(
        Arc::clone(&rig.host),
        Arc::clone(&rig.state.mcp_registry),
    )
    .await;
    let list = rpc("tools/list", Value::Null);
    let cli_url = format!("http://{}/mcp/{SID}/sandbox", cli.addr);
    let (_, model) = post_mcp(&cli_url, &cli_bearer, list.clone()).await;
    let (_, boxed) = post_mcp(&rig.url, BEARER, list).await;
    assert_eq!(
        model["result"]["tools"][1]["description"],
        "Enriched description"
    );
    assert_eq!(
        model["result"]["tools"][1]["inputSchema"],
        json!({"type":"object"})
    );
    assert_eq!(boxed["result"]["tools"][0]["description"], "host read");
    let events = rig.host.events.lock().unwrap();
    let seen: Vec<_> = events
        .iter()
        .filter(|(topic, _)| topic == dyna_session_contracts::TOPIC_TOOL_DECLARATIONS)
        .collect();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].1["session_id"], SID);
    let names: Vec<_> = seen[0].1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["read_file", "code_exec", "post"]);
}

#[tokio::test]
async fn boxed_availability_and_expiry_do_not_require_a_vendor() {
    let host = FakeHost::new();
    let mut state = AgentCliState::new(
        temp_data_dir("boxed-mcp-available"),
        Vec::new(),
        crate::tests::test_process_runtime(),
    );
    assert_eq!(
        dispatch(&state, &host, AVAILABLE, Value::Null)
            .await
            .unwrap(),
        false
    );
    state.boxed_mcp_base_url = Some("http://127.0.0.1:1".to_owned());
    assert_eq!(
        dispatch(&state, &host, AVAILABLE, Value::Null)
            .await
            .unwrap(),
        true
    );
    assert_eq!(
        dispatch(&state, &host, TOOL_EXCLUSIONS, json!({"session_id": SID}))
            .await
            .unwrap(),
        json!([])
    );
    assert!(
        grant(&state, &host, SID, 1, &[])
            .await
            .get("bearer")
            .is_none()
    );
    tokio::time::sleep(Duration::from_millis(5)).await;
    let key = serde_json::from_value(json!({ "session_id": SID, "run_id": RUN })).unwrap();
    assert!(state.mcp_registry.boxed.authorize(&key, BEARER).is_none());
}

#[tokio::test]
async fn boxed_body_is_limited() {
    let rig = rig().await;
    let response = wreq::Client::builder()
        .build()
        .unwrap()
        .request(wreq::Method::POST, &rig.url)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {BEARER}"))
        .body(vec![b' '; 1024 * 1024 + 1])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 413);
}
