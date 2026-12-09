use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dyna_ops::{DynaOpsNativePlugin, OpListRes};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{Kernel, Payload, PluginInstance};
use nacho_tools_core::ToolsCoreNativePlugin;

use super::push::{
    FakeKernelHydrate, FakePushTransfer, KernelStubServices, SHA_HEAD_0, SHA_HEAD_1, SHA_HEAD_2,
    SHA_PARENT_1, SHA_PARENT_2, SHA_TREE_0, SHA_TREE_1, SHA_TREE_2, emit_compute_ready, file_entry,
    invoke_push, make_export, setup_bound_room, state_and_host,
};
use super::*;
use crate::attachments::ComputeExportTransfer;
use crate::hydrate::{
    CheckoutBinding, CheckoutBindingState, ComputeHydrateTransfer, NS_PUSH_BINDING, push_binding_key,
};
use crate::push::NS_PUSH_INFLIGHT;

pub(super) fn count_ns(kv: &Mutex<BTreeMap<(String, String), Value>>, ns: &str) -> usize {
    kv.lock().unwrap().keys().filter(|(n, _)| n == ns).count()
}

#[tokio::test]
async fn push_tool_fails_closed_while_inflight_and_startup_reconciles_without_commit() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: ambiguous"],
        vec![file_entry("a.txt", "100644", b"data")],
    ));
    host.queue_commit_err("http_timeout", "connection reset after PATCH");

    let first = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!first.ok && first.summary.contains("published_unreconciled"));
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 1);
    assert_eq!(host.github_calls.lock().unwrap().len(), 1);

    let blocked = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!blocked.ok && blocked.summary.contains("published_unreconciled"));
    assert_eq!(host.read_branch_calls.lock().unwrap().len(), 1);
    assert_eq!(host.github_calls.lock().unwrap().len(), 1);

    host.queue_read_branch_ok(json!({
        "exists": true,
        "branch": "main",
        "commit_sha": SHA_PARENT_2,
        "tree_sha": SHA_TREE_1,
        "parents": [SHA_PARENT_1],
    }));
    crate::wake::reconcile_startup(&state, &host).await.unwrap();
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 0);
    assert_eq!(host.github_calls.lock().unwrap().len(), 1);
    assert_eq!(transfer.mark_calls.lock().unwrap().len(), 1);
    let branch_key = crate::push::push_branch_key(&sid, "acme/demo", "main");
    let branch_state: crate::push::BranchPushState =
        crate::store::get_kv(&host, crate::push::NS_PUSH_BRANCH, &branch_key)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        branch_state,
        crate::push::BranchPushState {
            commit_sha: SHA_PARENT_2.to_owned(),
            tree_sha: SHA_TREE_1.to_owned(),
            last_head_sha: Some(SHA_HEAD_1.to_owned()),
        }
    );
    let key = push_binding_key(&sid, "acme/demo");
    let binding: CheckoutBinding = crate::store::get_kv(&host, NS_PUSH_BINDING, &key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        binding.state,
        CheckoutBindingState::Ready {
            github_parent_sha: SHA_PARENT_1.to_owned(),
            expected_base_tree_sha: SHA_TREE_0.to_owned(),
            last_head_sha: Some(SHA_HEAD_0.to_owned()),
        }
    );
}

#[tokio::test]
async fn verified_receipt_survives_binding_save_failure_and_settles_on_host_startup() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: receipt"],
        vec![file_entry("a.txt", "100644", b"ok")],
    ));
    host.queue_commit_ok(SHA_PARENT_2, SHA_TREE_1, SHA_PARENT_1);
    *host.inner.fail_put.lock().unwrap() = Some(crate::push::NS_PUSH_BRANCH.to_owned());

    let failed = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!failed.ok && failed.summary.contains("published_unreconciled"));
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 1);
    assert_eq!(host.github_calls.lock().unwrap().len(), 1);

    let restarted_state = Arc::new(
        RoomsState::new(RoomsConfig::default())
            .with_compute_export(Some(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>)),
    );
    crate::wake::reconcile_startup(&restarted_state, &host).await.unwrap();
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 0);
    assert_eq!(host.github_calls.lock().unwrap().len(), 1);
    assert_eq!(host.read_branch_calls.lock().unwrap().len(), 1);
    assert_eq!(transfer.mark_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn github_unconfigured_and_inflight_persist_failure_clean_up_without_blocking_retry() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

    transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_1, None, &[], vec![file_entry("a.txt", "100644", b"x")]));
    *host.inner.fail_put.lock().unwrap() = Some(NS_PUSH_INFLIGHT.to_owned());
    let persist_err = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!persist_err.ok && persist_err.summary.contains("put_failed"));
    assert!(host.github_calls.lock().unwrap().is_empty());

    transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_1, None, &[], vec![file_entry("a.txt", "100644", b"x")]));
    host.queue_commit_err("pre_publish_failed", "github_unconfigured: token missing");
    let unconf = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!unconf.ok && unconf.summary.contains("pre_publish_failed"));
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 0);

    transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_1, Some(SHA_HEAD_1), &[], vec![file_entry("a.txt", "100644", b"x")]));
    host.queue_commit_ok(SHA_PARENT_2, SHA_TREE_1, SHA_PARENT_1);
    let ok = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(ok.ok, "{} {}", ok.summary, ok.output);
}

#[tokio::test]
async fn hydrating_binding_fails_closed_with_checkout_not_ready() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    let key = push_binding_key(&sid, "acme/demo");
    let hydrating = CheckoutBinding {
        session_id: sid.clone(),
        workspace_id: "ws-1".to_owned(),
        repo_subpath: "acme/demo".to_owned(),
        repo: "acme/demo".to_owned(),
        branch: "main".to_owned(),
        state: CheckoutBindingState::Hydrating {
            planned_commit: SHA_PARENT_1.to_owned(),
            planned_tree: SHA_TREE_0.to_owned(),
        },
    };
    crate::store::put_kv(&host, NS_PUSH_BINDING, &key, &hydrating)
        .await
        .unwrap();
    let not_ready = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!not_ready.ok && not_ready.summary.contains("checkout_not_ready"));
    assert!(transfer.export_calls.lock().unwrap().is_empty());
}

struct ChildOpsHarness {
    kernel: Kernel,
    stubs: Arc<KernelStubServices>,
    transfer: Arc<FakePushTransfer>,
    hydrate: Arc<FakeKernelHydrate>,
    room_id: String,
    root_id: String,
    child_id: String,
}

fn stock_github_defs() -> Vec<ToolDef> {
    [
        "github_whoami",
        "github_get_file",
        "github_list_prs",
        "github_read_pr",
        "github_list_issues",
        "github_read_issue",
        "github_create_pr",
        "github_create_issue",
        "github_comment_issue",
        "github_merge_pr",
    ]
    .into_iter()
    .map(|name| ToolDef {
        name: name.to_owned(),
        description: format!("Stock {name}."),
        parameters: json!({"type": "object"}),
    })
    .collect()
}

async fn boot_child_ops_harness() -> ChildOpsHarness {
    let kernel = Kernel::new();
    let stubs = Arc::new(KernelStubServices::default());
    let transfer = Arc::new(FakePushTransfer::default());
    let hydrate = Arc::new(FakeKernelHydrate::default());
    let rooms = Arc::new(
        crate::DynaRoomsNativePlugin::new()
            .with_compute_export(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>)
            .with_compute_hydrate(Arc::clone(&hydrate) as Arc<dyn ComputeHydrateTransfer>)
            .with_github_tool_defs(stock_github_defs()),
    );
    for plugin in [
        Arc::clone(&stubs) as Arc<dyn PluginInstance>,
        Arc::new(ToolsCoreNativePlugin::new()),
        Arc::clone(&rooms) as Arc<dyn PluginInstance>,
        Arc::new(DynaOpsNativePlugin::new()),
    ] {
        kernel.register_plugin(plugin, Payload::empty()).await.unwrap();
    }
    let (room_id, root_id, child_id) = setup_room_and_child(&kernel).await;
    ChildOpsHarness {
        kernel,
        stubs,
        transfer,
        hydrate,
        room_id,
        root_id,
        child_id,
    }
}

async fn setup_room_and_child(kernel: &Kernel) -> (String, String, String) {
    let created: CreateRoomRes = kernel
        .call_service(
            SERVICE,
            "create_room",
            Payload::json(&json!({ "name": "dev", "root_profile": "neon" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    kernel
        .call_service(
            SERVICE,
            "register_repo",
            Payload::json(&json!({ "room_id": created.room.id, "repo": "acme/demo" })).unwrap(),
        )
        .await
        .unwrap();
    emit_compute_ready(kernel, &created.root_session.id).await;
    let child: StartSessionRes = kernel
        .call_service(
            SERVICE,
            "owner_start_session",
            Payload::json(&json!({
                "room_id": created.room.id,
                "name": "worker",
                "profile": "neon",
                "goal": "work",
                "done_when": "done",
                "brief": "brief"
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    emit_compute_ready(kernel, &child.session.id).await;
    (created.room.id, created.root_session.id, child.session.id)
}

async fn invoke_tool_on(
    h: &ChildOpsHarness,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> InvokeToolRes {
    h.kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: session_id.to_owned(),
                tool_name: tool_name.to_owned(),
                arguments,
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn list_ops(h: &ChildOpsHarness) -> OpListRes {
    h.kernel
        .call_service(
            dyna_ops::SERVICE,
            "op_list",
            Payload::json(&json!({ "room_id": h.room_id, "all": true })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn allow_op_as_root(h: &ChildOpsHarness, op_id: &str) {
    h.kernel
        .call_service(
            dyna_ops::SERVICE,
            "op_decide",
            Payload::json(&json!({
                "id": op_id,
                "decision": "allow",
                "actor_session": h.root_id
            }))
            .unwrap(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn real_ops_child_push_requested_approved_retry_succeeds() {
    let h = boot_child_ops_harness().await;
    for _ in 0..4 {
        h.transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            Some(SHA_HEAD_1),
            &["feat: child"],
            vec![file_entry("src/app.rs", "100644", b"approved-child-bytes")],
        ));
    }
    let args = json!({ "repo": "acme/demo", "branch": "worker" });
    let first = invoke_tool_on(&h, &h.child_id, dyna_room::tools::PUSH_TOOL, args.clone()).await;
    assert!(first.ok, "{} {}", first.summary, first.output);
    let body: Value = serde_json::from_str(&first.output).unwrap();
    assert_eq!(body["status"], "requested");
    let op_id = body["op_id"].as_str().unwrap().to_owned();
    assert!(h.stubs.github_calls.lock().unwrap().is_empty());

    let dup = invoke_tool_on(&h, &h.child_id, dyna_room::tools::PUSH_TOOL, args.clone()).await;
    let dup_body: Value = serde_json::from_str(&dup.output).unwrap();
    assert_eq!(dup_body["op_id"], op_id);
    assert_eq!(list_ops(&h).await.operations.len(), 1);

    allow_op_as_root(&h, &op_id).await;
    assert!(h.stubs.github_calls.lock().unwrap().is_empty());

    let retried = invoke_tool_on(&h, &h.child_id, dyna_room::tools::PUSH_TOOL, args).await;
    assert!(retried.ok, "{} {}", retried.summary, retried.output);
    let pushed: Value = serde_json::from_str(&retried.output).unwrap();
    assert_eq!(pushed["status"], "pushed");
    assert_eq!(pushed["commit_sha"], SHA_PARENT_2);
    assert_eq!(h.stubs.github_calls.lock().unwrap().len(), 1);
    assert_eq!(
        h.stubs.github_calls.lock().unwrap()[0]["files"][0]["content"],
        STANDARD.encode(b"approved-child-bytes")
    );
    assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_INFLIGHT), 0);
}

#[tokio::test]
async fn real_ops_child_push_workspace_edit_after_approval_opens_new_request() {
    let h = boot_child_ops_harness().await;
    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: v1"],
        vec![file_entry("a.txt", "100644", b"v1")],
    ));
    let args = json!({ "repo": "acme/demo", "branch": "worker" });
    let first = invoke_tool_on(&h, &h.child_id, dyna_room::tools::PUSH_TOOL, args.clone()).await;
    let first_op = serde_json::from_str::<Value>(&first.output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();
    allow_op_as_root(&h, &first_op).await;

    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_2,
        Some(SHA_HEAD_2),
        &["feat: v2"],
        vec![file_entry("a.txt", "100644", b"v2")],
    ));
    let after_edit = invoke_tool_on(&h, &h.child_id, dyna_room::tools::PUSH_TOOL, args).await;
    assert!(after_edit.ok, "{} {}", after_edit.summary, after_edit.output);
    let second_body: Value = serde_json::from_str(&after_edit.output).unwrap();
    assert_eq!(second_body["status"], "requested");
    assert_ne!(second_body["op_id"], first_op);
    assert!(h.stubs.github_calls.lock().unwrap().is_empty());
    assert_eq!(list_ops(&h).await.operations.len(), 2);
}

#[tokio::test]
async fn real_ops_child_push_changed_subject_or_create_branch_opens_new_request() {
    let h = boot_child_ops_harness().await;
    let args = json!({ "repo": "acme/demo", "branch": "worker" });

    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: original subject"],
        vec![file_entry("a.txt", "100644", b"same")],
    ));
    let first = invoke_tool_on(&h, &h.child_id, dyna_room::tools::PUSH_TOOL, args.clone()).await;
    let op1 = serde_json::from_str::<Value>(&first.output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();
    allow_op_as_root(&h, &op1).await;

    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: amended subject"],
        vec![file_entry("a.txt", "100644", b"same")],
    ));
    let amended = invoke_tool_on(&h, &h.child_id, dyna_room::tools::PUSH_TOOL, args.clone()).await;
    let amended_body: Value = serde_json::from_str(&amended.output).unwrap();
    assert_eq!(amended_body["status"], "requested");
    let op2 = amended_body["op_id"].as_str().unwrap().to_owned();
    assert_ne!(op2, op1);
    allow_op_as_root(&h, &op2).await;

    h.stubs.read_branch_replies.lock().unwrap().push_back(json!({
        "exists": true,
        "branch": "worker",
        "commit_sha": SHA_PARENT_1,
        "tree_sha": SHA_TREE_0,
        "parents": [],
    }));
    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: amended subject"],
        vec![file_entry("a.txt", "100644", b"same")],
    ));
    let flipped = invoke_tool_on(&h, &h.child_id, dyna_room::tools::PUSH_TOOL, args).await;
    let flipped_body: Value = serde_json::from_str(&flipped.output).unwrap();
    assert_eq!(flipped_body["status"], "requested");
    assert_ne!(flipped_body["op_id"], op2);
    assert!(h.stubs.github_calls.lock().unwrap().is_empty());
    assert_eq!(list_ops(&h).await.operations.len(), 3);
}

#[tokio::test]
async fn real_ops_child_push_empty_delta_passes_with_no_op() {
    let h = boot_child_ops_harness().await;
    for _ in 0..2 {
        h.transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_0,
            Some(SHA_HEAD_0),
            &[],
            Vec::new(),
        ));
    }
    let res = invoke_tool_on(
        &h,
        &h.child_id,
        dyna_room::tools::PUSH_TOOL,
        json!({ "repo": "acme/demo", "branch": "worker" }),
    )
    .await;
    assert!(res.ok, "{} {}", res.summary, res.output);
    let body: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(body["status"], "nothing_to_push");
    assert!(list_ops(&h).await.operations.is_empty());
    assert!(h.stubs.github_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn real_ops_root_runs_push_and_github_writes_directly_with_no_op() {
    let h = boot_child_ops_harness().await;
    for _ in 0..2 {
        h.transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            Some(SHA_HEAD_1),
            &["feat: root"],
            vec![file_entry("r.txt", "100644", b"root")],
        ));
    }
    let push_res = invoke_tool_on(
        &h,
        &h.root_id,
        dyna_room::tools::PUSH_TOOL,
        json!({ "repo": "acme/demo", "branch": "root" }),
    )
    .await;
    assert!(push_res.ok && push_res.output.contains("\"pushed\""), "{push_res:?}");

    let pr_res = invoke_tool_on(
        &h,
        &h.root_id,
        "github_create_pr",
        json!({ "owner": "acme", "repo": "demo", "title": "Root PR", "head": "root" }),
    )
    .await;
    assert!(pr_res.ok && pr_res.summary == "Opened PR #42", "{pr_res:?}");

    let comment_res = invoke_tool_on(
        &h,
        &h.root_id,
        "github_comment_issue",
        json!({ "owner": "acme", "repo": "demo", "number": 42, "body": "lgtm" }),
    )
    .await;
    assert!(comment_res.ok && comment_res.summary == "Posted GitHub comment", "{comment_res:?}");

    let merge_res = invoke_tool_on(
        &h,
        &h.root_id,
        "github_merge_pr",
        json!({ "owner": "acme", "repo": "demo", "number": 42 }),
    )
    .await;
    assert!(merge_res.ok && merge_res.summary == "Merged pull request", "{merge_res:?}");
    assert!(list_ops(&h).await.operations.is_empty());
}

#[tokio::test]
async fn real_ops_child_github_writes_requested_approved_retry_and_merge_refused() {
    let h = boot_child_ops_harness().await;

    let pr_args = json!({ "owner": "acme", "repo": "demo", "title": "Child PR", "head": "worker" });
    let pr_req = invoke_tool_on(&h, &h.child_id, "github_create_pr", pr_args.clone()).await;
    assert!(pr_req.ok, "{pr_req:?}");
    let pr_body: Value = serde_json::from_str(&pr_req.output).unwrap();
    assert_eq!(pr_body["status"], "requested");
    let pr_op = pr_body["op_id"].as_str().unwrap().to_owned();
    allow_op_as_root(&h, &pr_op).await;
    let pr_done = invoke_tool_on(&h, &h.child_id, "github_create_pr", pr_args).await;
    assert!(pr_done.ok && pr_done.summary == "Opened PR #42", "{pr_done:?}");

    let comment_args = json!({ "owner": "acme", "repo": "demo", "number": 42, "body": "done" });
    let c_req = invoke_tool_on(&h, &h.child_id, "github_comment_issue", comment_args.clone()).await;
    assert!(c_req.ok, "{c_req:?}");
    let c_op = serde_json::from_str::<Value>(&c_req.output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();
    allow_op_as_root(&h, &c_op).await;
    let c_done = invoke_tool_on(&h, &h.child_id, "github_comment_issue", comment_args).await;
    assert!(c_done.ok && c_done.summary == "Posted GitHub comment", "{c_done:?}");

    let ops_before_merge = list_ops(&h).await.operations.len();
    let merge_refused = invoke_tool_on(
        &h,
        &h.child_id,
        "github_merge_pr",
        json!({ "owner": "acme", "repo": "demo", "number": 42 }),
    )
    .await;
    assert!(!merge_refused.ok && merge_refused.summary.contains("forbidden"), "{merge_refused:?}");
    assert_eq!(list_ops(&h).await.operations.len(), ops_before_merge);
}

async fn push_worker_branch_then_close(h: &ChildOpsHarness) {
    for _ in 0..4 {
        h.transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            Some(SHA_HEAD_1),
            &["feat: child"],
            vec![file_entry("src/app.rs", "100644", b"child")],
        ));
    }
    let args = json!({ "repo": "acme/demo", "branch": "worker" });
    let first = invoke_tool_on(h, &h.child_id, dyna_room::tools::PUSH_TOOL, args.clone()).await;
    let op_id = serde_json::from_str::<Value>(&first.output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();
    allow_op_as_root(h, &op_id).await;
    let pushed = invoke_tool_on(h, &h.child_id, dyna_room::tools::PUSH_TOOL, args).await;
    assert!(pushed.output.contains("\"pushed\""), "{pushed:?}");
    h.kernel
        .call_service(
            SERVICE,
            "owner_close_session",
            Payload::json(&json!({ "room_id": h.room_id, "session_id": h.child_id })).unwrap(),
        )
        .await
        .unwrap();
    h.transfer.export_replies.lock().unwrap().clear();
}

fn queue_worker_tip(h: &ChildOpsHarness) {
    h.stubs.read_branch_replies.lock().unwrap().push_back(json!({
        "exists": true,
        "branch": "worker",
        "commit_sha": SHA_PARENT_2,
        "tree_sha": SHA_TREE_1,
        "parents": [SHA_PARENT_1],
    }));
}

#[tokio::test]
async fn real_ops_root_pushes_recorded_branch_of_closed_worker() {
    let h = boot_child_ops_harness().await;
    push_worker_branch_then_close(&h).await;
    let calls_before = h.stubs.github_calls.lock().unwrap().len();
    for _ in 0..2 {
        h.transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_2,
            Some(SHA_HEAD_2),
            &["fix: root follow-up"],
            vec![file_entry("src/fix.rs", "100644", b"root-fix")],
        ));
    }
    let res = invoke_tool_on(
        &h,
        &h.root_id,
        dyna_room::tools::PUSH_TOOL,
        json!({ "repo": "acme/demo", "branch": "worker" }),
    )
    .await;
    assert!(res.ok && res.output.contains("\"pushed\""), "{res:?}");
    {
        let calls = h.stubs.github_calls.lock().unwrap();
        assert_eq!(calls.len(), calls_before + 1);
        assert_eq!(calls[calls_before]["branch"], "worker");
        assert_eq!(calls[calls_before]["parent_sha"], SHA_PARENT_1);
    }
    assert_eq!(list_ops(&h).await.operations.len(), 1);
}

#[tokio::test]
async fn real_ops_root_cannot_push_unrecorded_branch_and_tip_mismatch_is_refused() {
    let h = boot_child_ops_harness().await;
    push_worker_branch_then_close(&h).await;
    let calls_before = h.stubs.github_calls.lock().unwrap().len();
    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["fix: nope"],
        vec![file_entry("x.rs", "100644", b"x")],
    ));
    let unrecorded = invoke_tool_on(
        &h,
        &h.root_id,
        dyna_room::tools::PUSH_TOOL,
        json!({ "repo": "acme/demo", "branch": "someone-else" }),
    )
    .await;
    assert!(!unrecorded.ok && unrecorded.summary.contains("branch_not_allowed"), "{unrecorded:?}");

    queue_worker_tip(&h);
    let stale_base = invoke_tool_on(
        &h,
        &h.root_id,
        dyna_room::tools::PUSH_TOOL,
        json!({ "repo": "acme/demo", "branch": "worker" }),
    )
    .await;
    assert!(!stale_base.ok && stale_base.summary.contains("push_conflict"), "{stale_base:?}");
    assert_eq!(h.stubs.github_calls.lock().unwrap().len(), calls_before);
}

#[tokio::test]
async fn real_ops_sibling_cannot_push_recorded_branch_of_closed_worker() {
    let h = boot_child_ops_harness().await;
    push_worker_branch_then_close(&h).await;
    let kernel = &h.kernel;
    let sibling: StartSessionRes = kernel
        .call_service(
            SERVICE,
            "owner_start_session",
            Payload::json(&json!({
                "room_id": h.room_id,
                "name": "worker-sibling",
                "profile": "neon",
                "goal": "work",
                "done_when": "done",
                "brief": "brief"
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    emit_compute_ready(kernel, &sibling.session.id).await;
    let calls_before = h.stubs.github_calls.lock().unwrap().len();
    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_2,
        Some(SHA_HEAD_2),
        &["fix: sibling"],
        vec![file_entry("s.rs", "100644", b"s")],
    ));
    let res = invoke_tool_on(
        &h,
        &sibling.session.id,
        dyna_room::tools::PUSH_TOOL,
        json!({ "repo": "acme/demo", "branch": "worker" }),
    )
    .await;
    assert!(!res.ok && res.summary.contains("branch_not_allowed"), "{res:?}");
    assert!(list_ops(&h).await.operations.iter().all(|op| !op.summary.contains("worker-sibling")));
    assert_eq!(h.stubs.github_calls.lock().unwrap().len(), calls_before);
}

async fn start_named_worker(kernel: &Kernel, room_id: &str, name: &str) -> StartSessionRes {
    kernel
        .call_service(
            SERVICE,
            "owner_start_session",
            Payload::json(&json!({
                "room_id": room_id,
                "name": name,
                "profile": "neon",
                "goal": "work",
                "done_when": "done",
                "brief": "brief"
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn real_ops_branch_recorded_in_another_room_is_refused() {
    let h = boot_child_ops_harness().await;
    push_worker_branch_then_close(&h).await;
    let other: CreateRoomRes = h
        .kernel
        .call_service(
            SERVICE,
            "create_room",
            Payload::json(&json!({ "name": "other", "root_profile": "neon" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    h.kernel
        .call_service(
            SERVICE,
            "register_repo",
            Payload::json(&json!({ "room_id": other.room.id, "repo": "acme/demo" })).unwrap(),
        )
        .await
        .unwrap();
    emit_compute_ready(&h.kernel, &other.root_session.id).await;
    let intruder = start_named_worker(&h.kernel, &other.room.id, "worker").await;
    emit_compute_ready(&h.kernel, &intruder.session.id).await;
    let calls_before = h.stubs.github_calls.lock().unwrap().len();
    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_2,
        Some(SHA_HEAD_2),
        &["fix: other room"],
        vec![file_entry("o.rs", "100644", b"o")],
    ));
    for session in [&intruder.session.id, &other.root_session.id] {
        let res = invoke_tool_on(
            &h,
            session,
            dyna_room::tools::PUSH_TOOL,
            json!({ "repo": "acme/demo", "branch": "worker" }),
        )
        .await;
        assert!(!res.ok && res.summary.contains("branch_not_allowed"), "{res:?}");
    }
    assert_eq!(h.stubs.github_calls.lock().unwrap().len(), calls_before);
    assert_eq!(list_ops(&h).await.operations.len(), 1);
}

#[tokio::test]
async fn real_ops_legacy_room_only_record_belongs_to_root() {
    let h = boot_child_ops_harness().await;
    h.stubs.kv.lock().unwrap().insert(
        (
            crate::push_store::NS_PUSH_OWNED_BRANCH.to_owned(),
            crate::push_store::room_branch_key(&h.room_id, "acme/demo", "worker-legacy"),
        ),
        json!({}),
    );
    for _ in 0..2 {
        h.transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_2,
            Some(SHA_HEAD_2),
            &["fix: legacy"],
            vec![file_entry("l.rs", "100644", b"l")],
        ));
    }
    let args = json!({ "repo": "acme/demo", "branch": "worker-legacy" });
    let child = invoke_tool_on(&h, &h.child_id, dyna_room::tools::PUSH_TOOL, args.clone()).await;
    assert!(!child.ok && child.summary.contains("branch_not_allowed"), "{child:?}");
    let root = invoke_tool_on(&h, &h.root_id, dyna_room::tools::PUSH_TOOL, args).await;
    assert!(root.ok && root.output.contains("\"pushed\""), "{root:?}");
}

async fn create_room_with_id(h: &ChildOpsHarness, id: &str) -> CreateRoomRes {
    let created: CreateRoomRes = h
        .kernel
        .call_service(
            SERVICE,
            "create_room",
            Payload::json(&json!({ "id": id, "name": id, "root_profile": "neon" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    h.kernel
        .call_service(
            SERVICE,
            "register_repo",
            Payload::json(&json!({ "room_id": id, "repo": "acme/demo" })).unwrap(),
        )
        .await
        .unwrap();
    emit_compute_ready(&h.kernel, &created.root_session.id).await;
    created
}

#[tokio::test]
async fn real_ops_foreign_record_with_colon_room_id_refuses_even_beside_local_record() {
    let h = boot_child_ops_harness().await;
    let dest = create_room_with_id(&h, "team").await;
    let worker = start_named_worker(&h.kernel, "team", "worker-x").await;
    emit_compute_ready(&h.kernel, &worker.session.id).await;
    let owned_ns = crate::push_store::NS_PUSH_OWNED_BRANCH.to_owned();
    h.stubs.kv.lock().unwrap().insert(
        (
            owned_ns.clone(),
            crate::push_store::room_branch_key("team:a", "acme/demo", "worker-x"),
        ),
        json!({ "session_id": "ses_foreign" }),
    );
    let args = json!({ "repo": "acme/demo", "branch": "worker-x" });
    for round in 0..2 {
        if round == 1 {
            h.stubs.kv.lock().unwrap().insert(
                (
                    owned_ns.clone(),
                    crate::push_store::room_branch_key("team", "acme/demo", "worker-x"),
                ),
                json!({ "session_id": worker.session.id }),
            );
        }
        h.transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_2,
            Some(SHA_HEAD_2),
            &["fix: foreign"],
            vec![file_entry("f.rs", "100644", b"f")],
        ));
        for session in [&worker.session.id, &dest.root_session.id] {
            let res =
                invoke_tool_on(&h, session, dyna_room::tools::PUSH_TOOL, args.clone()).await;
            assert!(!res.ok && res.summary.contains("branch_not_allowed"), "{round} {res:?}");
        }
    }
    assert!(h.stubs.github_calls.lock().unwrap().is_empty());
}

fn empty_export(h: &ChildOpsHarness) {
    h.transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_0, Some(SHA_HEAD_0), &[], Vec::new()));
}

#[tokio::test]
async fn real_ops_root_checks_out_closed_worker_branch_edits_and_pushes() {
    let h = boot_child_ops_harness().await;
    push_worker_branch_then_close(&h).await;
    empty_export(&h);
    queue_worker_tip(&h);
    let checkout = invoke_tool_on(
        &h,
        &h.root_id,
        dyna_room::tools::CHECKOUT_TOOL,
        json!({ "repo": "acme/demo", "branch": "worker" }),
    )
    .await;
    assert!(checkout.ok && checkout.output.contains("checked_out"), "{checkout:?}");
    assert_eq!(*h.hydrate.removed.lock().unwrap(), vec!["acme/demo".to_owned()]);
    let calls_before = h.stubs.github_calls.lock().unwrap().len();
    for _ in 0..2 {
        h.transfer.queue_export(make_export(
            SHA_TREE_1,
            SHA_TREE_2,
            Some(SHA_HEAD_2),
            &["fix: root continues worker"],
            vec![file_entry("src/fix.rs", "100644", b"root-fix")],
        ));
        queue_worker_tip(&h);
    }
    let pushed = invoke_tool_on(
        &h,
        &h.root_id,
        dyna_room::tools::PUSH_TOOL,
        json!({ "repo": "acme/demo", "branch": "worker" }),
    )
    .await;
    assert!(pushed.ok && pushed.output.contains("\"pushed\""), "{pushed:?}");
    let calls = h.stubs.github_calls.lock().unwrap();
    assert_eq!(calls.len(), calls_before + 1);
    assert_eq!(calls[calls_before]["branch"], "worker");
    assert_eq!(calls[calls_before]["parent_sha"], SHA_PARENT_2);
}

#[tokio::test]
async fn real_ops_checkout_refused_for_dirty_workspace_sibling_and_other_room() {
    let h = boot_child_ops_harness().await;
    push_worker_branch_then_close(&h).await;
    let args = json!({ "repo": "acme/demo", "branch": "worker" });

    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["wip"],
        vec![file_entry("w.rs", "100644", b"w")],
    ));
    queue_worker_tip(&h);
    let dirty = invoke_tool_on(&h, &h.root_id, dyna_room::tools::CHECKOUT_TOOL, args.clone()).await;
    assert!(!dirty.ok && dirty.summary.contains("workspace_dirty"), "{dirty:?}");

    let sibling = start_named_worker(&h.kernel, &h.room_id, "worker-sibling").await;
    emit_compute_ready(&h.kernel, &sibling.session.id).await;
    empty_export(&h);
    queue_worker_tip(&h);
    let denied = invoke_tool_on(&h, &sibling.session.id, dyna_room::tools::CHECKOUT_TOOL, args.clone()).await;
    assert!(!denied.ok && denied.summary.contains("branch_not_allowed"), "{denied:?}");

    let other = create_room_with_id(&h, "other-room").await;
    let intruder = start_named_worker(&h.kernel, "other-room", "worker").await;
    emit_compute_ready(&h.kernel, &intruder.session.id).await;
    for session in [&intruder.session.id, &other.root_session.id] {
        empty_export(&h);
        queue_worker_tip(&h);
        let res = invoke_tool_on(&h, session, dyna_room::tools::CHECKOUT_TOOL, args.clone()).await;
        assert!(!res.ok && res.summary.contains("branch_not_allowed"), "{res:?}");
    }
    assert!(h.hydrate.removed.lock().unwrap().is_empty());
}
