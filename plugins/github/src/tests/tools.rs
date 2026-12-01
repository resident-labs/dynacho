use std::sync::Arc;

use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError};
use crate::manifest::SERVICE;
use crate::ops::PluginState;
use crate::store::load_prs;
use crate::tests::mock_host::{MockHost, MockPull, call_owner};
use crate::tools;

async fn rig() -> (PluginState, Arc<MockHost>) {
    let state = PluginState::new();
    let host = MockHost::new();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/repo", "room_id": "room1" }),
    )
    .await
    .unwrap();
    host.add_session("room1", "worker", "worker");
    host.add_session("room1", "attacker", "attacker");
    host.add_pull(MockPull {
        repo: "owner/repo".to_owned(),
        number: 7,
        ..MockPull::default()
    });
    (state, host)
}

async fn invoke(
    state: &PluginState,
    host: &Arc<MockHost>,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let h: Arc<dyn Host> = Arc::clone(host) as Arc<dyn Host>;
    let value = api::dispatch(
        state,
        h,
        (SERVICE, "invoke_tool"),
        json!({ "session_id": session_id, "tool_name": tool_name, "arguments": arguments }),
    )
    .await?;
    Ok(serde_json::from_value(value).unwrap())
}

#[tokio::test]
async fn tools_register_and_unregister_under_the_plugin_id() {
    let host = MockHost::new();
    tools::register_tools(host.as_ref()).await;
    tools::unregister_tools(host.as_ref()).await;
    let calls = host.tool_calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].0, "register_tool");
    assert_eq!(calls[0].1["plugin_id"], "dyna.github");
    assert_eq!(calls[0].1["service"], "service.dyna_github");
    assert_eq!(calls[0].1["def"]["name"], "pr");
    assert_eq!(calls[1].1["def"]["name"], "issue");
    assert_eq!(calls[2].1["def"]["name"], "github");
    assert_eq!(calls[3].0, "unregister_plugin");
    assert_eq!(calls[3].1["plugin_id"], "dyna.github");
}

#[tokio::test]
async fn track_status_and_list_run_as_the_resolved_session() {
    let (state, host) = rig().await;
    let tracked = invoke(
        &state,
        &host,
        "worker",
        "pr",
        json!({ "action": "track", "repo": "owner/repo", "number": 7 }),
    )
    .await
    .unwrap();
    assert!(tracked.ok, "{}", tracked.output);
    assert_eq!(
        load_prs(host.as_ref()).await.unwrap()["owner/repo#7"].session_id,
        "worker"
    );
    assert!(
        host.holds()
            .iter()
            .any(|h| h.action == "hold" && h.session_id == "worker" && h.id == "owner/repo#7")
    );
    let status = invoke(
        &state,
        &host,
        "worker",
        "pr",
        json!({ "action": "status", "repo": "owner/repo", "number": 7 }),
    )
    .await
    .unwrap();
    assert!(status.ok, "{}", status.output);
    let listed = invoke(&state, &host, "worker", "pr", json!({ "action": "list" }))
        .await
        .unwrap();
    assert!(listed.ok);
    assert!(listed.output.contains("owner/repo"));
}

#[tokio::test]
async fn a_session_rooms_cannot_resolve_fails_and_does_not_act_as_the_owner() {
    let (state, host) = rig().await;
    let err = invoke(
        &state,
        &host,
        "ghost",
        "pr",
        json!({ "action": "track", "repo": "owner/repo", "number": 7, "session_id": "ghost", "room_id": "room1" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "session_not_found");
    assert!(load_prs(host.as_ref()).await.unwrap().is_empty());
}

#[tokio::test]
async fn privileged_arguments_do_not_widen_a_tool_call() {
    let (state, host) = rig().await;
    invoke(
        &state,
        &host,
        "worker",
        "pr",
        json!({ "action": "track", "repo": "owner/repo", "number": 7 }),
    )
    .await
    .unwrap();
    let refused = invoke(
        &state,
        &host,
        "attacker",
        "pr",
        json!({ "action": "untrack", "repo": "owner/repo", "number": 7, "managed_sessions": ["worker"] }),
    )
    .await
    .unwrap();
    assert!(!refused.ok);
    assert!(refused.summary.contains("forbidden"));
    assert_eq!(load_prs(host.as_ref()).await.unwrap().len(), 1);
}

#[tokio::test]
async fn unknown_tools_and_actions_are_errors() {
    let (state, host) = rig().await;
    let tool = invoke(&state, &host, "worker", "merge", json!({ "action": "go" }))
        .await
        .unwrap_err();
    assert_eq!(tool.code, "unknown_tool");
    let action = invoke(
        &state,
        &host,
        "worker",
        "issue",
        json!({ "action": "bogus" }),
    )
    .await
    .unwrap_err();
    assert_eq!(action.code, "invalid_args");
}
