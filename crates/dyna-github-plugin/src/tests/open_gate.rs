use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::http::HttpResponse;
use serde_json::{Value, json};

use crate::ops::PluginState;
use crate::ops_open::PrOpenRes;
use crate::store::load_prs;
use crate::tests::mock_host::{MockHost, call_owner, call_session};

async fn rig() -> (PluginState, Arc<MockHost>) {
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
    host.add_session("room1", "worker", "worker");
    host.add_session("room2", "worker2", "worker");
    (state, host)
}

fn created(host: &MockHost, number: i64) -> Arc<Mutex<Vec<Value>>> {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&sent);
    host.set_http_hook(Arc::new(move |req| {
        if req.method != "POST" || !req.url.ends_with("/pulls") {
            return None;
        }
        seen.lock()
            .unwrap()
            .push(serde_json::from_str(req.body.as_deref().unwrap()).unwrap());
        Some(HttpResponse {
            status: 201,
            headers: BTreeMap::new(),
            body: format!(r#"{{"number":{number}}}"#),
        })
    }));
    sent
}

fn open(repo: &str, head: &str) -> Value {
    json!({ "repo": repo, "title": "Trial", "base": "main", "head": head })
}

#[tokio::test]
async fn pr_open_goes_through_ops_as_auto_then_posts_records_and_tracks() {
    let (state, host) = rig().await;
    let sent = created(&host, 50);
    let opened: PrOpenRes = serde_json::from_value(
        call_session(
            &state,
            &host,
            ("worker", "room1"),
            "pr_open",
            open("owner/repo", ""),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(opened.number, 50);
    let ops = host.submitted_ops();
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0]["kind"], "github.pr_open");
    assert_eq!(ops[0]["class"], "auto");
    assert_eq!(ops[0]["actor_session"], "worker");
    assert_eq!(ops[0]["room_id"], "room1");
    assert_eq!(ops[0]["plugin_id"], "dyna.github");
    assert_eq!(ops[0]["execute_service"], "service.dyna_github");
    assert_eq!(sent.lock().unwrap().len(), 1);
    assert_eq!(sent.lock().unwrap()[0]["head"], "worker");
    let tracked = load_prs(host.as_ref()).await.unwrap();
    assert_eq!(tracked["owner/repo#50"].session_id, "worker");
    assert!(
        host.holds()
            .iter()
            .any(|h| h.action == "hold" && h.session_id == "worker" && h.id == "owner/repo#50")
    );
}

#[tokio::test]
async fn pr_open_without_ops_fails_closed_and_posts_nothing() {
    let (state, host) = rig().await;
    host.unmount_ops();
    host.set_http_hook(Arc::new(|_| panic!("reached GitHub without ops")));
    let err = call_session(
        &state,
        &host,
        ("worker", "room1"),
        "pr_open",
        open("owner/repo", ""),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "service_not_found");
    assert!(load_prs(host.as_ref()).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_head_must_be_the_session_name_or_start_with_it_and_a_dash() {
    let (state, host) = rig().await;
    let sent = created(&host, 51);
    for head in ["worker", "worker-topic"] {
        call_session(
            &state,
            &host,
            ("worker", "room1"),
            "pr_open",
            open("owner/repo", head),
        )
        .await
        .unwrap();
    }
    let heads: Vec<Value> = sent
        .lock()
        .unwrap()
        .iter()
        .map(|b| b["head"].clone())
        .collect();
    assert_eq!(heads, ["worker", "worker-topic"]);
    for head in ["other", "workerx", "pr-worker", "main"] {
        let err = call_session(
            &state,
            &host,
            ("worker", "room1"),
            "pr_open",
            open("owner/repo", head),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "forbidden", "{head}");
    }
    assert_eq!(sent.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_repository_of_another_room_is_refused_even_with_a_matching_name() {
    let (state, host) = rig().await;
    host.set_http_hook(Arc::new(|_| panic!("reached GitHub")));
    let err = call_session(
        &state,
        &host,
        ("worker", "room1"),
        "pr_open",
        open("owner/other", "worker"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "forbidden");
    assert!(host.submitted_ops().is_empty());
}

#[tokio::test]
async fn a_session_unknown_to_rooms_cannot_open() {
    let (state, host) = rig().await;
    let err = call_session(
        &state,
        &host,
        ("ghost", "room1"),
        "pr_open",
        open("owner/repo", ""),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "session_not_found");
    assert!(host.submitted_ops().is_empty());
}
