use super::*;
use crate::push_store::{NS_PUSH_OWNED_BRANCH, room_branch_key};
use crate::tests::push::{SHA_PARENT_3, emit_compute_ready_in};

const REPO: &str = "acme/demo";
const FRESH: &str = "ws-continuation";

async fn closed_worker() -> ChildOpsHarness {
    let h = boot_child_ops_harness().await;
    *h.stubs.remember_commits.lock().unwrap() = true;
    push_worker_branch_then_close(&h).await;
    h
}

fn owner(h: &ChildOpsHarness) -> Value {
    let key = room_branch_key(&h.room_id, REPO, "worker");
    h.stubs.kv.lock().unwrap()[&(NS_PUSH_OWNED_BRANCH.to_owned(), key)]["session_id"].clone()
}

fn start_args() -> Value {
    json!({ "action": "start", "name": "continuation", "profile": "neon", "branch": "worker" })
}

async fn start_continuation(h: &ChildOpsHarness) -> String {
    let res = invoke_tool_on(h, &h.root_id, "session", start_args()).await;
    assert!(res.ok, "{res:?}");
    serde_json::from_str::<StartSessionRes>(&res.output)
        .unwrap()
        .session
        .id
}

fn binding(h: &ChildOpsHarness, sid: &str, repo: &str) -> Option<CheckoutBinding> {
    let key = (NS_PUSH_BINDING.to_owned(), push_binding_key(sid, repo));
    h.stubs
        .kv
        .lock()
        .unwrap()
        .get(&key)
        .cloned()
        .map(|v| serde_json::from_value(v).unwrap())
}

async fn push_edit(h: &ChildOpsHarness, sid: &str) {
    h.transfer.identity.lock().unwrap().workspace_id = FRESH.to_owned();
    for _ in 0..4 {
        let mut export = make_export(
            SHA_TREE_1,
            SHA_TREE_2,
            Some(SHA_HEAD_2),
            &["fix: continuation"],
            vec![file_entry("src/app.rs", "100644", b"follow-up")],
        );
        export.workspace_id = FRESH.to_owned();
        h.transfer.queue_export(export);
    }
    let args = json!({ "repo": REPO, "branch": "worker" });
    let args = snapshot_args(h, sid, args).await;
    let pending = invoke_tool_on(h, sid, "push", args.clone()).await;
    let body: Value = serde_json::from_str(&pending.output).unwrap();
    assert_eq!(body["status"], "requested");
    assert_eq!(h.stubs.github_calls.lock().unwrap().len(), 1);
    allow_op_as_root(h, body["op_id"].as_str().unwrap()).await;
    let pushed = invoke_tool_on(h, sid, "push", args).await;
    assert!(pushed.ok, "{pushed:?}");
    assert_eq!(
        serde_json::from_str::<Value>(&pushed.output).unwrap()["commit_sha"],
        SHA_PARENT_3
    );
    let calls = h.stubs.github_calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["branch"], "worker");
    assert_eq!(calls[1]["create_branch"], false);
    assert_eq!(calls[1]["parent_sha"], SHA_PARENT_2);
    assert_eq!(
        calls[1]["files"][0]["content"],
        STANDARD.encode(b"follow-up")
    );
}

#[tokio::test]
async fn root_hands_off_closed_workers_tip_and_continuation_pushes_through_ops() {
    let h = closed_worker().await;
    assert_eq!(owner(&h), h.child_id);
    let sid = start_continuation(&h).await;
    assert_eq!(owner(&h), sid);
    assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_OWNED_BRANCH), 1);
    assert!(binding(&h, &sid, REPO).is_none());
    emit_compute_ready_in(&h.kernel, &sid, FRESH).await.unwrap();
    let checkout = binding(&h, &sid, REPO).unwrap();
    assert_eq!(checkout.branch, "continuation");
    assert_eq!(checkout.workspace_id, FRESH);
    assert_eq!(
        checkout.state,
        CheckoutBindingState::Ready {
            github_parent_sha: SHA_PARENT_2.to_owned(),
            expected_base_tree_sha: SHA_TREE_1.to_owned(),
            last_head_sha: Some(SHA_HEAD_0.to_owned()),
        }
    );
    let old_prefix = invoke_tool_on(
        &h,
        &sid,
        "push",
        json!({ "repo": REPO, "branch": "worker-extra" }),
    )
    .await;
    assert!(
        !old_prefix.ok && old_prefix.summary.contains("branch_not_allowed"),
        "{old_prefix:?}"
    );
    push_edit(&h, &sid).await;
}

#[tokio::test]
async fn unauthorized_unrecorded_and_foreign_handoffs_do_not_start_a_child() {
    let h = closed_worker().await;
    let sibling = start_named_worker(&h.kernel, &h.room_id, "worker-sibling").await;
    let sessions = count_ns(&h.stubs.kv, store::NS_SESS);
    let denied = invoke_tool_on(&h, &sibling.session.id, "session", start_args()).await;
    assert!(
        !denied.ok && denied.summary.contains("branch_not_allowed"),
        "{denied:?}"
    );
    let mut args = start_args();
    args["branch"] = json!("root-unrecorded");
    let denied = invoke_tool_on(&h, &h.root_id, "session", args).await;
    assert!(
        !denied.ok && denied.summary.contains("branch_not_recorded"),
        "{denied:?}"
    );
    let key = room_branch_key("other:room", REPO, "worker");
    h.stubs
        .kv
        .lock()
        .unwrap()
        .insert((NS_PUSH_OWNED_BRANCH.to_owned(), key), json!({}));
    let denied = invoke_tool_on(&h, &h.root_id, "session", start_args()).await;
    assert!(
        !denied.ok && denied.summary.contains("branch_not_allowed"),
        "{denied:?}"
    );
    assert_eq!(owner(&h), h.child_id);
    assert_eq!(count_ns(&h.stubs.kv, store::NS_SESS), sessions);
}

#[tokio::test]
async fn missing_remote_tip_refused_at_start_and_at_fresh_hydrate() {
    let h = closed_worker().await;
    *h.stubs.remember_commits.lock().unwrap() = false;
    let sessions = count_ns(&h.stubs.kv, store::NS_SESS);
    let refused = invoke_tool_on(&h, &h.root_id, "session", start_args()).await;
    assert!(
        !refused.ok && refused.summary.contains("branch_not_found"),
        "{refused:?}"
    );
    assert_eq!(owner(&h), h.child_id);
    assert_eq!(count_ns(&h.stubs.kv, store::NS_SESS), sessions);
    *h.stubs.remember_commits.lock().unwrap() = true;
    let sid = start_continuation(&h).await;
    *h.stubs.remember_commits.lock().unwrap() = false;
    let err = emit_compute_ready_in(&h.kernel, &sid, FRESH)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("branch_not_found"), "{err}");
    assert!(binding(&h, &sid, REPO).is_none());
}

fn child_state(h: &ChildOpsHarness) -> Value {
    let kv = h.stubs.kv.lock().unwrap();
    let logs = h.stubs.logs.lock().unwrap();
    let rows: Vec<_> = kv
        .iter()
        .filter(|((ns, key), _)| {
            ns == store::NS_TREE
                || ns == store::NS_SESS
                || ns == crate::push_store::NS_PUSH_LAST_BRANCH
                || (ns == store::NS_INDEX && key.starts_with("sess_room:"))
        })
        .collect();
    json!({
        "room_rows": rows,
        "sessions": *h.stubs.sessions.lock().unwrap(),
        "feed": logs.get(&store::feed_stream(&h.room_id)),
    })
}

#[tokio::test]
async fn failed_setup_preserves_the_exact_prior_record_and_discards_child_state() {
    let h = closed_worker().await;
    let key = (
        NS_PUSH_OWNED_BRANCH.to_owned(),
        room_branch_key(&h.room_id, REPO, "worker"),
    );
    let original = json!({ "legacy_field": "preserved" });
    h.stubs
        .kv
        .lock()
        .unwrap()
        .insert(key.clone(), original.clone());
    let before = child_state(&h);
    *h.stubs.fail_put_ns.lock().unwrap() = Some(store::NS_TREE.to_owned());
    let mut args = start_args();
    args["brief"] = json!("do not enqueue me");
    let failed = invoke_tool_on(&h, &h.root_id, "session", args).await;
    assert!(!failed.ok, "{failed:?}");
    assert_eq!(h.stubs.kv.lock().unwrap()[&key], original);
    assert_eq!(child_state(&h), before);
}

#[tokio::test]
async fn owner_selects_registered_repo_in_multi_repo_room() {
    let h = closed_worker().await;
    let other = "acme/other";
    h.kernel
        .call_service(
            SERVICE,
            "register_repo",
            Payload::json(&json!({ "room_id": h.room_id, "repo": other })).unwrap(),
        )
        .await
        .unwrap();
    let refused = invoke_tool_on(&h, &h.root_id, "session", start_args()).await;
    assert!(
        !refused.ok && refused.summary.contains("repo_required"),
        "{refused:?}"
    );
    let mut args = start_args();
    args["repo"] = json!("acme/unregistered");
    let refused = invoke_tool_on(&h, &h.root_id, "session", args.clone()).await;
    assert!(
        !refused.ok && refused.summary.contains("repo_not_authorized"),
        "{refused:?}"
    );
    assert_eq!(owner(&h), h.child_id);
    let sibling = start_named_worker(&h.kernel, &h.room_id, "sibling").await;
    args["parent"] = json!(sibling.session.id);
    args["room_id"] = json!(h.room_id);
    args["repo"] = json!(REPO);
    let res: StartSessionRes = h
        .kernel
        .call_service(
            SERVICE,
            "owner_start_session",
            Payload::json(&args).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(owner(&h), res.session.id);
    emit_compute_ready_in(&h.kernel, &res.session.id, FRESH)
        .await
        .unwrap();
    for (repo, expected) in [(REPO, SHA_PARENT_2), (other, SHA_PARENT_1)] {
        let CheckoutBindingState::Ready {
            github_parent_sha, ..
        } = binding(&h, &res.session.id, repo).unwrap().state
        else {
            panic!("not ready")
        };
        assert_eq!(github_parent_sha, expected);
    }
}

async fn require_start_approval(h: &ChildOpsHarness) {
    h.kernel
        .call_service(
            SERVICE,
            "update_room",
            Payload::json(&json!({
                "room_id": h.room_id, "approval_required": true
            }))
            .unwrap(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn denying_gated_handoff_preserves_the_current_owner() {
    let h = closed_worker().await;
    let sid = start_continuation(&h).await;
    require_start_approval(&h).await;
    let sessions = count_ns(&h.stubs.kv, store::NS_SESS);
    let mut args = start_args();
    args["name"] = json!("next");
    args["repo"] = json!(REPO);
    let pending = invoke_tool_on(&h, &sid, "session", args).await;
    let body: Value = serde_json::from_str(&pending.output).unwrap();
    assert_eq!(body["status"], "requested");
    h.kernel
        .call_service(
            dyna_ops::SERVICE,
            "op_decide",
            Payload::json(&json!({
                "id": body["op_id"], "decision": "deny", "actor_session": h.root_id
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(owner(&h), sid);
    assert_eq!(count_ns(&h.stubs.kv, store::NS_SESS), sessions);
}

async fn published_orphan(h: &ChildOpsHarness) -> String {
    let listed = invoke_tool_on(h, &h.root_id, "session", json!({ "action": "list" })).await;
    let child = serde_json::from_str::<ListSessionsRes>(&listed.output)
        .unwrap()
        .sessions
        .into_iter()
        .find(|s| s.session.name == "continuation")
        .unwrap()
        .session;
    assert_eq!(child.state, SessionState::Open);
    let hint_key = (
        crate::push_store::NS_PUSH_LAST_BRANCH.to_owned(),
        push_binding_key(&child.id, REPO),
    );
    assert_eq!(h.stubs.kv.lock().unwrap()[&hint_key]["branch"], "worker");
    let logs = h.stubs.logs.lock().unwrap();
    assert!(
        logs[&store::feed_stream(&h.room_id)]
            .iter()
            .any(
                |entry| entry.data["post"]["text"] == "continue the worker change"
                    && entry.data["deliveries"][0]["to"] == json!(Principal::session(&child.id))
            )
    );
    child.id
}

#[tokio::test]
async fn failed_final_transfer_leaves_the_old_owner_and_a_closable_briefed_child() {
    let h = closed_worker().await;
    let mut args = start_args();
    args["brief"] = json!("continue the worker change");
    *h.stubs.fail_put_ns.lock().unwrap() = Some(NS_PUSH_OWNED_BRANCH.to_owned());
    let failed = invoke_tool_on(&h, &h.root_id, "session", args).await;
    assert!(
        !failed.ok && failed.output.contains("did not transfer"),
        "{failed:?}"
    );
    assert_eq!(owner(&h), h.child_id);
    let orphan = published_orphan(&h).await;
    emit_compute_ready_in(&h.kernel, &orphan, FRESH)
        .await
        .unwrap();
    let refused = invoke_tool_on(
        &h,
        &orphan,
        "push",
        json!({ "repo": REPO, "branch": "worker" }),
    )
    .await;
    assert!(
        !refused.ok && refused.summary.contains("branch_not_allowed"),
        "{refused:?}"
    );
    *h.stubs.fail_put_ns.lock().unwrap() = None;
    let close = invoke_tool_on(
        &h,
        &h.root_id,
        "session",
        json!({ "action": "close", "session": orphan }),
    )
    .await;
    assert!(close.ok, "{close:?}");
    let next = start_continuation(&h).await;
    assert_ne!(next, orphan);
    assert_eq!(owner(&h), next);
}

#[tokio::test]
async fn delegated_handoff_requires_then_executes_the_explicit_repo() {
    let h = closed_worker().await;
    let sid = start_continuation(&h).await;
    require_start_approval(&h).await;
    let mut args = start_args();
    args["name"] = json!("next");
    let ops_before = list_ops(&h).await.operations.len();
    for caller in [&h.root_id, &sid] {
        let refused = invoke_tool_on(&h, caller, "session", args.clone()).await;
        assert!(
            !refused.ok && refused.summary.contains("repo_required"),
            "{refused:?}"
        );
    }
    assert_eq!(list_ops(&h).await.operations.len(), ops_before);
    assert_eq!(owner(&h), sid);
    args["repo"] = json!(REPO);
    let pending = invoke_tool_on(&h, &sid, "session", args.clone()).await;
    let body: Value = serde_json::from_str(&pending.output).unwrap();
    assert_eq!(body["status"], "requested");
    allow_op_as_root(&h, body["op_id"].as_str().unwrap()).await;
    h.kernel
        .call_service(
            SERVICE,
            "register_repo",
            Payload::json(&json!({
                "room_id": h.room_id, "repo": "acme/second"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let started = invoke_tool_on(&h, &sid, "session", args).await;
    assert!(started.ok, "{started:?}");
    let child = serde_json::from_str::<StartSessionRes>(&started.output)
        .unwrap()
        .session;
    assert_eq!(owner(&h), child.id);
}
