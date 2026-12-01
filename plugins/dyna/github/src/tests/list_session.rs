use std::sync::Arc;

use serde_json::{Value, json};

use crate::ops::PluginState;
use crate::tests::mock_host::{MockHost, MockIssue, MockPull, call_owner, call_session};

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
    host.add_session("room1", "other", "other");
    for number in [1, 2] {
        host.add_pull(MockPull {
            repo: "owner/repo".to_owned(),
            number,
            ..MockPull::default()
        });
        host.add_issue(MockIssue {
            repo: "owner/repo".to_owned(),
            number: number + 10,
            ..MockIssue::default()
        });
    }
    (state, host)
}

async fn track(state: &PluginState, host: &Arc<MockHost>, who: &str, method: &str, number: i64) {
    call_session(
        state,
        host,
        (who, "room1"),
        method,
        json!({ "repo": "owner/repo", "number": number }),
    )
    .await
    .unwrap();
}

fn numbers(value: &Value, key: &str) -> Vec<i64> {
    let mut out: Vec<i64> = value[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["number"].as_i64().unwrap())
        .collect();
    out.sort_unstable();
    out
}

#[tokio::test]
async fn lists_filter_on_the_tracking_session() {
    let (state, host) = rig().await;
    track(&state, &host, "worker", "pr_track", 1).await;
    track(&state, &host, "other", "pr_track", 2).await;
    track(&state, &host, "worker", "issue_track", 11).await;
    track(&state, &host, "other", "issue_track", 12).await;

    let prs = call_owner(
        &state,
        &host,
        "pr_list",
        json!({ "room_id": "room1", "session_id": "worker" }),
    )
    .await
    .unwrap();
    assert_eq!(numbers(&prs, "prs"), [1]);
    let issues = call_owner(
        &state,
        &host,
        "issue_list",
        json!({ "room_id": "room1", "session_id": "other" }),
    )
    .await
    .unwrap();
    assert_eq!(numbers(&issues, "issues"), [12]);

    let all = call_owner(&state, &host, "pr_list", json!({ "room_id": "room1" }))
        .await
        .unwrap();
    assert_eq!(numbers(&all, "prs"), [1, 2]);
}
