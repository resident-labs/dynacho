use sha2::{Digest, Sha256};

use super::*;
use crate::boxed_mcp::ISSUE;

const BOXED_SECRET: &str = "0123456789abcdef000000000000000000000000000000000000000000000000";

async fn issue_run(state: &AgentCliState, host: &FakeHost, id: &str, saved: &[String]) -> String {
    let excluded: Vec<_> = ["code_exec", "run_command"]
        .into_iter()
        .chain(saved.iter().map(String::as_str))
        .collect();
    dispatch(state, host, ISSUE, json!({
        "session_id": SID, "run_id":id, "ttl_ms":100_000,
        "bearer_sha256":format!("{:x}", Sha256::digest(BOXED_SECRET)), "excluded_tools": excluded
    })).await.unwrap()["url"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn resets_retire_each_cli_bearer_without_changing_existing_or_saved_boxed_policy() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog {
        native_session_ids: Mutex::new(
            ["original", "narrow", "ordinary"].map(str::to_owned).into(),
        ),
        ..Default::default()
    });
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    let (boxed_host, registry) = (Arc::clone(&host), Arc::clone(&state.mcp_registry));
    let boxed = spawn_mcp_test_server(crate::mcp::boxed_router(move || {
        Some((Arc::clone(&boxed_host), Arc::clone(&registry)))
    }))
    .await;
    state.boxed_mcp_base_url = Some(format!("http://{}", boxed.addr));
    *host.mcp_exclusions.lock().unwrap() = vec!["post".into()];
    selection(&host, None);
    run(&state, &host, 1).await.unwrap();
    let old = descriptor(&log, 0);
    let saved = state.mcp_registry.boxed_tool_exclusions(SID);
    let existing = issue_run(&state, &host, "existing", &saved).await;
    assert_eq!(state.supervisor.reap_idle(Duration::ZERO).await, [SID]);
    reset(&state, &host).await.unwrap();
    assert_eq!(rpc(&old, "ping", Value::Null).await.0, 401);
    host.mcp_exclusions.lock().unwrap().clear();
    selection(&host, Some("code_exec"));
    run(&state, &host, 2).await.unwrap();
    run(&state, &host, 3).await.unwrap();
    let narrow = descriptor(&log, 1);
    assert_eq!(rpc(&narrow, "ping", Value::Null).await.0, 200);
    let delayed = issue_run(&state, &host, "delayed", &saved).await;
    reset(&state, &host).await.unwrap();
    selection(&host, None);
    run(&state, &host, 4).await.unwrap();
    assert_eq!(rpc(&narrow, "ping", Value::Null).await.0, 401);
    let prompts = log.params_for("session/prompt");
    for (index, native) in ["original", "narrow", "narrow", "ordinary"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(prompts[index]["sessionId"], native);
        assert_eq!(
            prompts[index]["prompt"][0]["text"],
            format!("request {}", index + 1)
        );
    }
    assert_eq!(prompts.len(), 4);
    assert_boxed_policy(&host, [existing, delayed]).await;
}

async fn assert_boxed_policy(host: &FakeHost, urls: [String; 2]) {
    let mut expected_calls = Vec::new();
    for url in urls {
        let denied = boxed_call(&url, "post", json!({"text":"must not publish"})).await;
        assert_eq!(denied["error"]["data"]["code"], "tool_excluded");
        assert_eq!(host.calls_to(TOOLS_SERVICE, "invoke"), expected_calls);
        let arguments = json!({"path":"fixture.txt"});
        let allowed = boxed_call(&url, "read_file", arguments.clone()).await;
        assert_eq!(allowed["result"]["ok"], true);
        expected_calls.push(json!({
            "session_id":SID, "tool_name":"read_file", "host_only":false, "arguments":arguments
        }));
        assert_eq!(host.calls_to(TOOLS_SERVICE, "invoke"), expected_calls);
    }
}

async fn boxed_call(url: &str, name: &str, arguments: Value) -> Value {
    let (status, reply) = post_mcp(url, BOXED_SECRET, json!({
        "jsonrpc":"2.0", "id":7, "method":"tools/call", "params":{"name":name, "arguments":arguments}
    })).await;
    assert_eq!(status, 200);
    reply
}
