use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};

use crate::ops::PluginState;
use crate::tests::mock_host::{MockHost, call_owner, call_session};

#[tokio::test]
async fn link_tool_runs_as_the_stamped_session_without_asking_rooms() {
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
    let res: InvokeToolRes = serde_json::from_value(
        call_session(
            &state,
            &host,
            ("stamped", "room1"),
            "tool",
            json!({ "tool_name": "pr", "arguments": { "action": "list" } }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(res.ok, "{}", res.output);
}

#[tokio::test]
async fn link_tool_defs_returns_the_tools() {
    let state = PluginState::new();
    let host = MockHost::new();
    let defs: Vec<ToolDef> = serde_json::from_value(
        call_session(
            &state,
            &host,
            ("stamped", "room1"),
            "tool_defs",
            Value::Null,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["pr", "issue", "github"]);
}

#[tokio::test]
async fn execute_approved_and_tool_are_not_reachable_the_wrong_way() {
    let state = PluginState::new();
    let host = MockHost::new();
    let linked = call_session(
        &state,
        &host,
        ("stamped", "room1"),
        "execute_approved",
        json!({ "op_id": "x", "kind": "github.pr_open", "room_id": "room1", "requested_by": "dyna.github", "args": {} }),
    )
    .await
    .unwrap_err();
    assert_eq!(linked.code, "unknown_method");
    let owner_tool = call_owner(&state, &host, "tool", json!({}))
        .await
        .unwrap_err();
    assert_eq!(owner_tool.code, "unknown_method");
    let forged = call_owner(
        &state,
        &host,
        "execute_approved",
        json!({ "op_id": "x", "kind": "github.pr_open", "room_id": "room1", "requested_by": "owner", "args": {} }),
    )
    .await
    .unwrap_err();
    assert_eq!(forged.code, "forbidden");
}
