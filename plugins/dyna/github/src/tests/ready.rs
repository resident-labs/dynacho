use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::http::HttpResponse;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError};
use crate::manifest::SERVICE;
use crate::ops::PluginState;
use crate::rest::{classify, normalise};
use crate::tests::gate::{api_call, rig};
use crate::tests::mock_host::{MockHost, MockPull, call_session};

type Sent = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

fn serve(host: &MockHost, draft: bool) -> Sent {
    let sent: Sent = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&sent);
    host.set_http_hook(Arc::new(move |req| {
        log.lock()
            .unwrap()
            .push((req.method.clone(), req.url.clone(), req.body.clone()));
        let body = if req.url.ends_with("/graphql") {
            r#"{"data":{"ok":true}}"#.to_owned()
        } else {
            format!(r#"{{"node_id":"PR_node3","draft":{draft},"user":{{"login":"o"}}}}"#)
        };
        Some(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body,
        })
    }));
    sent
}

fn mutations(sent: &Sent) -> Vec<Value> {
    sent.lock()
        .unwrap()
        .iter()
        .filter(|(_, url, _)| url.ends_with("/graphql"))
        .map(|(_, _, body)| serde_json::from_str(body.as_deref().unwrap()).unwrap())
        .collect()
}

async fn ready(
    (state, host): (&PluginState, &Arc<MockHost>),
    session: &str,
    method: &str,
    repo: &str,
) -> Result<Value, HostError> {
    let args = json!({ "repo": repo, "number": 3 });
    call_session(state, host, (session, "room1"), method, args).await
}

async fn execute(
    (state, host): (&PluginState, &Arc<MockHost>),
    kind: &str,
    args: Value,
) -> Result<Value, HostError> {
    let h: Arc<dyn Host> = Arc::clone(host) as Arc<dyn Host>;
    let approved = json!({
        "kind": kind, "room_id": "room1", "requested_by": "dyna.github", "args": args
    });
    api::dispatch(state, h, (SERVICE, "execute_approved"), approved).await
}

#[tokio::test]
async fn a_root_marks_a_draft_ready_with_the_fixed_mutation() {
    let (state, host) = rig().await;
    let sent = serve(&host, true);
    let out = ready((&state, &host), "root1", "pr_ready", "owner/repo")
        .await
        .unwrap();
    assert_eq!(out["status"], 200);
    let bodies = mutations(&sent);
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0]["query"]
            .as_str()
            .unwrap()
            .contains("markPullRequestReadyForReview")
    );
    assert_eq!(bodies[0]["variables"]["id"], "PR_node3");
    let ops = host.submitted_ops();
    assert_eq!(ops[0]["kind"], "github.edit.foreign");
    assert_eq!(
        ops[0]["args"],
        json!({"repo": "owner/repo", "number": 3, "node_id": "PR_node3", "action": "ready"})
    );
}

#[tokio::test]
async fn a_pr_already_in_the_requested_state_is_unchanged() {
    let (state, host) = rig().await;
    let sent = serve(&host, false);
    let out = ready((&state, &host), "root1", "pr_ready", "owner/repo")
        .await
        .unwrap();
    assert_eq!(out["unchanged"], true);
    assert!(mutations(&sent).is_empty());
    assert!(host.submitted_ops().is_empty());
    serve(&host, true);
    let out = ready((&state, &host), "root1", "pr_draft", "owner/repo")
        .await
        .unwrap();
    assert_eq!(out["unchanged"], true);
}

#[tokio::test]
async fn a_workers_request_waits_and_is_foreign_unless_it_owns_the_pr() {
    let (state, host) = rig().await;
    host.add_pull(MockPull {
        repo: "owner/repo".to_owned(),
        number: 3,
        ..MockPull::default()
    });
    host.add_session("room1", "other", "other");
    call_session(
        &state,
        &host,
        ("worker", "room1"),
        "pr_track",
        json!({"repo": "owner/repo", "number": 3}),
    )
    .await
    .unwrap();
    let sent = serve(&host, false);
    for session in ["worker", "other"] {
        let out = ready((&state, &host), session, "pr_draft", "owner/repo")
            .await
            .unwrap();
        assert_eq!(out["state"], "pending");
    }
    let kinds: Vec<Value> = host
        .submitted_ops()
        .iter()
        .map(|o| o["kind"].clone())
        .collect();
    assert_eq!(kinds, ["github.edit", "github.edit.foreign"]);
    assert!(mutations(&sent).is_empty());
}

#[tokio::test]
async fn github_api_cannot_send_graphql() {
    let (state, host) = rig().await;
    let sent = serve(&host, true);
    let norm = normalise(
        "POST",
        "/graphql",
        &Value::Null,
        &json!({"query": "{ viewer { login } }"}),
    )
    .unwrap();
    assert_eq!(classify(&norm, "root").group, "other");
    for session in ["root1", "worker"] {
        let body = json!({"query": "mutation { x }"});
        let call = json!({"method": "POST", "path": "/graphql", "body": body});
        let err = api_call((&state, &host), (session, "room1"), call)
            .await
            .unwrap_err();
        assert_eq!(err.code, "forbidden");
    }
    assert!(sent.lock().unwrap().is_empty());
    assert!(host.submitted_ops().is_empty());
}

#[tokio::test]
async fn execute_approved_refuses_tampered_requests() {
    let (state, host) = rig().await;
    let sent = serve(&host, true);
    let good = json!({"repo": "owner/repo", "number": 3, "node_id": "PR_node3", "action": "ready"});
    let mut tampered = good.clone();
    tampered["action"] = json!("deleteRepository");
    let mut moved = good.clone();
    moved["node_id"] = json!("PR_other");
    let mut elsewhere = good.clone();
    elsewhere["repo"] = json!("owner/other");
    let cases = [
        ("github.edit", tampered),
        ("github.edit", moved),
        ("github.edit", elsewhere),
        ("github.merge", good.clone()),
    ];
    for (kind, args) in cases {
        let err = execute((&state, &host), kind, args).await.unwrap_err();
        assert_eq!(err.code, "forbidden", "{kind}");
    }
    assert!(mutations(&sent).is_empty());
    execute((&state, &host), "github.edit", good).await.unwrap();
    assert_eq!(mutations(&sent).len(), 1);
}

#[tokio::test]
async fn a_repo_outside_the_room_is_refused() {
    let (state, host) = rig().await;
    let sent = serve(&host, true);
    let err = ready((&state, &host), "root1", "pr_ready", "owner/other")
        .await
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    assert!(sent.lock().unwrap().is_empty());
}
