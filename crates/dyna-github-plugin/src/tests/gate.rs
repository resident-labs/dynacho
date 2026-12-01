use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::http::HttpResponse;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError};
use crate::manifest::SERVICE;
use crate::ops::PluginState;
use crate::tests::mock_host::{MockHost, MockIssue, call_owner, call_session};

pub(crate) type Seen = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

pub(crate) async fn rig() -> (PluginState, Arc<MockHost>) {
    let state = PluginState::new();
    let host = MockHost::new();
    for (repo, room) in [("owner/repo", "room1"), ("owner/other", "room2")] {
        call_owner(
            &state,
            &host,
            "register_repo",
            json!({ "repo": repo, "room_id": room }),
        )
        .await
        .unwrap();
    }
    host.add_session("room1", "root1", "root");
    host.add_session("room1", "worker", "worker");
    host.add_session("room1", "kid", "worker-kid");
    host.add_session("room2", "worker2", "worker");
    host.set_parent("worker", "root1");
    host.set_parent("kid", "worker");
    host.set_root("room1", "root1");
    (state, host)
}

pub(crate) fn recorder(host: &MockHost) -> Seen {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    host.set_http_hook(Arc::new(move |req| {
        log.lock()
            .unwrap()
            .push((req.method.clone(), req.url.clone(), req.body.clone()));
        Some(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: r#"{"user":{"login":"owner-account"},"number":4}"#.to_owned(),
        })
    }));
    seen
}

pub(crate) async fn api_call(
    (state, host): (&PluginState, &Arc<MockHost>),
    session: (&str, &str),
    args: Value,
) -> Result<Value, HostError> {
    call_session(state, host, session, "github_api", args).await
}

fn comment(path: &str) -> Value {
    json!({ "method": "POST", "path": path, "body": { "body": "looks good" } })
}

#[tokio::test]
async fn writes_outside_the_rooms_repositories_are_refused_and_nothing_is_sent() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    for (method, path) in [
        ("POST", "/repos/owner/other/issues"),
        ("POST", "/gists"),
        ("PATCH", "/user"),
        ("POST", "/orgs/stranger/projectsV2/1/items"),
        ("POST", "/repos/owner"),
    ] {
        let err = api_call(
            (&state, &host),
            ("worker", "room1"),
            json!({ "method": method, "path": path, "body": {} }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "forbidden", "{method} {path}");
    }
    assert!(host.submitted_ops().is_empty());
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_session_without_authority_waits_and_root_runs_at_once() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    let waiting = api_call(
        (&state, &host),
        ("worker", "room1"),
        comment("/repos/Owner/Repo/issues/4/comments"),
    )
    .await
    .unwrap();
    assert_eq!(waiting["state"], "pending");
    assert!(
        waiting["message"]
            .as_str()
            .unwrap()
            .contains("waiting for root")
    );
    assert!(seen.lock().unwrap().is_empty());
    let done = api_call(
        (&state, &host),
        ("root1", "room1"),
        comment("/repos/owner/repo/issues/4/comments"),
    )
    .await
    .unwrap();
    assert_eq!(done["status"], 200);
    assert!(
        done["body"]
            .as_str()
            .unwrap()
            .starts_with("<outside source=\"github\" author=\"@owner-account\">")
    );
    let sent = seen.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "POST");
    assert_eq!(
        sent[0].1,
        "https://api.github.com/repos/owner/repo/issues/4/comments"
    );
    assert_eq!(sent[0].2.as_deref(), Some(r#"{"body":"looks good"}"#));
}

#[tokio::test]
async fn the_op_carries_the_normalised_request_the_class_and_a_card() {
    let (state, host) = rig().await;
    recorder(&host);
    api_call(
        (&state, &host),
        ("worker", "room1"),
        comment("/repos/Owner/Repo/issues/4/comments"),
    )
    .await
    .unwrap();
    let ops = host.submitted_ops();
    assert_eq!(ops.len(), 1);
    let op = &ops[0];
    assert_eq!(op["kind"], "github.comment.foreign");
    assert_eq!(op["class"], "delegated");
    assert_eq!(op["actor_session"], "worker");
    assert_eq!(op["room_id"], "room1");
    assert_eq!(op["plugin_id"], "dyna.github");
    assert_eq!(op["execute_service"], "service.dyna_github");
    assert_eq!(op["args"]["method"], "POST");
    assert_eq!(op["args"]["path"], "/repos/owner/repo/issues/4/comments");
    assert_eq!(op["args"]["body"]["body"], "looks good");
    assert!(
        op["card"]["title"]
            .as_str()
            .unwrap()
            .contains("POST /repos/owner/repo/issues/4/comments")
    );
    assert!(
        op["card"]["body"]
            .as_str()
            .unwrap()
            .contains("body: looks good")
    );
}

#[tokio::test]
async fn an_item_tracked_by_the_session_or_a_descendant_is_its_own() {
    let (state, host) = rig().await;
    for number in [4, 5] {
        host.add_issue(MockIssue {
            repo: "owner/repo".to_owned(),
            number,
            ..MockIssue::default()
        });
    }
    for (who, number) in [("worker", 4), ("kid", 5)] {
        call_session(
            &state,
            &host,
            (who, "room1"),
            "issue_track",
            json!({ "repo": "owner/repo", "number": number }),
        )
        .await
        .unwrap();
    }
    for number in [4, 5] {
        api_call(
            (&state, &host),
            ("worker", "room1"),
            comment(&format!("/repos/owner/repo/issues/{number}/comments")),
        )
        .await
        .unwrap();
    }
    api_call(
        (&state, &host),
        ("kid", "room1"),
        comment("/repos/owner/repo/issues/4/comments"),
    )
    .await
    .unwrap();
    let kinds: Vec<Value> = host
        .submitted_ops()
        .iter()
        .map(|op| op["kind"].clone())
        .collect();
    assert_eq!(
        kinds,
        ["github.comment", "github.comment", "github.comment.foreign"]
    );
}

#[tokio::test]
async fn card_bodies_are_readable_and_never_base64() {
    let (state, host) = rig().await;
    recorder(&host);
    api_call(
        (&state, &host),
        ("worker", "room1"),
        json!({ "method": "PUT", "path": "/repos/owner/repo/contents/src/a.txt",
                "body": { "message": "add a", "branch": "worker", "content": "aGVsbG8gd29ybGQh" } }),
    )
    .await
    .unwrap();
    api_call(
        (&state, &host),
        ("worker", "room1"),
        json!({ "method": "PATCH", "path": "/repos/owner/repo/issues/9", "body": { "title": "t", "labels": ["a", "b"] } }),
    )
    .await
    .unwrap();
    api_call(
        (&state, &host),
        ("worker", "room1"),
        json!({ "method": "PUT", "path": "/repos/owner/repo/pulls/3/merge", "body": { "weird": 1 } }),
    )
    .await
    .unwrap();
    let ops = host.submitted_ops();
    let contents = ops[0]["card"]["body"].as_str().unwrap();
    assert!(
        contents.contains("file: src/a.txt")
            && contents.contains("branch: worker")
            && contents.contains("message: add a")
    );
    assert!(!contents.contains("aGVsbG8"));
    assert!(
        ops[1]["card"]["body"]
            .as_str()
            .unwrap()
            .contains("labels: a, b")
    );
    assert!(
        ops[2]["card"]["body"]
            .as_str()
            .unwrap()
            .contains("body not understood")
    );
}

#[tokio::test]
async fn opening_a_pr_through_api_sends_nothing_and_points_to_pr_open() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    let answer = api_call(
        (&state, &host),
        ("root1", "room1"),
        json!({ "method": "POST", "path": "/repos/owner/repo/pulls", "body": { "head": "x", "base": "main", "title": "t" } }),
    )
    .await
    .unwrap();
    assert_eq!(answer["sent"], false);
    assert!(
        answer["message"]
            .as_str()
            .unwrap()
            .contains("pr tool with action open")
    );
    assert!(seen.lock().unwrap().is_empty());
    assert!(host.submitted_ops().is_empty());
}

#[tokio::test]
async fn without_ops_nothing_is_sent() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    host.unmount_ops();
    let err = api_call(
        (&state, &host),
        ("root1", "room1"),
        comment("/repos/owner/repo/issues/4/comments"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "service_not_found");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_oversized_body_is_refused() {
    let (state, host) = rig().await;
    let huge = "a".repeat(1024 * 1024 + 1);
    let err = api_call(
        (&state, &host),
        ("root1", "room1"),
        json!({ "method": "POST", "path": "/repos/owner/repo/issues", "body": { "body": huge } }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "invalid");
    assert!(host.submitted_ops().is_empty());
}

async fn execute(
    host: &Arc<MockHost>,
    state: &PluginState,
    approved: Value,
) -> Result<Value, HostError> {
    let h: Arc<dyn Host> = Arc::clone(host) as Arc<dyn Host>;
    api::dispatch(state, h, (SERVICE, "execute_approved"), approved).await
}

fn approved(kind: &str, room: &str, by: &str) -> Value {
    json!({
        "kind": kind,
        "room_id": room,
        "requested_by": by,
        "args": { "method": "PATCH", "path": "/repos/owner/repo/issues/4", "query": {"x": "1"}, "body": { "title": "new" } }
    })
}

#[tokio::test]
async fn execute_approved_sends_exactly_the_stored_request() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    let out = execute(
        &host,
        &state,
        approved("github.edit.foreign", "room1", "dyna.github"),
    )
    .await
    .unwrap();
    assert_eq!(out["status"], 200);
    let sent = seen.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "PATCH");
    assert_eq!(
        sent[0].1,
        "https://api.github.com/repos/owner/repo/issues/4?x=1"
    );
    assert_eq!(sent[0].2.as_deref(), Some(r#"{"title":"new"}"#));
}

#[tokio::test]
async fn execute_approved_refuses_other_requesters_other_rooms_and_other_kinds() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    for (kind, room, by) in [
        ("github.edit", "room1", "dyna.rooms"),
        ("github.edit", "room2", "dyna.github"),
        ("github.merge", "room1", "dyna.github"),
        ("hostexec.grant", "room1", "dyna.github"),
    ] {
        let err = execute(&host, &state, approved(kind, room, by))
            .await
            .unwrap_err();
        assert_eq!(err.code, "forbidden", "{kind} {room} {by}");
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn execute_approved_never_opens_a_pr() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    let mut call = approved("github.pr-open", "room1", "dyna.github");
    call["args"] =
        json!({ "method": "POST", "path": "/repos/owner/repo/pulls", "body": { "head": "x" } });
    let err = execute(&host, &state, call).await.unwrap_err();
    assert_eq!(err.code, "forbidden");
    assert!(seen.lock().unwrap().is_empty());
}
