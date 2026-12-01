use std::collections::BTreeMap;
use std::sync::Arc;

use nacho_contracts::http::HttpResponse;
use serde_json::{Value, json};

use crate::host::HostError;
use crate::ops::PluginState;
use crate::tests::gate::{recorder, rig};
use crate::tests::mock_host::{MockHost, call_session};

async fn typed(
    (state, host): (&PluginState, &Arc<MockHost>),
    session: &str,
    method: &str,
    args: Value,
) -> Result<Value, HostError> {
    call_session(state, host, (session, "room1"), method, args).await
}

type Row = (&'static str, Value, &'static str, &'static str, Value);

async fn sent_for(rows: Vec<Row>) {
    for (method, args, http, path, body) in rows {
        let (state, host) = rig().await;
        let seen = recorder(&host);
        typed((&state, &host), "root1", method, args).await.unwrap();
        let sent = seen.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "{method}");
        assert_eq!(sent[0].0, http, "{method}");
        assert_eq!(
            sent[0].1,
            format!("https://api.github.com{path}"),
            "{method}"
        );
        let got: Value = sent[0]
            .2
            .as_deref()
            .map_or(Value::Null, |b| serde_json::from_str(b).unwrap());
        assert_eq!(got, body, "{method}");
    }
}

#[rustfmt::skip]
#[tokio::test]
async fn pr_actions_send_the_request_github_api_would() {
    let r = "owner/repo";
    sent_for(vec![
        ("pr_read", json!({"repo": r, "number": 3}), "GET", "/repos/owner/repo/pulls/3", Value::Null),
        ("pr_comment", json!({"repo": r, "number": 3, "body": "hi"}), "POST", "/repos/owner/repo/issues/3/comments", json!({"body": "hi"})),
        ("pr_review", json!({"repo": r, "number": 3, "event": "approve", "body": "ok"}), "POST", "/repos/owner/repo/pulls/3/reviews", json!({"event": "APPROVE", "body": "ok"})),
        ("pr_merge", json!({"repo": r, "number": 3, "method": "squash", "commit_title": "t"}), "PUT", "/repos/owner/repo/pulls/3/merge", json!({"merge_method": "squash", "commit_title": "t"})),
        ("pr_close", json!({"repo": r, "number": 3}), "PATCH", "/repos/owner/repo/pulls/3", json!({"state": "closed"})),
        ("pr_reopen", json!({"repo": r, "number": 3}), "PATCH", "/repos/owner/repo/pulls/3", json!({"state": "open"})),
        ("pr_edit", json!({"repo": r, "number": 3, "title": "t"}), "PATCH", "/repos/owner/repo/pulls/3", json!({"title": "t"})),
        ("pr_edit", json!({"repo": r, "number": 3, "labels": ["a"]}), "PATCH", "/repos/owner/repo/issues/3", json!({"labels": ["a"]})),
    ])
    .await;
}

#[rustfmt::skip]
#[tokio::test]
async fn issue_actions_send_the_request_github_api_would() {
    let r = "owner/repo";
    sent_for(vec![
        ("issue_open", json!({"repo": r, "title": "t", "labels": ["a"]}), "POST", "/repos/owner/repo/issues", json!({"title": "t", "labels": ["a"]})),
        ("issue_read", json!({"repo": r, "number": 4}), "GET", "/repos/owner/repo/issues/4", Value::Null),
        ("issue_comment", json!({"repo": r, "number": 4, "body": "hi"}), "POST", "/repos/owner/repo/issues/4/comments", json!({"body": "hi"})),
        ("issue_edit", json!({"repo": r, "number": 4, "assignees": ["bob"]}), "PATCH", "/repos/owner/repo/issues/4", json!({"assignees": ["bob"]})),
        ("issue_close", json!({"repo": r, "number": 4, "reason": "not_planned"}), "PATCH", "/repos/owner/repo/issues/4", json!({"state": "closed", "state_reason": "not_planned"})),
        ("issue_reopen", json!({"repo": r, "number": 4}), "PATCH", "/repos/owner/repo/issues/4", json!({"state": "open"})),
    ])
    .await;
}

#[tokio::test]
async fn a_workers_typed_writes_wait_with_the_gates_kinds_and_normalised_args() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    let r = "owner/repo";
    let calls = [
        ("pr_comment", json!({"repo": r, "number": 3, "body": "x"})),
        (
            "pr_review",
            json!({"repo": r, "number": 3, "event": "request_changes", "body": "no"}),
        ),
        (
            "pr_review",
            json!({"repo": r, "number": 3, "event": "approve"}),
        ),
        (
            "pr_review",
            json!({"repo": r, "number": 3, "event": "comment", "body": "hm"}),
        ),
        ("pr_merge", json!({"repo": r, "number": 3})),
        ("pr_close", json!({"repo": r, "number": 3})),
        ("issue_open", json!({"repo": r, "title": "t"})),
    ];
    for (method, args) in calls {
        let out = typed((&state, &host), "worker", method, args)
            .await
            .unwrap();
        assert_eq!(out["state"], "pending", "{method}");
    }
    let ops = host.submitted_ops();
    let kinds: Vec<&str> = ops.iter().map(|o| o["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "github.comment.foreign",
            "github.review-changes.foreign",
            "github.approve.foreign",
            "github.comment.foreign",
            "github.merge.foreign",
            "github.close.foreign",
            "github.edit"
        ]
    );
    assert_eq!(ops[1]["args"]["body"]["event"], "REQUEST_CHANGES");
    assert_eq!(ops[2]["args"]["path"], "/repos/owner/repo/pulls/3/reviews");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn bad_arguments_are_invalid_input_and_send_nothing() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    let r = "owner/repo";
    let calls = [
        ("pr_comment", json!({"repo": r, "body": "x"})),
        ("pr_comment", json!({"repo": r, "number": 3})),
        (
            "pr_comment",
            json!({"repo": "nope", "number": 3, "body": "x"}),
        ),
        (
            "pr_review",
            json!({"repo": r, "number": 3, "event": "dismiss"}),
        ),
        ("pr_review", json!({"repo": r, "number": 3})),
        (
            "pr_review",
            json!({"repo": r, "number": 3, "event": "comment"}),
        ),
        (
            "pr_review",
            json!({"repo": r, "number": 3, "event": "request_changes", "body": " "}),
        ),
        (
            "pr_merge",
            json!({"repo": r, "number": 3, "method": "fast"}),
        ),
        ("pr_edit", json!({"repo": r, "number": 3})),
        ("issue_open", json!({"repo": r})),
        (
            "issue_close",
            json!({"repo": r, "number": 4, "reason": "x"}),
        ),
        ("issue_read", json!({"repo": r, "number": 0})),
    ];
    for (method, args) in calls {
        let err = typed((&state, &host), "root1", method, args)
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_input", "{method}");
    }
    assert!(host.submitted_ops().is_empty());
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn writes_outside_the_room_are_refused_and_reads_follow_the_public_rule() {
    let (state, host) = rig().await;
    host.set_http_hook(Arc::new(|req| {
        let private = req.url.ends_with("/repos/acme/secret");
        Some(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: format!(r#"{{"private":{private}}}"#),
        })
    }));
    let write = typed(
        (&state, &host),
        "root1",
        "pr_comment",
        json!({"repo": "acme/open", "number": 1, "body": "x"}),
    )
    .await
    .unwrap_err();
    assert_eq!(write.code, "forbidden");
    let private = typed(
        (&state, &host),
        "worker",
        "pr_read",
        json!({"repo": "acme/secret", "number": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(private.code, "forbidden");
    let public = typed(
        (&state, &host),
        "worker",
        "pr_read",
        json!({"repo": "acme/open", "number": 1}),
    )
    .await
    .unwrap();
    assert_eq!(public["status"], 200);
}

#[tokio::test]
async fn a_roots_merge_runs_at_once_and_returns_the_result() {
    let (state, host) = rig().await;
    recorder(&host);
    let out = typed(
        (&state, &host),
        "root1",
        "pr_merge",
        json!({"repo": "owner/repo", "number": 3}),
    )
    .await
    .unwrap();
    assert_eq!(out["status"], 200);
    assert!(out.get("op_id").is_none());
    assert_eq!(host.submitted_ops()[0]["kind"], "github.merge.foreign");
}

#[tokio::test]
async fn pr_close_ignores_a_reason_and_issue_close_sends_it() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    let args = json!({"repo": "owner/repo", "number": 3, "reason": "not_planned"});
    typed((&state, &host), "root1", "pr_close", args.clone())
        .await
        .unwrap();
    typed((&state, &host), "root1", "issue_close", args)
        .await
        .unwrap();
    let sent = seen.lock().unwrap().clone();
    assert_eq!(sent[0].2.as_deref(), Some(r#"{"state":"closed"}"#));
    assert!(sent[1].2.as_deref().unwrap().contains("state_reason"));
}

#[tokio::test]
async fn a_failing_second_edit_request_does_not_hide_the_first() {
    let (state, host) = rig().await;
    host.set_http_hook(Arc::new(|req| {
        let status = if req.url.contains("/issues/") {
            500
        } else {
            200
        };
        Some(HttpResponse {
            status,
            headers: BTreeMap::new(),
            body: "{}".to_owned(),
        })
    }));
    let args = json!({"repo": "owner/repo", "number": 3, "title": "t", "labels": ["a"]});
    let out = typed((&state, &host), "root1", "pr_edit", args)
        .await
        .unwrap();
    let results = out["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[1]["ok"], false);
    assert_eq!(results[1]["code"], "github_failed");
}

#[tokio::test]
async fn an_omitted_repo_is_the_rooms_only_repository() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    typed((&state, &host), "root1", "issue_read", json!({"number": 4}))
        .await
        .unwrap();
    assert_eq!(
        seen.lock().unwrap()[0].1,
        "https://api.github.com/repos/owner/repo/issues/4"
    );
    host.add_session("room3", "lone", "lone");
    let none = call_session(
        &state,
        &host,
        ("lone", "room3"),
        "issue_read",
        json!({"number": 4}),
    )
    .await
    .unwrap_err();
    assert_eq!(none.code, "invalid_input");
    assert_eq!(seen.lock().unwrap().len(), 1);
}
