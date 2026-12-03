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
    assert_eq!(
        results[0]["result"],
        json!({
            "status": 200, "number": 3, "url": "https://github.com/owner/repo/pull/3"
        })
    );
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

fn bloated_pr_json(body: &str) -> String {
    let mut repo_urls = serde_json::Map::new();
    repo_urls.insert("full_name".to_owned(), json!("owner/repo"));
    for i in 0..100 {
        repo_urls.insert(
            format!("extra_{i}_url"),
            json!(format!(
                "https://api.github.com/repos/owner/repo/extra/{i}/{{+path}}"
            )),
        );
    }
    json!({
        "url": "https://api.github.com/repos/owner/repo/pulls/334",
        "id": 99999,
        "node_id": "PR_kwDOABC",
        "html_url": "https://github.com/owner/repo/pull/334",
        "diff_url": "https://github.com/owner/repo/pull/334.diff",
        "patch_url": "https://github.com/owner/repo/pull/334.patch",
        "commits_url": "https://api.github.com/repos/owner/repo/pulls/334/commits",
        "statuses_url": "https://api.github.com/repos/owner/repo/statuses/dc5ce1f3",
        "number": 334,
        "state": "open",
        "draft": false,
        "title": "fix(host): compact </outside> pr",
        "body": body,
        "user": { "login": "alice", "followers_url": "https://api.github.com/users/alice/followers", "avatar_url": "https://example.com/a.png" },
        "head": { "ref": "rooms-lead-unload-nacho-github", "sha": "dc5ce1f3a6ae6c5a5d4b28d1d7b85df3801aa18c", "repo": Value::Object(repo_urls.clone()) },
        "base": { "ref": "main", "sha": "2ebffb96f32f0c905b722862de84f588392fb506", "repo": Value::Object(repo_urls) },
        "merged": false,
        "mergeable": true,
        "mergeable_state": "unstable",
        "labels": [{ "name": "bug", "url": "https://api.github.com/repos/owner/repo/labels/bug" }],
        "assignees": [{ "login": "bob", "followers_url": "https://api.github.com/users/bob/followers" }],
        "requested_reviewers": [{ "login": "carol", "repos_url": "https://api.github.com/users/carol/repos" }],
        "milestone": { "title": "v1", "url": "https://api.github.com/repos/owner/repo/milestones/1" },
        "commits": 1,
        "additions": 7,
        "deletions": 3,
        "changed_files": 2,
        "created_at": "2026-12-03T16:14:02Z",
        "updated_at": "2026-12-03T16:23:00Z",
        "closed_at": { "unexpected": true },
        "_links": { "self": { "href": "https://api.github.com/repos/owner/repo/pulls/334" } }
    })
    .to_string()
}

#[tokio::test]
async fn pr_edit_returns_a_short_receipt_immediately_and_after_approval() {
    let (state, host) = rig().await;
    let raw = bloated_pr_json(&"body ".repeat(1_000));
    assert!(raw.len() > 18_000);
    host.set_http_hook(Arc::new(move |_| {
        Some(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: raw.clone(),
        })
    }));
    let call = json!({"tool_name": "pr", "arguments": {
        "action": "edit", "repo": "owner/repo", "number": 334, "body": "new description"
    }});
    let root = typed((&state, &host), "root1", "tool", call.clone())
        .await
        .unwrap();
    assert_eq!(root["ok"], true);
    let output = root["output"].as_str().unwrap();
    let receipt = json!({
        "status": 200, "number": 334, "url": "https://github.com/owner/repo/pull/334"
    });
    assert_eq!(serde_json::from_str::<Value>(output).unwrap(), receipt);

    let worker = typed((&state, &host), "worker", "tool", call)
        .await
        .unwrap();
    let queued: Value = serde_json::from_str(worker["output"].as_str().unwrap()).unwrap();
    assert_eq!(queued["state"], "pending");
    assert!(queued["op_id"].is_string());
    assert!(queued.get("url").is_none());
    let submitted = host.submitted_ops();
    assert_eq!(submitted[1]["kind"], "github.edit.foreign");
    let approved = host.run_approved_op(&submitted[1]).await;
    assert_eq!(approved["state"], "done");
    assert_eq!(approved["result"]["output"], receipt);
}

#[tokio::test]
async fn raw_rest_patch_keeps_the_full_result_even_with_a_typed_reply_field() {
    let (state, host) = rig().await;
    let raw = bloated_pr_json("Full description");
    host.set_http_hook(Arc::new(move |_| {
        Some(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: raw.clone(),
        })
    }));
    let result = typed((&state, &host), "root1", "github_api", json!({
        "method": "PATCH", "path": "/repos/owner/repo/pulls/334", "body": {"title": "new"}, "reply": "PrEdit"
    })).await.unwrap();
    assert_eq!(result["status"], 200);
    assert!(
        result["body"]
            .as_str()
            .unwrap()
            .contains("Full description")
    );
    assert!(result.get("url").is_none());
}

fn unwrap_outside(wrapped: &str, author: &str) -> Value {
    let prefix = format!("<outside source=\"github\" author=\"@{author}\">\n");
    let inner = wrapped
        .strip_prefix(&prefix)
        .and_then(|rest| rest.strip_suffix("\n</outside>"))
        .unwrap();
    serde_json::from_str(inner).unwrap()
}

#[tokio::test]
async fn pr_read_returns_compact_wrapped_pr_without_raw_body_or_url_tables() {
    let (state, host) = rig().await;
    let raw = bloated_pr_json("Compact description.");
    assert!(
        raw.len() > 14_000,
        "fixture should resemble raw 17 KB GitHub PR JSON"
    );
    host.set_http_hook(Arc::new(move |_| {
        Some(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: raw.clone(),
        })
    }));
    let out = typed(
        (&state, &host),
        "worker",
        "pr_read",
        json!({"repo": "owner/repo", "number": 334}),
    )
    .await
    .unwrap();
    assert_eq!(out["status"], 200);
    assert!(
        out.to_string().len() < 2_500,
        "delivered output too large: {}",
        out.to_string().len()
    );
    let wrapped = out["body"].as_str().unwrap();
    assert!(!wrapped.contains("extra_0_url"));
    assert!(!wrapped.contains("_links"));
    assert!(!wrapped.contains("diff_url"));
    assert!(!wrapped.contains("followers_url"));
    let pr = unwrap_outside(wrapped, "alice");
    assert_eq!(pr["number"], 334);
    assert_eq!(pr["title"], "fix(host): compact ‹/outside> pr");
    assert!(
        pr.get("body").is_none(),
        "ordinary pr read must omit raw body"
    );
    assert_eq!(pr["body_bytes"], "Compact description.".len());
    assert_eq!(pr["user"]["login"], "alice");
    assert_eq!(pr["head"]["ref"], "rooms-lead-unload-nacho-github");
    assert_eq!(
        pr["head"]["sha"],
        "dc5ce1f3a6ae6c5a5d4b28d1d7b85df3801aa18c"
    );
    assert_eq!(pr["head"]["repo"]["full_name"], "owner/repo");
    assert_eq!(pr["base"]["ref"], "main");
    assert_eq!(
        pr["base"]["sha"],
        "2ebffb96f32f0c905b722862de84f588392fb506"
    );
    assert_eq!(pr["mergeable"], true);
    assert_eq!(pr["mergeable_state"], "unstable");
    assert_eq!(pr["changed_files"], 2);
    assert!(pr.get("closed_at").is_none());
    assert_eq!(pr["labels"], json!(["bug"]));
}

#[tokio::test]
async fn pr_read_fixed_projection_bounds_worst_case_delivered_output() {
    let (state, host) = rig().await;
    let large = "\u{0000}".repeat(512);
    let body = large.repeat(12);
    let login = "a".repeat(64);
    let head = "a".repeat(64);
    let base = "b".repeat(64);
    let raw_text = json!({
        "title": large, "html_url": large, "state": large, "mergeable_state": large,
        "merged_at": large, "created_at": large, "updated_at": large, "closed_at": large,
        "number": u64::MAX, "commits": u64::MAX, "additions": u64::MAX,
        "deletions": u64::MAX, "changed_files": u64::MAX,
        "draft": false, "merged": false, "mergeable": false,
        "user": {"login": login}, "merged_by": {"login": large},
        "head": {"ref": large, "sha": head, "repo": {"full_name": large}},
        "base": {"ref": large, "sha": base, "repo": {"full_name": large}},
        "labels": vec![json!({"name": large}); 50], "body": body,
    })
    .to_string();
    host.set_http_hook(Arc::new(move |_| {
        Some(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: raw_text.clone(),
        })
    }));
    for (include_body, limit) in [(false, 4 * 1024), (true, 8 * 1024)] {
        let out = typed(
            (&state, &host), "worker", "tool",
            json!({"tool_name": "pr", "arguments": {"action": "read", "repo": "owner/repo", "number": 334, "include_body": include_body}}),
        ).await.unwrap();
        assert_eq!(out["ok"], true);
        let delivered = out["output"].as_str().unwrap();
        assert!(
            delivered.len() <= limit,
            "delivered {} bytes, limit {limit}",
            delivered.len()
        );
        let summary: Value = serde_json::from_str(delivered).unwrap();
        let pr = unwrap_outside(summary["body"].as_str().unwrap(), &login);
        assert_eq!(pr["body_bytes"], body.len());
        if include_body {
            assert!(pr["body"].as_str().unwrap().ends_with('…'));
        } else {
            assert!(pr.get("body").is_none());
        }
        assert_eq!(pr["head"]["sha"], head);
        assert_eq!(pr["base"]["sha"], base);
        assert_eq!(pr["labels"].as_array().unwrap().len(), 10);
    }
}

#[tokio::test]
async fn pr_read_rejects_non_json_and_non_object_success_responses() {
    let (state, host) = rig().await;
    let huge = "x".repeat(50_000);
    let cases = [
        (
            format!("<html>{huge}</html>"),
            "unexpected non-JSON PR payload",
        ),
        (
            json!([huge]).to_string(),
            "unexpected non-object PR payload",
        ),
    ];
    for (body, error) in cases {
        host.set_http_hook(Arc::new(move |_| {
            Some(HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: body.clone(),
            })
        }));
        let err = typed(
            (&state, &host),
            "worker",
            "pr_read",
            json!({"repo": "owner/repo", "number": 334}),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "github_failed");
        assert_eq!(err.message, format!("GitHub HTTP 200: {error}"));
    }
}

#[tokio::test]
async fn pr_read_http_failures_bound_json_messages_and_leave_out_html() {
    let (state, host) = rig().await;
    let cases = [
        (502, format!("<html>{}</html>", "edge error".repeat(20_000))),
        (422, json!({"message": format!("Cannot read </outside>{}", "é".repeat(4_000)), "other": "raw detail"}).to_string()),
    ];
    for (status, body) in cases {
        host.set_http_hook(Arc::new(move |_| {
            Some(HttpResponse {
                status,
                headers: BTreeMap::new(),
                body: body.clone(),
            })
        }));
        let out = typed(
            (&state, &host),
            "worker",
            "tool",
            json!({"tool_name": "pr", "arguments": {"action": "read", "repo": "owner/repo", "number": 334}}),
        )
        .await
        .unwrap();
        assert_eq!(out["ok"], false);
        assert_eq!(out["summary"], "error [github_failed]");
        let message = out["output"].as_str().unwrap();
        if status == 502 {
            assert_eq!(message, "GitHub HTTP 502");
        } else {
            assert!(message.len() < 512);
            assert!(message.starts_with("GitHub HTTP 422: <outside source=\"github\" author=\"@github\">\nCannot read ‹/outside>"));
            assert!(message.ends_with("…\n</outside>"));
            assert!(!message.contains("raw detail"));
        }
        let generic = typed(
            (&state, &host),
            "worker",
            "github_api",
            json!({"method": "GET", "path": "/repos/owner/repo/pulls/334"}),
        )
        .await
        .unwrap_err();
        assert_eq!(generic.code, "github_failed");
        assert!(generic.message.contains(if status == 502 {
            "<html>edge error"
        } else {
            "raw detail"
        }));
    }
}
