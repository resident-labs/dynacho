use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dyna_ops::{DynaOpsNativePlugin, OpListRes};
use dyna_session_contracts::ComputeReady;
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
use crate::hydrate::{
    CheckoutBinding, CheckoutBindingState, ComputeHydrateTransfer, NS_PUSH_BINDING,
    on_compute_ready, push_binding_key,
};
use crate::push::{
    DEFAULT_PENDING_TTL_MS, NS_PUSH_INFLIGHT, NS_PUSH_PENDING, sweep_expired_pending,
};
use crate::push_store::NS_PUSH_PENDING_META;

pub(super) fn count_ns(kv: &Mutex<BTreeMap<(String, String), Value>>, ns: &str) -> usize {
    kv.lock().unwrap().keys().filter(|(n, _)| n == ns).count()
}

#[tokio::test]
async fn lost_receipt_reconciles_by_adopting_landed_commit_via_read_branch() {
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

    let first = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(!first.ok && first.summary.contains("published_unreconciled"));
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 1);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING), 0);
    assert_eq!(host.github_calls.lock().unwrap().len(), 1);
    assert!(transfer.mark_calls.lock().unwrap().is_empty());

    host.queue_read_branch_ok(json!({
        "exists": true,
        "branch": "main",
        "commit_sha": SHA_PARENT_2,
        "tree_sha": SHA_TREE_1,
        "parents": [SHA_PARENT_1],
    }));
    let retry = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(retry.ok, "{} {}", retry.summary, retry.output);
    let body: Value = serde_json::from_str(&retry.output).unwrap();
    assert_eq!(body["status"], "reconciled_prior_push");
    assert!(body["note"].as_str().unwrap().contains("earlier in-flight push"));
    assert_eq!(body["commit_sha"], SHA_PARENT_2);
    assert_eq!(host.github_calls.lock().unwrap().len(), 1);
    assert_eq!(transfer.export_calls.lock().unwrap().len(), 1);
    assert_eq!(host.read_branch_calls.lock().unwrap().len(), 1);
    assert_eq!(transfer.mark_calls.lock().unwrap().len(), 1);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 0);
    let key = push_binding_key(&sid, "acme/demo");
    let binding: CheckoutBinding =
        crate::store::get_kv(&host, NS_PUSH_BINDING, &key).await.unwrap().unwrap();
    assert_eq!(
        binding.state,
        CheckoutBindingState::Ready {
            github_parent_sha: SHA_PARENT_2.to_owned(),
            expected_base_tree_sha: SHA_TREE_1.to_owned(),
            last_head_sha: Some(SHA_HEAD_1.to_owned()),
        }
    );
}

#[tokio::test]
async fn lost_receipt_clears_inflight_when_unlanded_and_fails_closed_when_unreadable() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: retry"],
        vec![file_entry("a.txt", "100644", b"data")],
    ));
    host.queue_commit_err("http_timeout", "connection reset");
    let first = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!first.ok && first.summary.contains("published_unreconciled"));

    host.queue_read_branch_err("rate_limited", "github 429");
    let unreadable = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(!unreadable.ok && unreadable.summary.contains("published_unreconciled"));
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 1);
    assert_eq!(host.github_calls.lock().unwrap().len(), 1);
    assert_eq!(transfer.export_calls.lock().unwrap().len(), 1);

    host.queue_read_branch_ok(json!({
        "exists": true,
        "branch": "main",
        "commit_sha": SHA_PARENT_1,
        "tree_sha": SHA_TREE_0,
        "parents": [],
    }));
    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: retry"],
        vec![file_entry("a.txt", "100644", b"data")],
    ));
    host.queue_commit_ok(SHA_PARENT_2, SHA_TREE_1, SHA_PARENT_1);
    let retried = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert!(retried.ok, "{} {}", retried.summary, retried.output);
    assert_eq!(host.github_calls.lock().unwrap().len(), 2);
    assert_eq!(transfer.export_calls.lock().unwrap().len(), 2);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 0);
}

#[tokio::test]
async fn hydrating_binding_fails_closed_and_absent_restore_preserves_inflight() {
    let transfer = Arc::new(FakePushTransfer::default());
    let state = Arc::new(
        RoomsState::new(RoomsConfig::default())
            .with_compute_export(Some(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>))
            .with_compute_hydrate(Some(Arc::new(FakeKernelHydrate) as Arc<dyn ComputeHydrateTransfer>)),
    );
    let host = super::push::PushTestHost::new(Arc::clone(&state));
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

    let ready_binding = CheckoutBinding {
        state: CheckoutBindingState::Ready {
            github_parent_sha: SHA_PARENT_1.to_owned(),
            expected_base_tree_sha: SHA_TREE_0.to_owned(),
            last_head_sha: None,
        },
        ..hydrating
    };
    crate::store::put_kv(&host, NS_PUSH_BINDING, &key, &ready_binding).await.unwrap();
    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &[],
        vec![file_entry("a.txt", "100644", b"x")],
    ));
    host.queue_commit_err("http_timeout", "lost");
    let _ = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 1);

    let err = on_compute_ready(
        &state,
        &host,
        &ComputeReady {
            session_id: sid.clone(),
            provider_id: "cf-container".to_owned(),
            service: "service.compute.cf".to_owned(),
            generation: "gen-2".to_owned(),
            workspace_id: "ws-cold".to_owned(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "published_unreconciled");
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 1);
    let kept: CheckoutBinding = crate::store::get_kv(&host, NS_PUSH_BINDING, &key).await.unwrap().unwrap();
    assert_eq!(kept.workspace_id, "ws-1");
}

#[tokio::test]
async fn verified_receipt_survives_binding_save_failure_and_reconciles_on_retry() {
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
    *host.inner.fail_put.lock().unwrap() = Some(NS_PUSH_BINDING.to_owned());

    let failed = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(!failed.ok && failed.summary.contains("published_unreconciled"));
    assert!(failed.output.contains(SHA_PARENT_2));
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 1);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING), 0);
    assert_eq!(host.github_calls.lock().unwrap().len(), 1);
    assert!(transfer.mark_calls.lock().unwrap().is_empty());

    let restarted_state = Arc::new(
        RoomsState::new(RoomsConfig::default())
            .with_compute_export(Some(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>)),
    );
    let retry = invoke_push(
        &restarted_state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(retry.ok, "{} {}", retry.summary, retry.output);
    let body: Value = serde_json::from_str(&retry.output).unwrap();
    assert_eq!(body["status"], "reconciled_prior_push");
    assert!(body["note"].as_str().unwrap().contains("earlier in-flight push"));
    assert_eq!(body["commit_sha"], SHA_PARENT_2);
    assert_eq!(host.github_calls.lock().unwrap().len(), 1);
    assert_eq!(transfer.export_calls.lock().unwrap().len(), 1);
    assert_eq!(transfer.mark_calls.lock().unwrap().len(), 1);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 0);
}

#[tokio::test]
async fn github_unconfigured_and_inflight_persist_failure_clean_up_without_blocking_retry() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        None,
        &[],
        vec![file_entry("a.txt", "100644", b"x")],
    ));
    *host.inner.fail_put.lock().unwrap() = Some(NS_PUSH_INFLIGHT.to_owned());
    let persist_err = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(!persist_err.ok && persist_err.summary.contains("put_failed"));
    assert!(host.github_calls.lock().unwrap().is_empty());

    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        None,
        &[],
        vec![file_entry("a.txt", "100644", b"x")],
    ));
    host.queue_commit_err("github_unconfigured", "token missing");
    let unconf = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(!unconf.ok && unconf.summary.contains("github_unconfigured"));
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 0);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING), 0);

    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &[],
        vec![file_entry("a.txt", "100644", b"x")],
    ));
    host.queue_commit_ok(SHA_PARENT_2, SHA_TREE_1, SHA_PARENT_1);
    let ok = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(ok.ok, "{} {}", ok.summary, ok.output);
}

#[tokio::test]
async fn spoofed_same_tree_sha_with_different_bytes_produces_distinct_pending_ids() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    host.inner.set_now_ms(1_000);
    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        None,
        &[],
        vec![file_entry("a.txt", "100644", b"payload-one")],
    ));
    host.queue_commit_err("tree_mismatch", "stop");
    let _ = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;

    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        None,
        &[],
        vec![file_entry("a.txt", "100644", b"payload-two")],
    ));
    host.queue_commit_err("tree_mismatch", "stop");
    let _ = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "main" })).await;

    let payloads = host.approval_payloads.lock().unwrap();
    let id1 = payloads[0]["args"]["pending_id"].as_str().unwrap();
    let id2 = payloads[1]["args"]["pending_id"].as_str().unwrap();
    assert_ne!(id1, id2);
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

async fn invoke_kernel_push_with(h: &ChildOpsHarness, repo: &str, message: Option<&str>) -> InvokeToolRes {
    let mut args = json!({
        "repo": repo,
        "branch": "worker",
        "create_branch": true,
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
async fn real_ops_dedupes_identical_and_mixed_case_child_push_and_rejects_distinct_concurrent() {
    let h = boot_child_ops_harness().await;
    for _ in 0..3 {
        h.transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            Some(SHA_HEAD_1),
            &["feat: child"],
            vec![file_entry("src/app.rs", "100644", b"frozen-child-bytes")],
        ));
    }
    let first = invoke_kernel_push(&h).await;
    let second_res = invoke_kernel_push_with(&h, "Acme/Demo", None).await;
    assert!(second_res.ok, "{} {}", second_res.summary, second_res.output);
    let second: Value = serde_json::from_str(&second_res.output).unwrap();
    assert_eq!(first["status"], "pending_approval");
    assert_eq!(first["op_id"], second["op_id"]);
    let op_id = first["op_id"].as_str().unwrap().to_owned();

    let distinct = invoke_kernel_push_with(&h, "acme/demo", Some("different message")).await;
    assert!(!distinct.ok);
    assert!(distinct.summary.contains("push_pending"));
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
    assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_PENDING), 1);

    h.transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_2,
        Some(SHA_HEAD_2),
        &["mutated"],
        vec![file_entry("src/app.rs", "100644", b"mutated-child-bytes")],
    ));
    h.kernel
        .call_service(
            dyna_ops::SERVICE,
            "op_decide",
            Payload::json(&json!({ "id": op_id, "decision": "allow" })).unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(h.transfer.export_calls.lock().unwrap().len(), 3);
    assert_eq!(h.stubs.github_calls.lock().unwrap().len(), 1);
    let committed = h.stubs.github_calls.lock().unwrap()[0].clone();
    assert_eq!(
        committed["files"][0]["content"],
        STANDARD.encode(b"frozen-child-bytes")
    );
    assert_eq!(h.transfer.mark_calls.lock().unwrap().len(), 1);
    assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_PENDING), 0);
    assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_PENDING_META), 0);
    assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_INFLIGHT), 0);
}

#[tokio::test]
async fn real_ops_deny_withdraw_and_session_close_release_pending_bytes() {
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
        assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_PENDING), 1);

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
        assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_PENDING), 0, "action={action}");
        assert_eq!(count_ns(&h.stubs.kv, NS_PUSH_PENDING_META), 0, "action={action}");
        assert!(h.stubs.github_calls.lock().unwrap().is_empty(), "action={action}");
    }
}

#[tokio::test]
async fn expired_pending_push_is_swept_without_op_decided_event() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    host.inner.set_now_ms(10_000);
    let pending_id = crate::push_store::compute_pending_id(&crate::push_store::PendingPush {
        pending_id: String::new(),
        room_id: room_id.clone(),
        session_id: sid.clone(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(),
        workspace_id: "ws-1".to_owned(),
        generation: "gen-1".to_owned(),
        repo_subpath: Some("repos/demo".to_owned()),
        repo: "acme/demo".to_owned(),
        branch: "main".to_owned(),
        create_branch: false,
        message: "m".to_owned(),
        parent_sha: SHA_PARENT_1.to_owned(),
        expected_tree_sha: SHA_TREE_1.to_owned(),
        base_tree_sha: SHA_TREE_0.to_owned(),
        head_sha: None,
        expires_at_ms: 10_000 + DEFAULT_PENDING_TTL_MS,
        entries: vec![file_entry("a.txt", "100644", b"old")],
    })
    .unwrap();
    crate::push_store::put_pending(
        &host,
        &crate::push_store::PendingPush {
            pending_id: pending_id.clone(),
            room_id,
            session_id: sid,
            provider_id: "cf-container".to_owned(),
            service: "service.compute.cf".to_owned(),
            workspace_id: "ws-1".to_owned(),
            generation: "gen-1".to_owned(),
            repo_subpath: Some("repos/demo".to_owned()),
            repo: "acme/demo".to_owned(),
            branch: "main".to_owned(),
            create_branch: false,
            message: "m".to_owned(),
            parent_sha: SHA_PARENT_1.to_owned(),
            expected_tree_sha: SHA_TREE_1.to_owned(),
            base_tree_sha: SHA_TREE_0.to_owned(),
            head_sha: None,
            expires_at_ms: 10_000 + DEFAULT_PENDING_TTL_MS,
            entries: vec![file_entry("a.txt", "100644", b"old")],
        },
        Some("op_exp_1".to_owned()),
    )
    .await
    .unwrap();
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING), 1);

    host.inner.set_now_ms(10_000 + DEFAULT_PENDING_TTL_MS + 1);
    sweep_expired_pending(&host).await;
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING), 0);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING_META), 0);
    assert!(host.github_calls.lock().unwrap().is_empty());
    let _ = transfer;
}
