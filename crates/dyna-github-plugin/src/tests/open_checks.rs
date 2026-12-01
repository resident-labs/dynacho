use std::collections::BTreeMap;
use std::sync::Arc;

use nacho_contracts::http::HttpResponse;
use serde_json::{Value, json};

use crate::ops::PluginState;
use crate::store::load_prs;
use crate::tests::mock_host::{MockHost, call_owner, call_session};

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
    host.add_session("room1", "rooms", "rooms");
    host.add_session("room1", "lead", "rooms-lead");
    host.add_session("room1", "worker", "worker");
    host.add_session("room2", "elsewhere", "elsewhere");
    host.set_http_hook(Arc::new(|req| {
        (req.method == "POST" && req.url.ends_with("/pulls")).then(|| HttpResponse {
            status: 201,
            headers: BTreeMap::new(),
            body: r#"{"number":60}"#.to_owned(),
        })
    }));
    (state, host)
}

fn open(repo: &str, head: &str) -> Value {
    json!({ "repo": repo, "title": "Trial", "base": "main", "head": head })
}

#[tokio::test]
async fn a_session_cannot_take_the_branches_of_a_session_with_a_longer_name() {
    let (state, host) = rig().await;
    for head in ["rooms-lead", "rooms-lead-topic"] {
        let err = call_session(
            &state,
            &host,
            ("rooms", "room1"),
            "pr_open",
            open("owner/repo", head),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "forbidden", "{head}");
    }
    assert!(host.submitted_ops().is_empty());
    call_session(
        &state,
        &host,
        ("rooms", "room1"),
        "pr_open",
        open("owner/repo", "rooms-topic"),
    )
    .await
    .unwrap();
    call_session(
        &state,
        &host,
        ("lead", "room1"),
        "pr_open",
        open("owner/repo", "rooms-lead-topic"),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn repository_names_match_case_insensitively_and_are_stored_as_registered() {
    let (state, host) = rig().await;
    call_session(
        &state,
        &host,
        ("worker", "room1"),
        "pr_open",
        open("Owner/Repo", ""),
    )
    .await
    .unwrap();
    assert_eq!(host.submitted_ops()[0]["args"]["repo"], "owner/repo");
    assert!(
        load_prs(host.as_ref())
            .await
            .unwrap()
            .contains_key("owner/repo#60")
    );
}

fn approved(room_id: &str, args: Value) -> Value {
    json!({
        "op_id": "op_9",
        "kind": "github.pr_open",
        "room_id": room_id,
        "requested_by": "dyna.github",
        "args": args
    })
}

fn stored_args(session_id: &str, room_id: &str, head: &str) -> Value {
    json!({
        "repo": "owner/repo",
        "title": "Trial",
        "base": "main",
        "head": head,
        "session_id": session_id,
        "room_id": room_id
    })
}

#[tokio::test]
async fn execution_repeats_the_checks_instead_of_trusting_the_stored_args() {
    let (state, host) = rig().await;
    let gone = call_owner(
        &state,
        &host,
        "execute_approved",
        approved("room1", stored_args("closed", "room1", "worker")),
    )
    .await
    .unwrap_err();
    assert_eq!(gone.code, "session_not_found");
    let moved = call_owner(
        &state,
        &host,
        "execute_approved",
        approved("room1", stored_args("elsewhere", "room1", "elsewhere")),
    )
    .await
    .unwrap_err();
    assert_eq!(moved.code, "session_not_found");
    let head = call_owner(
        &state,
        &host,
        "execute_approved",
        approved("room1", stored_args("worker", "room1", "rooms-lead")),
    )
    .await
    .unwrap_err();
    assert_eq!(head.code, "forbidden");
    let room = call_owner(
        &state,
        &host,
        "execute_approved",
        approved("room2", stored_args("elsewhere", "room2", "elsewhere")),
    )
    .await
    .unwrap_err();
    assert_eq!(room.code, "forbidden");
    assert!(load_prs(host.as_ref()).await.unwrap().is_empty());
    let ok = call_owner(
        &state,
        &host,
        "execute_approved",
        approved("room1", stored_args("worker", "room1", "worker")),
    )
    .await
    .unwrap();
    assert_eq!(ok["number"], 60);
}
