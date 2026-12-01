use std::sync::Arc;

use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};

use crate::api;
use crate::host::Host;
use crate::link;
use crate::manifest::TOPIC_LINK_READY;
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
async fn link_tool_defs_returns_the_pr_and_issue_tools() {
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
    assert_eq!(names, ["pr", "issue"]);
}

#[tokio::test]
async fn the_allowlist_carries_exactly_the_tool_methods_and_returns_on_link_ready() {
    let state = PluginState::new();
    let host = MockHost::new();
    link::register_allowlist(host.as_ref()).await;
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    api::on_event(&state, h, TOPIC_LINK_READY, Value::Null)
        .await
        .unwrap();
    let calls = host.link_calls();
    assert_eq!(calls.len(), 2);
    for call in calls {
        assert_eq!(
            call,
            json!({
                "plugin_id": "dyna.github",
                "service": "service.dyna_github",
                "methods": ["link_tool", "link_tool_defs"]
            })
        );
    }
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
