use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::http::HttpResponse;
use serde_json::{Value, json};

use crate::ops::{PluginState, PrStatusRes, record_branch};
use crate::ops_open::PrOpenRes;
use crate::store::BranchGrant;
use crate::tests::mock_host::{MockHost, MockPull, call_owner, call_session};

async fn open_fixture() -> (PluginState, Arc<MockHost>) {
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
    record_branch(
        host.as_ref(),
        BranchGrant {
            repo: "owner/repo".to_owned(),
            session_id: "worker".to_owned(),
            branch: "pr-worker".to_owned(),
            recorded_at_ms: 1,
        },
    )
    .await
    .unwrap();
    (state, host)
}

#[tokio::test]
async fn test_pr_open_github_error_is_redacted() {
    let (state, host) = open_fixture().await;
    host.set_http_hook(Arc::new(|_| {
        Some(HttpResponse {
            status: 422,
            headers: BTreeMap::new(),
            body: r#"{"message":"secret-token is invalid","errors":[{"message":"No commits between main and head"}]}"#.to_owned(),
        })
    }));
    let err = call_session(
        &state,
        &host,
        ("worker", "room1"),
        "pr_open",
        json!({ "repo": "owner/repo", "title": "Trial", "base": "main" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "github_failed");
    assert!(!err.message.contains("secret-token"));
    assert!(err.message.contains("***"));
    assert!(err.message.contains("No commits between"));
}

#[tokio::test]
async fn test_pr_open_rejects_unowned_head() {
    let (state, host) = open_fixture().await;
    host.set_http_hook(Arc::new(|_| panic!("unowned head reached GitHub")));
    let err = call_session(
        &state,
        &host,
        ("worker", "room1"),
        "pr_open",
        json!({ "repo": "owner/repo", "title": "Trial", "base": "main", "head": "v2/another" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "forbidden");
    assert!(err
        .message
        .contains("push to pr-worker, or to a name that starts with pr-worker-"));
}

#[tokio::test]
async fn test_pr_open_reports_default_head_when_github_refuses() {
    let (state, host) = open_fixture().await;
    host.set_http_hook(Arc::new(|_| {
        Some(HttpResponse {
            status: 422,
            headers: BTreeMap::new(),
            body: r#"{"message":"Validation Failed","errors":[{"message":"No commits between main and head"}]}"#.to_owned(),
        })
    }));
    let err1 = call_session(
        &state,
        &host,
        ("worker", "room1"),
        "pr_open",
        json!({ "repo": "owner/repo", "title": "Trial", "base": "main", "head": "" }),
    )
    .await
    .unwrap_err();
    assert!(err1
        .message
        .contains("head was not given and defaulted to pr-worker; head names another branch"));
    let err2 = call_session(
        &state,
        &host,
        ("worker", "room1"),
        "pr_open",
        json!({ "repo": "owner/repo", "title": "Trial", "base": "main", "head": "pr-worker" }),
    )
    .await
    .unwrap_err();
    assert!(!err2.message.contains("defaulted"));
}

#[tokio::test]
async fn test_pr_open_result_leaves_out_body_and_survives_late_failure() {
    let (state, host) = open_fixture().await;
    host.set_http_hook(Arc::new(|_| {
        Some(HttpResponse {
            status: 201,
            headers: BTreeMap::new(),
            body: r#"{"number":433}"#.to_owned(),
        })
    }));
    let req = json!({
        "repo": "owner/repo",
        "title": "Trial",
        "body": "long body ".repeat(100),
        "base": "main"
    });
    let first_val = call_session(&state, &host, ("worker", "room1"), "pr_open", req.clone())
        .await
        .unwrap();
    assert!(!first_val.to_string().contains("\"body\""));
    let first: PrOpenRes = serde_json::from_value(first_val).unwrap();
    assert_eq!(first.number, 433);
    let second: PrOpenRes = serde_json::from_value(
        call_session(&state, &host, ("worker", "room1"), "pr_open", req)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(second.url, "https://github.com/owner/repo/pull/433");
    assert!(second.output.contains(&second.url));
    assert!(second.output.contains("recording its owner failed"));
}

#[tokio::test]
async fn test_pr_open_sends_every_field_to_github() {
    let (state, host) = open_fixture().await;
    let sent: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let sent_h = Arc::clone(&sent);
    host.set_http_hook(Arc::new(move |req| {
        let parsed: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
        *sent_h.lock().unwrap() = Some(parsed);
        Some(HttpResponse {
            status: 201,
            headers: BTreeMap::new(),
            body: r#"{"number":434}"#.to_owned(),
        })
    }));
    let res_val = call_session(
        &state,
        &host,
        ("worker", "room1"),
        "pr_open",
        json!({
            "repo": "owner/repo",
            "title": "Trial",
            "body": "## What\nthe body",
            "base": "main",
            "draft": true
        }),
    )
    .await
    .unwrap();
    assert!(!res_val.to_string().contains("\"body\""));
    let got = sent.lock().unwrap().clone().unwrap();
    assert_eq!(
        got,
        json!({
            "title": "Trial",
            "body": "## What\nthe body",
            "base": "main",
            "head": "pr-worker",
            "draft": true
        })
    );
}

fn hook_pr_create(host: &MockHost, repo: &'static str, number: i64) {
    host.set_http_hook(Arc::new(move |req| {
        if req.method == "POST" && req.url.ends_with(&format!("/repos/{repo}/pulls")) {
            return Some(HttpResponse {
                status: 201,
                headers: BTreeMap::new(),
                body: format!(r#"{{"number":{number}}}"#),
            });
        }
        None
    }));
}

#[tokio::test]
async fn test_draft_open_untrack_and_parent_retrack() {
    let (state, host) = open_fixture().await;
    host.add_pull(MockPull {
        repo: "owner/repo".to_owned(),
        number: 435,
        title: "Draft".to_owned(),
        draft: true,
        head: "commit-sha".to_owned(),
        head_branch: "pr-worker".to_owned(),
        ..MockPull::default()
    });
    hook_pr_create(&host, "owner/repo", 435);
    let opened: PrOpenRes = serde_json::from_value(
        call_session(&state, &host, ("worker", "room1"), "pr_open", json!({ "repo": "owner/repo", "title": "Draft", "base": "main", "draft": true }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(opened.draft);
    call_session(&state, &host, ("worker", "room1"), "pr_untrack", json!({ "repo": "owner/repo", "number": 435 })).await.unwrap();
    call_owner(&state, &host, "pr_track", json!({ "repo": "owner/repo", "number": 435, "session_id": "parent", "room_id": "room1", "subtree_sessions": ["worker"] })).await.unwrap();
    let status: PrStatusRes = serde_json::from_value(
        call_session(&state, &host, ("parent", "room1"), "pr_status", json!({ "repo": "owner/repo", "number": 435 })).await.unwrap(),
    )
    .unwrap();
    assert_eq!(status.session_id, "parent");
    assert_eq!(status.head_branch, "pr-worker");
}

#[tokio::test]
async fn test_pr_open_on_another_room_repository() {
    let (state, host) = open_fixture().await;
    call_owner(&state, &host, "register_repo", json!({ "repo": "owner/secondary", "room_id": "room1" })).await.unwrap();
    record_branch(
        host.as_ref(),
        BranchGrant {
            repo: "owner/secondary".to_owned(),
            session_id: "root".to_owned(),
            branch: "pr-worker-held".to_owned(),
            recorded_at_ms: 1,
        },
    )
    .await
    .unwrap();
    host.add_pull(MockPull {
        repo: "owner/secondary".to_owned(),
        number: 37,
        title: "Secondary".to_owned(),
        rollup: "FAILURE".to_owned(),
        review_decision: "CHANGES_REQUESTED".to_owned(),
        ..MockPull::default()
    });
    hook_pr_create(&host, "owner/secondary", 37);
    assert_eq!(call_session(&state, &host, ("worker", "room1"), "pr_open", json!({ "repo": "owner/outside", "title": "Secondary", "base": "main" })).await.unwrap_err().code, "forbidden");
    assert_eq!(call_session(&state, &host, ("worker", "room1"), "pr_open", json!({ "repo": "owner/secondary", "title": "Secondary", "base": "main", "head": "someone-elses-branch" })).await.unwrap_err().code, "forbidden");
    assert_eq!(call_session(&state, &host, ("worker", "room1"), "pr_open", json!({ "repo": "owner/secondary", "title": "Secondary", "base": "main", "head": "pr-worker-held" })).await.unwrap_err().code, "forbidden");
    let opened: PrOpenRes = serde_json::from_value(
        call_session(&state, &host, ("worker", "room1"), "pr_open", json!({ "repo": "owner/secondary", "title": "Secondary", "base": "main" })).await.unwrap(),
    )
    .unwrap();
    assert_eq!(opened.url, "https://github.com/owner/secondary/pull/37");
    call_owner(&state, &host, "poll", json!({})).await.unwrap();
    assert_eq!(host.notices().len(), 1);
    assert!(host.notices()[0].text.contains("owner/secondary#37"));
}
