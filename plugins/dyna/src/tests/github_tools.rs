use std::sync::Mutex;

use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolRes;
use nacho_kernel::{InterceptOutcome, Payload};
use serde_json::{Value, json};

use crate::api::{self, CallMeta, RoomsState};
use crate::github_tools::{
    OP_COMMENT_ISSUE, OP_CREATE_ISSUE, OP_CREATE_PR, OP_MERGE_PR, filter_tool_defs,
};
use crate::host::{Host, HostError, HostFuture, decode};
use crate::hydrate::{CheckoutBinding, CheckoutBindingState, NS_PUSH_BINDING, push_binding_key};
use crate::manifest::{SERVICE, TOPIC_GITHUB_CREATED};
use crate::push_store::{BranchPushState, NS_PUSH_BRANCH, push_branch_key};
use crate::store;

use super::FakeHost;

struct GithubToolTestHost {
    inner: FakeHost,
    github_calls: Mutex<Vec<(String, Value)>>,
    fail_created_emit: Mutex<bool>,
}

impl GithubToolTestHost {
    fn new() -> Self {
        Self {
            inner: FakeHost::default(),
            github_calls: Mutex::new(Vec::new()),
            fail_created_emit: Mutex::new(false),
        }
    }

    fn github_calls(&self) -> Vec<(String, Value)> {
        self.github_calls.lock().unwrap().clone()
    }
}

impl Host for GithubToolTestHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            if service == services::GITHUB {
                self.github_calls
                    .lock()
                    .unwrap()
                    .push((method.to_owned(), input.clone()));
                return match method {
                    "invoke_tool" => {
                        let name = input["tool_name"].as_str().unwrap_or("");
                        Ok(json!({
                            "ok": true,
                            "summary": format!("ran {name}"),
                            "output": "{\"ok\":true}"
                        }))
                    }
                    "create_pr" => Ok(json!({
                        "number": 42,
                        "title": input["title"],
                        "state": "open",
                        "draft": input.get("draft").and_then(Value::as_bool).unwrap_or(false),
                        "merged": false,
                        "head": input["head"],
                        "head_sha": "1111111111111111111111111111111111111111",
                        "base": input.get("base").and_then(Value::as_str).unwrap_or("main"),
                        "author": "octocat",
                        "labels": [],
                        "html_url": "https://github.com/org/repo/pull/42"
                    })),
                    "create_issue" => Ok(json!({
                        "number": 7,
                        "title": input["title"],
                        "state": "open",
                        "author": "octocat",
                        "labels": [],
                        "html_url": "https://github.com/org/repo/issues/7"
                    })),
                    "comment_issue" => Ok(json!({
                        "id": 99,
                        "html_url": "https://github.com/org/repo/issues/7#issuecomment-99"
                    })),
                    "merge_pr" => Ok(json!({
                        "merged": true,
                        "sha": "2222222222222222222222222222222222222222",
                        "message": "Pull Request successfully merged"
                    })),
                    other => Err(HostError::new("unknown_method", other)),
                };
            }
            self.inner.call(service, method, input).await
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            if topic == TOPIC_GITHUB_CREATED && *self.fail_created_emit.lock().unwrap() {
                return Err(HostError::new("emit_failed", "simulated emit failure"));
            }
            self.inner.emit(topic, data).await
        })
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.inner.emit_intercept(topic, data)
    }

    fn now_ms(&self) -> i64 {
        self.inner.now_ms()
    }
}

async fn room_call(
    state: &RoomsState,
    host: &GithubToolTestHost,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    api::dispatch(
        state,
        host,
        CallMeta {
            service: SERVICE,
            method,
        },
        input,
    )
    .await
}

async fn setup_room_with_worker(
    state: &RoomsState,
    host: &GithubToolTestHost,
) -> (String, String, String) {
    let created = room_call(
        state,
        host,
        "create_room",
        json!({ "name": "dev", "root_profile": "default" }),
    )
    .await
    .unwrap();
    let room_id = created["room"]["id"].as_str().unwrap().to_owned();
    let root_id = created["root_session"]["id"].as_str().unwrap().to_owned();
    room_call(
        state,
        host,
        "register_repo",
        json!({ "room_id": room_id, "repo": "org/repo" }),
    )
    .await
    .unwrap();
    let started = room_call(
        state,
        host,
        "start_session",
        json!({ "room_id": room_id, "name": "worker", "parent": root_id, "profile": "default" }),
    )
    .await
    .unwrap();
    let worker_id = started["session"]["id"].as_str().unwrap().to_owned();
    (room_id, root_id, worker_id)
}

async fn bind_checkout(host: &GithubToolTestHost, session_id: &str, repo: &str, branch: &str) {
    let binding = CheckoutBinding {
        session_id: session_id.to_owned(),
        workspace_id: "ws-1".to_owned(),
        repo: repo.to_owned(),
        repo_subpath: "org/repo".to_owned(),
        branch: branch.to_owned(),
        state: CheckoutBindingState::Ready {
            github_parent_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            expected_base_tree_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
            last_head_sha: None,
        },
    };
    store::put_kv(host, NS_PUSH_BINDING, &push_binding_key(session_id, repo), &binding)
        .await
        .unwrap();
}

async fn record_topic_push(host: &GithubToolTestHost, session_id: &str, repo: &str, branch: &str) {
    let state = BranchPushState {
        commit_sha: "cccccccccccccccccccccccccccccccccccccccc".to_owned(),
        tree_sha: "dddddddddddddddddddddddddddddddddddddddd".to_owned(),
        last_head_sha: None,
    };
    store::put_kv(
        host,
        NS_PUSH_BRANCH,
        &push_branch_key(session_id, repo, branch),
        &state,
    )
    .await
    .unwrap();
}

async fn invoke_gh(
    state: &RoomsState,
    host: &GithubToolTestHost,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> InvokeToolRes {
    let raw = room_call(
        state,
        host,
        "invoke_tool",
        json!({
            "session_id": session_id,
            "tool_name": tool_name,
            "arguments": arguments,
        }),
    )
    .await
    .unwrap();
    decode(raw).unwrap()
}

async fn classify_tool(
    state: &RoomsState,
    host: &GithubToolTestHost,
    ids: (&str, &str),
    tool_name: &str,
    arguments: Value,
) -> InterceptOutcome {
    let payload = Payload::json(&json!({
        "room_id": ids.0,
        "session_id": ids.1,
        "tool_name": tool_name,
        "arguments": arguments,
    }))
    .unwrap();
    crate::ops_policy::classify(state, host, payload).await.unwrap()
}

#[test]
fn filter_tool_defs_keeps_only_ten_allowed_tools_with_plain_descriptions() {
    let names = [
        "github_whoami",
        "github_create_repo",
        "github_create_branch",
        "github_get_file",
        "github_put_file",
        "github_commit_files",
        "github_create_pr",
        "github_list_prs",
        "github_read_pr",
        "github_merge_pr",
        "github_create_issue",
        "github_list_issues",
        "github_read_issue",
        "github_comment_issue",
        "github_future_unknown",
    ];
    let stock: Vec<ToolDef> = names
        .iter()
        .map(|name| ToolDef {
            name: (*name).to_owned(),
            description: format!("Stock {name}."),
            parameters: json!({"type": "object"}),
        })
        .collect();
    let filtered = filter_tool_defs(&stock);
    let kept: Vec<&str> = filtered.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(kept.len(), 10);
    for blocked in [
        "github_put_file",
        "github_commit_files",
        "github_create_branch",
        "github_create_repo",
        "github_future_unknown",
    ] {
        assert!(!kept.contains(&blocked), "{blocked} should be excluded");
    }
    for def in &filtered {
        assert!(!def.description.contains("via op"), "{}", def.description);
    }
    let merge_pr = filtered.iter().find(|d| d.name == "github_merge_pr").unwrap();
    assert!(merge_pr.description.contains("root-only"));
}

#[tokio::test]
async fn reads_are_free_for_room_repos_and_refused_outside_room() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new();
    let (room_id, _root_id, worker_id) = setup_room_with_worker(&state, &host).await;

    let read_classify = classify_tool(
        &state,
        &host,
        (&room_id, &worker_id),
        "github_list_prs",
        json!({ "owner": "org", "repo": "repo" }),
    )
    .await;
    assert!(matches!(read_classify, InterceptOutcome::Pass(_)));

    let ok = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_list_prs",
        json!({ "owner": "org", "repo": "repo" }),
    )
    .await;
    assert!(ok.ok, "{ok:?}");
    assert_eq!(host.github_calls().len(), 1);

    let denied = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_list_prs",
        json!({ "owner": "other", "repo": "secret" }),
    )
    .await;
    assert!(!denied.ok);
    assert!(denied.output.contains("not registered in this room"));
    assert_eq!(host.github_calls().len(), 1);
}

#[tokio::test]
async fn create_pr_enforces_durable_binding_and_topic_ownership() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new();
    let (_room_id, _root_id, worker_id) = setup_room_with_worker(&state, &host).await;

    let unbound = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_create_pr",
        json!({ "owner": "org", "repo": "repo", "title": "t", "head": "worker" }),
    )
    .await;
    assert!(!unbound.ok && unbound.output.contains("no checkout binding"));

    bind_checkout(&host, &worker_id, "org/repo", "worker").await;
    for (head, expected) in [
        ("other-session", "not allowed"),
        ("fork:worker", "invalid branch"),
        ("worker-topic", "has not been pushed"),
    ] {
        let res = invoke_gh(
            &state,
            &host,
            &worker_id,
            "github_create_pr",
            json!({ "owner": "org", "repo": "repo", "title": "t", "head": head }),
        )
        .await;
        assert!(!res.ok && res.output.contains(expected), "{head}: {res:?}");
    }
}

#[tokio::test]
async fn create_pr_executes_directly_tolerates_watch_emit_error_and_rechecks_repo() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new();
    let (room_id, _root_id, worker_id) = setup_room_with_worker(&state, &host).await;
    bind_checkout(&host, &worker_id, "org/repo", "worker").await;
    record_topic_push(&host, &worker_id, "org/repo", "worker-topic").await;

    *host.fail_created_emit.lock().unwrap() = true;
    let done = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_create_pr",
        json!({ "owner": "org", "repo": "repo", "title": "Fix bug", "head": "worker-topic" }),
    )
    .await;
    assert!(done.ok && done.summary == "Opened PR #42", "{done:?}");

    room_call(
        &state,
        &host,
        "unregister_repo",
        json!({ "room_id": room_id, "repo": "org/repo" }),
    )
    .await
    .unwrap();
    let revoked = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_create_pr",
        json!({ "owner": "org", "repo": "repo", "title": "Fix", "head": "worker-topic" }),
    )
    .await;
    assert!(!revoked.ok && revoked.summary.contains("repo_not_authorized"));
}

#[tokio::test]
async fn merge_pr_is_root_only_in_classify_and_execution() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new();
    let (room_id, root_id, worker_id) = setup_room_with_worker(&state, &host).await;

    let InterceptOutcome::Halt(refused_payload) = classify_tool(
        &state,
        &host,
        (&room_id, &worker_id),
        "github_merge_pr",
        json!({ "owner": "org", "repo": "repo", "number": 42 }),
    )
    .await
    else {
        panic!("expected non-root github_merge_pr to halt with refuse");
    };
    let refused: Value = refused_payload.parse_json().unwrap();
    assert_eq!(refused["decision"]["refuse"]["code"], "forbidden");

    let non_root = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_merge_pr",
        json!({ "owner": "org", "repo": "repo", "number": 42 }),
    )
    .await;
    assert!(!non_root.ok && non_root.output.contains("only the room's root"));

    let InterceptOutcome::Halt(root_gate_payload) = classify_tool(
        &state,
        &host,
        (&room_id, &root_id),
        "github_merge_pr",
        json!({ "owner": "org", "repo": "repo", "number": 42, "method": "squash" }),
    )
    .await
    else {
        panic!("expected root github_merge_pr to halt with gate");
    };
    let root_gate: Value = root_gate_payload.parse_json().unwrap();
    assert_eq!(root_gate["decision"]["gate"]["kind"], OP_MERGE_PR);

    let root_merge = invoke_gh(
        &state,
        &host,
        &root_id,
        "github_merge_pr",
        json!({ "owner": "org", "repo": "repo", "number": 42, "method": "squash" }),
    )
    .await;
    assert!(root_merge.ok && root_merge.summary == "Merged pull request");
    assert_eq!(host.github_calls().last().unwrap().0, "merge_pr");
}

#[tokio::test]
async fn create_issue_emits_created_event_and_comment_validates_number() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new();
    let (_room_id, root_id, _worker_id) = setup_room_with_worker(&state, &host).await;

    let issue_ok = invoke_gh(
        &state,
        &host,
        &root_id,
        "github_create_issue",
        json!({ "owner": "org", "repo": "repo", "title": "Bug" }),
    )
    .await;
    assert!(issue_ok.ok && issue_ok.summary == "Created issue #7");
    let created_events: Vec<_> = host
        .inner
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|(t, _)| t == TOPIC_GITHUB_CREATED)
        .cloned()
        .collect();
    assert_eq!(created_events.len(), 1);
    assert_eq!(created_events[0].1["kind"], "issue");

    let zero = invoke_gh(
        &state,
        &host,
        &root_id,
        "github_comment_issue",
        json!({ "owner": "org", "repo": "repo", "number": 0, "body": "hi" }),
    )
    .await;
    assert!(!zero.ok && zero.summary.contains("invalid_argument"));

    let comment_ok = invoke_gh(
        &state,
        &host,
        &root_id,
        "github_comment_issue",
        json!({ "owner": "org", "repo": "repo", "number": 7, "body": "hi" }),
    )
    .await;
    assert!(comment_ok.ok && comment_ok.summary == "Posted GitHub comment");
}

#[tokio::test]
async fn classify_cards_include_full_multiline_bodies_and_long_comments() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new();
    let (room_id, _root_id, worker_id) = setup_room_with_worker(&state, &host).await;
    bind_checkout(&host, &worker_id, "org/repo", "worker").await;

    let pr_body = "Line 1: summary\n\nLine 2: details\nLine 3: tested";
    let issue_body = "Problem:\nfirst line\nsecond line";
    let long_comment = format!("{} TAIL_AFTER_160_CHARS", "a".repeat(200));

    let cases = [
        (
            "github_create_pr",
            OP_CREATE_PR,
            json!({ "owner": "org", "repo": "repo", "title": "PR", "head": "worker", "body": pr_body }),
            pr_body,
        ),
        (
            "github_create_issue",
            OP_CREATE_ISSUE,
            json!({ "owner": "org", "repo": "repo", "title": "Issue", "body": issue_body }),
            issue_body,
        ),
        (
            "github_comment_issue",
            OP_COMMENT_ISSUE,
            json!({ "owner": "org", "repo": "repo", "number": 7, "body": long_comment }),
            long_comment.as_str(),
        ),
    ];

    for (tool, expected_kind, args, expected_body) in cases {
        let InterceptOutcome::Halt(raw) =
            classify_tool(&state, &host, (&room_id, &worker_id), tool, args).await
        else {
            panic!("expected gate for {tool}");
        };
        let val: Value = raw.parse_json().unwrap();
        let gate = &val["decision"]["gate"];
        assert_eq!(gate["kind"], expected_kind);
        assert_eq!(gate["card"]["details"]["body"], expected_body);
        assert!(gate.get("snapshot").is_none());
    }
}

#[tokio::test]
async fn root_can_open_pr_from_closed_child_branch_and_is_refused_for_unknown_branch() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new();
    let (room_id, root_id, _worker_id) = setup_room_with_worker(&state, &host).await;

    let child = room_call(
        &state,
        &host,
        "start_session",
        json!({ "room_id": room_id, "name": "quota-lead", "parent": root_id, "profile": "default" }),
    )
    .await
    .unwrap();
    let child_id = child["session"]["id"].as_str().unwrap().to_owned();
    bind_checkout(&host, &child_id, "org/repo", "quota-lead").await;
    record_topic_push(&host, &child_id, "org/repo", "quota-lead-fix").await;

    room_call(
        &state,
        &host,
        "close_session",
        json!({ "room_id": room_id, "session_id": child_id }),
    )
    .await
    .unwrap();

    for head in [
        "quota-lead",
        "quota-lead-fix",
        "root-quota-lead",
        &format!("dyna/{child_id}-topic"),
    ] {
        let res = invoke_gh(
            &state,
            &host,
            &root_id,
            "github_create_pr",
            json!({ "owner": "org", "repo": "repo", "title": "Fix", "head": head }),
        )
        .await;
        assert!(res.ok && res.summary == "Opened PR #42", "{head}: {res:?}");
    }

    let unknown = invoke_gh(
        &state,
        &host,
        &root_id,
        "github_create_pr",
        json!({ "owner": "org", "repo": "repo", "title": "Fix", "head": "unrelated-branch" }),
    )
    .await;
    assert!(
        !unknown.ok && unknown.output.contains("does not match any session branch"),
        "{unknown:?}"
    );
}

#[tokio::test]
async fn non_root_cannot_open_pr_from_sibling_branch() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new();
    let (room_id, root_id, worker_id) = setup_room_with_worker(&state, &host).await;

    let sibling = room_call(
        &state,
        &host,
        "start_session",
        json!({ "room_id": room_id, "name": "sibling", "parent": root_id, "profile": "default" }),
    )
    .await
    .unwrap();
    let sibling_id = sibling["session"]["id"].as_str().unwrap().to_owned();
    bind_checkout(&host, &worker_id, "org/repo", "worker").await;
    bind_checkout(&host, &sibling_id, "org/repo", "sibling").await;
    record_topic_push(&host, &sibling_id, "org/repo", "sibling-fix").await;

    for head in ["sibling", "sibling-fix"] {
        let denied = invoke_gh(
            &state,
            &host,
            &worker_id,
            "github_create_pr",
            json!({ "owner": "org", "repo": "repo", "title": "Fix", "head": head }),
        )
        .await;
        assert!(!denied.ok && denied.output.contains("not allowed"), "{head}: {denied:?}");
    }

    room_call(
        &state,
        &host,
        "close_session",
        json!({ "room_id": room_id, "session_id": sibling_id }),
    )
    .await
    .unwrap();
    let denied_closed = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_create_pr",
        json!({ "owner": "org", "repo": "repo", "title": "Fix", "head": "sibling" }),
    )
    .await;
    assert!(!denied_closed.ok && denied_closed.output.contains("not allowed"), "{denied_closed:?}");
}

#[tokio::test]
async fn reset_preserves_topic_pr_ownership_and_supports_legacy_branch_state() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new();
    let (room_id, _root_id, worker_id) = setup_room_with_worker(&state, &host).await;
    bind_checkout(&host, &worker_id, "org/repo", "worker").await;
    crate::push::record_owned_branch(&host, &room_id, &worker_id, "org/repo", "worker-fix")
        .await
        .unwrap();

    let after_reset = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_create_pr",
        json!({ "owner": "org", "repo": "repo", "title": "Fix", "head": "worker-fix" }),
    )
    .await;
    assert!(after_reset.ok, "{after_reset:?}");

    record_topic_push(&host, &worker_id, "org/repo", "worker-legacy").await;
    let legacy = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_create_pr",
        json!({ "owner": "org", "repo": "repo", "title": "Legacy", "head": "worker-legacy" }),
    )
    .await;
    assert!(legacy.ok, "{legacy:?}");
}
