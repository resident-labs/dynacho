use dyna_accounts_contracts::NativeSessionOwner;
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

#[tokio::test]
async fn busy_retirement_rejects_narrow_and_mismatched_owners_but_revokes_matching_ordinary() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    let owner = NativeSessionOwner {
        provider_id: PROVIDER.to_owned(),
        account_id: "account-a".to_owned(),
        native_session_id: "original".to_owned(),
    };
    let wrong = NativeSessionOwner {
        native_session_id: "different".to_owned(),
        ..owner.clone()
    };
    for (direct_tool, expected, error) in [
        (Some("code_exec"), &owner, Some("provider_in_flight")),
        (None, &wrong, Some("conversation_owner_mismatch")),
        (None, &owner, None),
    ] {
        assert_busy_retirement(&state, &host, &owner, (direct_tool, expected, error)).await;
    }
}

async fn assert_busy_retirement(
    state: &AgentCliState,
    host: &FakeHost,
    owner: &NativeSessionOwner,
    (direct_tool, expected, error): (Option<&str>, &NativeSessionOwner, Option<&str>),
) {
    let registry = &state.mcp_registry;
    let (servers, pending) = crate::mcp_launch::prepare(
        state,
        host,
        &state.vendors[PROVIDER],
        (SID, direct_tool),
        "retirement-credential".into(),
    )
    .await
    .unwrap();
    let counter = Arc::clone(&pending.in_flight);
    pending.finish(owner.clone()).unwrap();
    counter.fetch_add(1, Ordering::SeqCst);
    assert_eq!(
        registry
            .retire_cli(SID, Some(expected))
            .err()
            .map(|e| e.code)
            .as_deref(),
        error,
    );
    if error.is_some() {
        assert_eq!(rpc(&servers[0], "ping", Value::Null).await.0, 200);
    } else {
        assert_eq!(rpc(&servers[0], "ping", Value::Null).await.0, 401);
        assert_narrow_turnover_waits(state, host).await;
    }
    counter.fetch_sub(1, Ordering::SeqCst);
    registry.retire_cli(SID, Some(owner)).unwrap();
    assert_eq!(rpc(&servers[0], "ping", Value::Null).await.0, 401);
}

async fn assert_narrow_turnover_waits(state: &AgentCliState, host: &FakeHost) {
    let Err(error) = crate::mcp_launch::prepare(
        state,
        host,
        &state.vendors[PROVIDER],
        (SID, Some("code_exec")),
        "narrow-credential".into(),
    )
    .await
    else {
        panic!("narrow turnover replaced an occupied registration")
    };
    assert_eq!(error.code, "provider_in_flight");
}

#[tokio::test]
async fn retiring_pending_ordinary_setup_cannot_attach_or_drop_its_held_counter() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    let vendor = &state.vendors[PROVIDER];
    let (old, pending) = crate::mcp_launch::prepare(
        &state,
        &*host,
        vendor,
        (SID, None),
        "pending-credential".into(),
    )
    .await
    .unwrap();
    let counter = Arc::clone(&pending.in_flight);
    counter.fetch_add(1, Ordering::SeqCst);
    state.mcp_registry.retire_cli(SID, None).unwrap();
    assert_eq!(rpc(&old[0], "ping", Value::Null).await.0, 401);
    let owner = NativeSessionOwner {
        provider_id: PROVIDER.to_owned(),
        account_id: "account-a".to_owned(),
        native_session_id: "retired".to_owned(),
    };
    assert_eq!(
        pending.finish(owner).unwrap_err().code,
        "cli_bearer_retired"
    );
    assert_narrow_turnover_waits(&state, &host).await;
    counter.fetch_sub(1, Ordering::SeqCst);
    let (narrow, _pending) = crate::mcp_launch::prepare(
        &state,
        &*host,
        vendor,
        (SID, Some("code_exec")),
        "narrow-credential".into(),
    )
    .await
    .unwrap();
    assert_eq!(rpc(&narrow[0], "ping", Value::Null).await.0, 200);
}
