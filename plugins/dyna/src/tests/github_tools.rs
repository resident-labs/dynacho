use std::sync::Mutex;

use dyna_room::types::Principal;
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};

use crate::api::{self, CallMeta, RoomsState};
use crate::github_tools::{
    OP_COMMENT_ISSUE, OP_CREATE_ISSUE, OP_CREATE_PR, OP_MERGE_PR, filter_tool_defs,
};
use crate::host::{Host, HostError, HostFuture, decode};
use crate::hydrate::{CheckoutBinding, CheckoutBindingState, NS_PUSH_BINDING, push_binding_key};
use crate::manifest::{ID, SERVICE, TOPIC_APPROVAL_CHECK, TOPIC_GITHUB_CREATED};
use crate::ops::ExecuteApprovedReq;
use crate::push_store::{BranchPushState, NS_PUSH_BRANCH, push_branch_key};
use crate::store;

use super::FakeHost;

#[derive(Clone, Copy)]
enum ApprovalMode {
    Pending,
    AutoApprove,
}

struct GithubToolTestHost {
    inner: FakeHost,
    mode: Mutex<ApprovalMode>,
    github_calls: Mutex<Vec<(String, Value)>>,
    approval_payloads: Mutex<Vec<Value>>,
    fail_created_emit: Mutex<bool>,
}

impl GithubToolTestHost {
    fn new(mode: ApprovalMode) -> Self {
        Self {
            inner: FakeHost::default(),
            mode: Mutex::new(mode),
            github_calls: Mutex::new(Vec::new()),
            approval_payloads: Mutex::new(Vec::new()),
            fail_created_emit: Mutex::new(false),
        }
    }

    fn set_mode(&self, mode: ApprovalMode) {
        *self.mode.lock().unwrap() = mode;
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
        Box::pin(async move {
            if topic != TOPIC_APPROVAL_CHECK {
                return self.inner.emit_intercept(topic, data).await;
            }
            self.approval_payloads.lock().unwrap().push(data.clone());
            let mode = *self.mode.lock().unwrap();
            match mode {
                ApprovalMode::Pending => Ok(json!({
                    "operation": { "id": "op_gh_1", "state": "pending" }
                })),
                ApprovalMode::AutoApprove => {
                    let req = ExecuteApprovedReq {
                        op_id: "op_gh_auto".to_owned(),
                        kind: data["kind"].as_str().unwrap_or_default().to_owned(),
                        room_id: data["room_id"].as_str().unwrap_or_default().to_owned(),
                        actor: decode(data["actor"].clone())?,
                        args: data["args"].clone(),
                        requested_by: data["plugin_id"].as_str().unwrap_or_default().to_owned(),
                    };
                    match crate::github_tools::execute_approved(self, req).await {
                        Ok(output) => Ok(json!({
                            "operation": {
                                "id": "op_gh_auto",
                                "state": "done",
                                "result": { "ok": true, "output": output }
                            }
                        })),
                        Err(err) => Ok(json!({
                            "operation": {
                                "id": "op_gh_auto",
                                "state": "failed",
                                "result": { "ok": false, "cause": err.code, "summary": err.message }
                            }
                        })),
                    }
                }
            }
        })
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

#[test]
fn filter_tool_defs_keeps_only_ten_allowed_tools_with_gating_notes() {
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
    let create_pr = filtered.iter().find(|d| d.name == "github_create_pr").unwrap();
    assert!(create_pr.description.contains("requires approval via op"));
    let merge_pr = filtered.iter().find(|d| d.name == "github_merge_pr").unwrap();
    assert!(merge_pr.description.contains("root-only via op"));
    let read_pr = filtered.iter().find(|d| d.name == "github_read_pr").unwrap();
    assert!(read_pr.description.contains("no approval required"));
}

#[tokio::test]
async fn reads_are_free_for_room_repos_and_refused_outside_room() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new(ApprovalMode::Pending);
    let (_room_id, _root_id, worker_id) = setup_room_with_worker(&state, &host).await;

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
    let host = GithubToolTestHost::new(ApprovalMode::Pending);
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
async fn create_pr_gates_on_op_tolerates_watch_emit_error_and_rechecks_repo() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new(ApprovalMode::Pending);
    let (room_id, _root_id, worker_id) = setup_room_with_worker(&state, &host).await;
    bind_checkout(&host, &worker_id, "org/repo", "worker").await;
    record_topic_push(&host, &worker_id, "org/repo", "worker-topic").await;

    let pending = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_create_pr",
        json!({ "owner": "org", "repo": "repo", "title": "Fix bug", "head": "worker-topic" }),
    )
    .await;
    assert!(pending.ok, "{pending:?}");
    let body: Value = serde_json::from_str(&pending.output).unwrap();
    assert_eq!((body["status"].as_str(), body["op_id"].as_str()), (Some("pending_approval"), Some("op_gh_1")));

    host.set_mode(ApprovalMode::AutoApprove);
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

    room_call(&state, &host, "unregister_repo", json!({ "room_id": room_id, "repo": "org/repo" }))
        .await
        .unwrap();
    let revoked = crate::github_tools::execute_approved(
        &host,
        ExecuteApprovedReq {
            op_id: "op_revoked".to_owned(),
            kind: OP_CREATE_PR.to_owned(),
            room_id,
            actor: Principal::session(&worker_id),
            args: json!({ "owner": "org", "repo": "repo", "title": "Fix", "head": "worker-topic" }),
            requested_by: ID.to_owned(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(revoked.code, "repo_not_authorized");
}

#[tokio::test]
async fn merge_pr_is_root_only_at_submission_and_execution() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new(ApprovalMode::AutoApprove);
    let (room_id, root_id, worker_id) = setup_room_with_worker(&state, &host).await;

    let non_root = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_merge_pr",
        json!({ "owner": "org", "repo": "repo", "number": 42 }),
    )
    .await;
    assert!(!non_root.ok && non_root.output.contains("only the room's root"));

    let exec_non_root = crate::github_tools::execute_approved(
        &host,
        ExecuteApprovedReq {
            op_id: "op_merge_worker".to_owned(),
            kind: OP_MERGE_PR.to_owned(),
            room_id,
            actor: Principal::session(&worker_id),
            args: json!({ "owner": "org", "repo": "repo", "number": 42 }),
            requested_by: ID.to_owned(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(exec_non_root.code, "forbidden");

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
async fn execute_approved_rejects_bad_caller_and_unknown_kind_and_emits_issue_created() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new(ApprovalMode::AutoApprove);
    let (room_id, root_id, _worker_id) = setup_room_with_worker(&state, &host).await;

    let bad_caller = crate::github_tools::execute_approved(
        &host,
        ExecuteApprovedReq {
            op_id: "op_bad".to_owned(),
            kind: OP_COMMENT_ISSUE.to_owned(),
            room_id: room_id.clone(),
            actor: Principal::session(&root_id),
            args: json!({ "owner": "org", "repo": "repo", "number": 7, "body": "hi" }),
            requested_by: "other.plugin".to_owned(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(bad_caller.code, "forbidden");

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

    let unknown_kind = crate::github_tools::execute_approved(
        &host,
        ExecuteApprovedReq {
            op_id: "op_unk".to_owned(),
            kind: "github.put_file".to_owned(),
            room_id,
            actor: Principal::session(&root_id),
            args: json!({}),
            requested_by: ID.to_owned(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(unknown_kind.code, "unknown_op_kind");
    let _ = OP_CREATE_ISSUE;
}

#[tokio::test]
async fn approval_cards_include_full_multiline_bodies_and_long_comments() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new(ApprovalMode::Pending);
    let (_room_id, _root_id, worker_id) = setup_room_with_worker(&state, &host).await;
    bind_checkout(&host, &worker_id, "org/repo", "worker").await;

    let pr_body = "Line 1: summary\n\nLine 2: details\nLine 3: tested";
    let pr_res = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_create_pr",
        json!({ "owner": "org", "repo": "repo", "title": "PR", "head": "worker", "body": pr_body }),
    )
    .await;
    assert!(pr_res.ok);

    let issue_body = "Problem:\nfirst line\nsecond line";
    let issue_res = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_create_issue",
        json!({ "owner": "org", "repo": "repo", "title": "Issue", "body": issue_body }),
    )
    .await;
    assert!(issue_res.ok);

    let long_comment = format!("{} TAIL_AFTER_160_CHARS", "a".repeat(200));
    let comment_res = invoke_gh(
        &state,
        &host,
        &worker_id,
        "github_comment_issue",
        json!({ "owner": "org", "repo": "repo", "number": 7, "body": long_comment }),
    )
    .await;
    assert!(comment_res.ok);

    let payloads = host.approval_payloads.lock().unwrap().clone();
    assert_eq!(payloads.len(), 3);
    assert_eq!(payloads[0]["card"]["details"]["body"], pr_body);
    assert_eq!(payloads[1]["card"]["details"]["body"], issue_body);
    assert_eq!(payloads[2]["card"]["details"]["body"], long_comment);
}

#[tokio::test]
async fn root_can_open_pr_from_closed_child_branch_and_is_refused_for_unknown_branch() {
    let state = RoomsState::new(Default::default());
    let host = GithubToolTestHost::new(ApprovalMode::AutoApprove);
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
    let host = GithubToolTestHost::new(ApprovalMode::AutoApprove);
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
