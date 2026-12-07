use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dyna_ops::{DynaOpsNativePlugin, OpListRes};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{Kernel, Payload, PluginInstance};
use nacho_tools_core::ToolsCoreNativePlugin;

use super::push::{
    FakeKernelHydrate, FakePushTransfer, KernelStubServices, SHA_HEAD_1, SHA_HEAD_2, SHA_PARENT_1,
    SHA_PARENT_2, SHA_TREE_0, SHA_TREE_1, SHA_TREE_2, emit_compute_ready, file_entry, invoke_push,
    make_export, setup_bound_room, state_and_host,
};
use super::*;
use crate::attachments::ComputeExportTransfer;
use crate::hydrate::{CheckoutBinding, CheckoutBindingState, NS_PUSH_BINDING, push_binding_key};
use crate::push::{NS_PUSH_INFLIGHT, PushSlot, push_slot_key, release_slot_if_owner};
use crate::push_store::{NS_PUSH_SLOT, SLOT_RESERVE_LEASE_MS};

pub(super) fn count_ns(kv: &Mutex<BTreeMap<(String, String), Value>>, ns: &str) -> usize {
    kv.lock().unwrap().keys().filter(|(n, _)| n == ns).count()
}

#[tokio::test]
async fn push_tool_fails_closed_while_inflight_and_startup_reconciles_without_commit() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

    for _ in 0..2 {
        transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            Some(SHA_HEAD_1),
            &["feat: ambiguous"],
            vec![file_entry("a.txt", "100644", b"data")],
        ));
    }
    host.queue_commit_err("http_timeout", "connection reset after PATCH");

    let first = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!first.ok && first.summary.contains("published_unreconciled"));
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 1);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_SLOT), 0);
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
    let binding: CheckoutBinding = crate::store::get_kv(&host, NS_PUSH_BINDING, &key).await.unwrap().unwrap();
    assert_eq!(
        binding.state,
        CheckoutBindingState::Ready {
            github_parent_sha: SHA_PARENT_1.to_owned(),
            expected_base_tree_sha: SHA_TREE_0.to_owned(),
            last_head_sha: Some(crate::tests::push::SHA_HEAD_0.to_owned()),
        }
    );
}

#[tokio::test]
async fn verified_receipt_survives_binding_save_failure_and_settles_on_host_startup() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

    for _ in 0..2 {
        transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            Some(SHA_HEAD_1),
            &["feat: receipt"],
            vec![file_entry("a.txt", "100644", b"ok")],
        ));
    }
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

    for _ in 0..2 {
        transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_1, None, &[], vec![file_entry("a.txt", "100644", b"x")]));
    }
    *host.inner.fail_put.lock().unwrap() = Some(NS_PUSH_INFLIGHT.to_owned());
    let persist_err = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!persist_err.ok && persist_err.summary.contains("put_failed"));
    assert!(host.github_calls.lock().unwrap().is_empty());

    for _ in 0..2 {
        transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_1, None, &[], vec![file_entry("a.txt", "100644", b"x")]));
    }
    host.queue_commit_err("pre_publish_failed", "github_unconfigured: token missing");
    let unconf = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!unconf.ok && unconf.summary.contains("pre_publish_failed"));
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 0);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_SLOT), 0);

    for _ in 0..2 {
        transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_1, Some(SHA_HEAD_1), &[], vec![file_entry("a.txt", "100644", b"x")]));
    }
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
    crate::store::put_kv(&host, NS_PUSH_BINDING, &key, &hydrating).await.unwrap();
    let not_ready = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!not_ready.ok && not_ready.summary.contains("checkout_not_ready"));
    assert!(transfer.export_calls.lock().unwrap().is_empty());
}

struct ChildOpsHarness {
    kernel: Kernel,
    stubs: Arc<KernelStubServices>,
    transfer: Arc<FakePushTransfer>,
    room_id: String,
    child_id: String,
}

async fn boot_child_ops_harness() -> ChildOpsHarness {
    let kernel = Kernel::new();
    let stubs = Arc::new(KernelStubServices::default());
    let transfer = Arc::new(FakePushTransfer::default());
    let rooms = Arc::new(
        crate::DynaRoomsNativePlugin::new()
            .with_compute_export(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>)
            .with_compute_hydrate(Arc::new(FakeKernelHydrate)),
    );
    for plugin in [
        Arc::clone(&stubs) as Arc<dyn PluginInstance>,
        Arc::new(ToolsCoreNativePlugin::new()),
        Arc::clone(&rooms) as Arc<dyn PluginInstance>,
        Arc::new(DynaOpsNativePlugin::new()),
    ] {
        kernel.register_plugin(plugin, Payload::empty()).await.unwrap();
    }
    let (room_id, child_id) = setup_child_session(&kernel).await;
    ChildOpsHarness {
        kernel,
        stubs,
        transfer,
        room_id,
        child_id,
    }
}

async fn setup_child_session(kernel: &Kernel) -> (String, String) {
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
    (created.room.id, child.session.id)
}

async fn invoke_kernel_push_with(
    h: &ChildOpsHarness,
    repo: &str,
    message: Option<&str>,
) -> InvokeToolRes {
    let mut args = json!({
        "repo": repo,
        "branch": "worker",
    });
    if let Some(msg) = message {
        args["message"] = json!(msg);
    }
    h.kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: h.child_id.clone(),
                tool_name: dyna_room::tools::PUSH_TOOL.to_owned(),
                arguments: args,
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn invoke_kernel_push(h: &ChildOpsHarness) -> Value {
    let res = invoke_kernel_push_with(h, "acme/demo", None).await;
    assert!(res.ok, "{} {}", res.summary, res.output);
    serde_json::from_str(&res.output).unwrap()
}

#[tokio::test]
async fn real_ops_pending_slot_blocks_mixed_case_and_distinct_pushes_until_approved() {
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
    let first = invoke_kernel_push(&h).await;
    assert_eq!(first["status"], "pending_approval");
    let op_id = first["op_id"].as_str().unwrap().to_owned();

    let mixed_case = invoke_kernel_push_with(&h, "Acme/Demo", None).await;
    assert!(!mixed_case.ok && mixed_case.summary.contains("push_pending"));
    assert!(mixed_case.output.contains(&op_id));

    let distinct = invoke_kernel_push_with(&h, "acme/demo", Some("different message")).await;
    assert!(!distinct.ok && distinct.summary.contains("push_pending"));
    assert!(distinct.output.contains(&op_id));

    let listed: OpListRes = h
        .kernel
        .call_service(
            dyna_ops::SERVICE,
            "op_list",
            Payload::json(&json!({ "room_id": h.room_id, "all": true })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(listed.operations.len(), 1);
    assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_SLOT), 1);

    h.kernel
        .call_service(
            dyna_ops::SERVICE,
            "op_decide",
            Payload::json(&json!({ "id": op_id, "decision": "allow" })).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(h.stubs.github_calls.lock().unwrap().len(), 1);
    assert_eq!(
        h.stubs.github_calls.lock().unwrap()[0]["files"][0]["content"],
        STANDARD.encode(b"approved-child-bytes")
    );
    assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_SLOT), 0);
    assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_INFLIGHT), 0);
}

#[tokio::test]
async fn real_ops_deny_withdraw_and_session_close_release_slot() {
    for action in ["deny", "withdraw", "close_session"] {
        let h = boot_child_ops_harness().await;
        h.transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            None,
            &[],
            vec![file_entry("a.txt", "100644", b"pending-bytes")],
        ));
        let pending = invoke_kernel_push(&h).await;
        let op_id = pending["op_id"].as_str().unwrap().to_owned();
        assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_SLOT), 1);

        match action {
            "deny" => {
                h.kernel
                    .call_service(
                        dyna_ops::SERVICE,
                        "op_decide",
                        Payload::json(&json!({ "id": op_id, "decision": "deny" })).unwrap(),
                    )
                    .await
                    .unwrap();
            }
            "withdraw" => {
                h.kernel
                    .call_service(
                        dyna_ops::SERVICE,
                        "op_withdraw",
                        Payload::json(&json!({ "id": op_id, "actor_session": h.child_id })).unwrap(),
                    )
                    .await
                    .unwrap();
            }
            _ => {
                h.kernel
                    .call_service(
                        SERVICE,
                        "owner_close_session",
                        Payload::json(&json!({ "room_id": h.room_id, "session_id": h.child_id }))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
            }
        }
        assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_SLOT), 0, "action={action}");
        assert!(h.stubs.github_calls.lock().unwrap().is_empty(), "action={action}");
    }
}

fn load_slot(h: &ChildOpsHarness, slot_key: &str) -> PushSlot {
    serde_json::from_value(
        h.stubs
            .kv
            .lock()
            .unwrap()
            .get(&(NS_PUSH_SLOT.to_owned(), slot_key.to_owned()))
            .unwrap()
            .clone(),
    )
    .unwrap()
}

fn save_slot(h: &ChildOpsHarness, slot_key: &str, slot: &PushSlot) {
    h.stubs.kv.lock().unwrap().insert(
        (NS_PUSH_SLOT.to_owned(), slot_key.to_owned()),
        serde_json::to_value(slot).unwrap(),
    );
}

#[tokio::test]
async fn real_ops_terminal_op_clears_slot_and_owner_check_protects_newer_nonce() {
    let h = boot_child_ops_harness().await;
    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: first"],
        vec![file_entry("a.txt", "100644", b"v1")],
    ));
    let op_id = invoke_kernel_push(&h).await["op_id"].as_str().unwrap().to_owned();
    let slot_key = push_slot_key(&h.child_id, "acme/demo", "worker");
    let slot = load_slot(&h, &slot_key);
    let orig_nonce = slot.nonce.clone();

    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_2,
        Some(SHA_HEAD_2),
        &["mutated"],
        vec![file_entry("a.txt", "100644", b"v2")],
    ));
    h.kernel
        .call_service(
            dyna_ops::SERVICE,
            "op_decide",
            Payload::json(&json!({ "id": op_id, "decision": "allow" })).unwrap(),
        )
        .await
        .unwrap();

    save_slot(&h, &slot_key, &PushSlot { op_id: Some(op_id.clone()), ..slot });
    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_2,
        Some(SHA_HEAD_2),
        &["feat: after failed"],
        vec![file_entry("a.txt", "100644", b"v2")],
    ));
    let next = invoke_kernel_push(&h).await;
    assert_ne!(next["op_id"], op_id);

    let live_slot = load_slot(&h, &slot_key);
    assert_ne!(live_slot.nonce, orig_nonce);
    let fake = FakeHost::default();
    fake.kv.lock().unwrap().insert(
        (NS_PUSH_SLOT.to_owned(), slot_key.clone()),
        serde_json::to_value(&live_slot).unwrap(),
    );
    release_slot_if_owner(&fake, &slot_key, &orig_nonce).await;
    assert_eq!(count_ns(&fake.kv, NS_PUSH_SLOT), 1);
}

#[tokio::test]
async fn real_ops_index_write_failure_retains_slot_and_lease_takes_over() {
    let h = boot_child_ops_harness().await;
    for _ in 0..3 {
        h.transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            Some(SHA_HEAD_1),
            &["feat: index fault"],
            vec![file_entry("a.txt", "100644", b"v1")],
        ));
    }
    *h.stubs.fail_put_ns.lock().unwrap() = Some("dyna_ops_index".to_owned());
    let failed = invoke_kernel_push_with(&h, "acme/demo", None).await;
    assert!(!failed.ok && failed.summary.contains("approval_unavailable"));
    assert_eq!(count_ns(&h.stubs.kv, "dyna_ops_room"), 1);
    assert_eq!(count_ns(&h.stubs.kv, "dyna_ops_index"), 0);
    let slot_key = push_slot_key(&h.child_id, "acme/demo", "worker");
    let mut slot = load_slot(&h, &slot_key);
    assert!(slot.op_id.is_none());
    let first_nonce = slot.nonce.clone();

    let blocked = invoke_kernel_push_with(&h, "acme/demo", None).await;
    assert!(!blocked.ok && blocked.summary.contains("push_pending"));

    *h.stubs.fail_put_ns.lock().unwrap() = None;
    slot.reserved_at_ms -= SLOT_RESERVE_LEASE_MS;
    save_slot(&h, &slot_key, &slot);
    let takeover = invoke_kernel_push(&h).await;
    assert_eq!(takeover["status"], "pending_approval");
    let new_slot = load_slot(&h, &slot_key);
    assert_ne!(new_slot.nonce, first_nonce);
    assert_eq!(new_slot.op_id.as_deref(), takeover["op_id"].as_str());
}
