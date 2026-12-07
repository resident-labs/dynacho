use dyna_room::types::Principal;
use dyna_session_contracts::ComputeReady;
use nacho_contracts::accounts::AccountCredentialRes;
use nacho_contracts::github::{GithubAuthMode, GithubStatusRes};
use nacho_contracts::services;
use serde_json::{Value, json};

use super::push::{
    FakeKernelHydrate, FakePushTransfer, PushTestHost, SHA_HEAD_0, SHA_HEAD_1, SHA_PARENT_1,
    SHA_PARENT_2, SHA_PARENT_3, SHA_TREE_0, SHA_TREE_1, SHA_TREE_2, file_entry, make_export,
    setup_bound_room, state_and_host,
};
use super::push_lifecycle::count_ns;
use super::*;
use crate::attachments::ComputeExportTransfer;
use crate::hydrate::{
    CheckoutBinding, ComputeHydrateTransfer, NS_PUSH_BINDING, on_compute_ready, on_sessions_closed,
    push_binding_key,
};
use crate::ops::ExecuteApprovedReq;
use crate::push::{NS_PUSH_INFLIGHT, PUSH_OP_KIND};
use crate::push_store::{
    InFlightState, NS_PUSH_SLOT, PushInFlight, PushSlot, SLOT_RESERVE_LEASE_MS, push_slot_key,
};

fn sample_inflight(room_id: &str, sid: &str, branch: &str, state: InFlightState) -> PushInFlight {
    PushInFlight {
        nonce: "push_nonce_1".to_owned(),
        room_id: room_id.to_owned(),
        session_id: sid.to_owned(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(),
        workspace_id: "ws-1".to_owned(),
        generation: "gen-1".to_owned(),
        repo_subpath: Some("acme/demo".to_owned()),
        repo: "acme/demo".to_owned(),
        branch: branch.to_owned(),
        create_branch: false,
        parent_sha: SHA_PARENT_1.to_owned(),
        expected_tree_sha: SHA_TREE_1.to_owned(),
        head_sha: Some(SHA_HEAD_0.to_owned()),
        files_committed: 1,
        files_deleted: 0,
        state,
    }
}

async fn mark_session_closed(host: &PushTestHost, room_id: &str, sid: &str) {
    let meta = crate::store::get_meta(host, room_id).await.unwrap().unwrap();
    let mut tree = crate::store::get_tree_for_room(host, &meta)
        .await
        .unwrap()
        .unwrap();
    tree.sessions.get_mut(sid).unwrap().state = dyna_room::types::SessionState::Closed;
    crate::store::put_tree(host, room_id, &tree).await.unwrap();
}

struct ColdRestoreHost {
    push: PushTestHost,
}

impl Host for ColdRestoreHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            match (service, method) {
                (services::GITHUB, "status") => encode(&GithubStatusRes {
                    connected: true,
                    account: Some("test-bot".to_owned()),
                    auth_mode: Some(GithubAuthMode::Token),
                    app_id: None,
                    installation_id: None,
                    api_base: "https://api.github.com".to_owned(),
                }),
                (services::GITHUB, "get_credential") => encode(&AccountCredentialRes {
                    scheme: "Bearer".to_owned(),
                    token: "test-token".to_owned(),
                    allowed_hosts: vec!["api.github.com".to_owned()],
                    identity: Some("test-bot".to_owned()),
                }),
                _ => self.push.call(service, method, input).await,
            }
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.push.emit(topic, data)
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.push.emit_intercept(topic, data)
    }

    fn now_ms(&self) -> i64 {
        self.push.now_ms()
    }
}

fn queue_closed_mode_reply(host: &PushTestHost, mode: &str) {
    match mode {
        "landed" => host.queue_read_branch_ok(json!({
            "exists": true,
            "branch": "main",
            "commit_sha": SHA_PARENT_2,
            "tree_sha": SHA_TREE_1,
            "parents": [SHA_PARENT_1],
        })),
        "unlanded" => host.queue_read_branch_ok(json!({
            "exists": true,
            "branch": "main",
            "commit_sha": SHA_PARENT_1,
            "tree_sha": SHA_TREE_0,
            "parents": [],
        })),
        "unreadable" => host.queue_read_branch_err("rate_limited", "github 429"),
        "advanced" => host.queue_read_branch_ok(json!({
            "exists": true,
            "branch": "main",
            "commit_sha": SHA_PARENT_3,
            "tree_sha": SHA_TREE_2,
            "parents": [SHA_PARENT_2],
        })),
        _ => {}
    }
}

async fn run_closed_recovery_case(mode: &str) {
    let (state, _transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    let key = push_binding_key(&sid, "acme/demo");
    let inflight_state = if mode == "verified" {
        InFlightState::VerifiedReceipt {
            commit_sha: SHA_PARENT_2.to_owned(),
        }
    } else {
        InFlightState::InFlight
    };
    let inflight = sample_inflight(&room_id, &sid, "main", inflight_state);
    crate::store::put_kv(&host, NS_PUSH_INFLIGHT, &key, &inflight).await.unwrap();
    mark_session_closed(&host, &room_id, &sid).await;
    queue_closed_mode_reply(&host, mode);

    let diagnostics = crate::push::reconcile_retained_intents(&state, &host).await.unwrap();
    assert!(host.github_calls.lock().unwrap().is_empty());
    let expected = usize::from(!matches!(mode, "landed" | "unlanded" | "verified"));
    assert_eq!(diagnostics.len(), expected, "mode={mode}");
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), expected, "mode={mode}");
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_BINDING), expected, "mode={mode}");
}

#[tokio::test]
async fn host_recovery_after_close_settles_decidable_and_retains_unreadable_or_advanced() {
    for mode in ["landed", "unlanded", "verified", "unreadable", "advanced"] {
        run_closed_recovery_case(mode).await;
    }
}

async fn run_cold_replacement_auto_case(inflight_state: InFlightState) {
    let transfer = Arc::new(FakePushTransfer::default());
    let state = Arc::new(
        RoomsState::new(RoomsConfig::default())
            .with_compute_export(Some(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>))
            .with_compute_hydrate(Some(Arc::new(FakeKernelHydrate) as Arc<dyn ComputeHydrateTransfer>)),
    );
    let host = ColdRestoreHost {
        push: PushTestHost::new(Arc::clone(&state)),
    };
    let (room_id, sid) = setup_bound_room(&state, &host.push, "acme/demo", "root").await;
    let key = push_binding_key(&sid, "acme/demo");
    let inflight = sample_inflight(&room_id, &sid, "root", inflight_state.clone());
    crate::store::put_kv(&host, NS_PUSH_INFLIGHT, &key, &inflight).await.unwrap();
    if matches!(inflight_state, InFlightState::InFlight) {
        host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "root", "commit_sha": SHA_PARENT_2, "tree_sha": SHA_TREE_1, "parents": [SHA_PARENT_1] }));
    }
    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "main", "commit_sha": SHA_PARENT_1, "tree_sha": SHA_TREE_0, "parents": [] }));
    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "root", "commit_sha": SHA_PARENT_2, "tree_sha": SHA_TREE_1, "parents": [SHA_PARENT_1] }));

    let cold_ready = ComputeReady {
        session_id: sid.clone(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(),
        generation: "gen-2".to_owned(),
        workspace_id: "ws-cold".to_owned(),
    };
    on_compute_ready(&state, &host, &cold_ready).await.unwrap();
    assert_eq!(count_ns(&host.push.inner.kv, NS_PUSH_INFLIGHT), 0);
    assert!(host.push.github_calls.lock().unwrap().is_empty());
    let rebound: CheckoutBinding = crate::store::get_kv(&host, NS_PUSH_BINDING, &key).await.unwrap().unwrap();
    assert_eq!(rebound.workspace_id, "ws-cold");
}

#[tokio::test]
async fn cold_replacement_hydration_settles_inflight_and_verified_receipt_automatically() {
    run_cold_replacement_auto_case(InFlightState::InFlight).await;
    run_cold_replacement_auto_case(InFlightState::VerifiedReceipt {
        commit_sha: SHA_PARENT_2.to_owned(),
    })
    .await;
}

#[tokio::test]
async fn close_vs_intent_reservation_is_serialized_under_room_gate() {
    let (state, transfer, host) = state_and_host();
    let host = Arc::new(host);
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    let slot_key = push_slot_key(&sid, "acme/demo", "main");
    crate::store::put_kv(
        host.as_ref(),
        NS_PUSH_SLOT,
        &slot_key,
        &PushSlot {
            nonce: "push_race".to_owned(),
            room_id: room_id.clone(),
            session_id: sid.clone(),
            repo: "acme/demo".to_owned(),
            branch: "main".to_owned(),
            reserved_at_ms: host.now_ms(),
            op_id: Some("op_race".to_owned()),
        },
    )
    .await
    .unwrap();
    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: race"],
        vec![file_entry("a.txt", "100644", b"data")],
    ));

    let room_guard = state.gate(&crate::store::room_key(&room_id)).hold_owned().await;
    let (state_task, host_task, room_task, sid_task) =
        (Arc::clone(&state), Arc::clone(&host), room_id.clone(), sid.clone());
    let task = tokio::spawn(async move {
        crate::push::execute_approved(
            &state_task,
            host_task.as_ref(),
            ExecuteApprovedReq {
                op_id: "op_race".to_owned(),
                kind: PUSH_OP_KIND.to_owned(),
                room_id: room_task,
                actor: Principal::session(&sid_task),
                args: json!({
                    "nonce": "push_race", "repo": "acme/demo", "branch": "main",
                    "create_branch": false, "parent_sha": SHA_PARENT_1,
                    "base_tree_sha": SHA_TREE_0, "expected_tree_sha": SHA_TREE_1,
                    "message": "race",
                }),
                requested_by: crate::manifest::ID.to_owned(),
            },
        )
        .await
    });
    tokio::task::yield_now().await;
    mark_session_closed(&host, &room_id, &sid).await;
    drop(room_guard);

    let err = task.await.unwrap().unwrap_err();
    assert_eq!(err.code, "session_closed");
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 0);
    assert!(host.github_calls.lock().unwrap().is_empty());
}

struct StorageFaultHost {
    push: PushTestHost,
    fail_delete_ns: Mutex<Option<String>>,
    fail_get_ns: Mutex<Option<String>>,
}

impl Host for StorageFaultHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            if service == services::STORAGE && method == "kv_delete" {
                let ns = input["namespace"].as_str().unwrap_or_default();
                if self.fail_delete_ns.lock().unwrap().as_deref() == Some(ns) {
                    return Err(HostError::new("del_failed", "simulated kv_delete failure"));
                }
            }
            if service == services::STORAGE && method == "kv_get" {
                let ns = input["namespace"].as_str().unwrap_or_default();
                if self.fail_get_ns.lock().unwrap().as_deref() == Some(ns) {
                    return Err(HostError::new("get_failed", "simulated kv_get failure"));
                }
            }
            self.push.call(service, method, input).await
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.push.emit(topic, data)
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.push.emit_intercept(topic, data)
    }

    fn now_ms(&self) -> i64 {
        self.push.now_ms()
    }
}

#[tokio::test]
async fn failed_closed_binding_delete_retains_inflight_until_next_tick_and_slot_read_error_fails_closed() {
    let (state, transfer, push_host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &push_host, "acme/demo", "main").await;
    let host = StorageFaultHost {
        push: push_host,
        fail_delete_ns: Mutex::new(Some(NS_PUSH_BINDING.to_owned())),
        fail_get_ns: Mutex::new(Some(NS_PUSH_SLOT.to_owned())),
    };

    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: read err"],
        vec![file_entry("a.txt", "100644", b"data")],
    ));
    let slot_err = crate::tools::invoke_tool_for_session(
        &state,
        &host,
        crate::tools::ToolTarget {
            room_id: &room_id,
            session_id: &sid,
            tool_name: dyna_room::tools::PUSH_TOOL,
        },
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await
    .unwrap();
    assert!(!slot_err.ok && slot_err.summary.contains("get_failed"));
    assert!(host.push.approval_payloads.lock().unwrap().is_empty());

    *host.fail_get_ns.lock().unwrap() = None;
    let key = push_binding_key(&sid, "acme/demo");
    crate::store::put_kv(
        &host,
        NS_PUSH_INFLIGHT,
        &key,
        &sample_inflight(
            &room_id,
            &sid,
            "main",
            InFlightState::VerifiedReceipt {
                commit_sha: SHA_PARENT_2.to_owned(),
            },
        ),
    )
    .await
    .unwrap();
    mark_session_closed(&host.push, &room_id, &sid).await;
    let failed = on_sessions_closed(&state, &host, std::slice::from_ref(&sid)).await;
    assert_eq!(failed, vec![sid.clone()]);
    assert_eq!(count_ns(&host.push.inner.kv, NS_PUSH_INFLIGHT), 1);
    assert_eq!(count_ns(&host.push.inner.kv, NS_PUSH_BINDING), 1);

    *host.fail_delete_ns.lock().unwrap() = None;
    crate::wake::on_tick(&state, &host).await;
    assert_eq!(count_ns(&host.push.inner.kv, NS_PUSH_INFLIGHT), 0);
    assert_eq!(count_ns(&host.push.inner.kv, NS_PUSH_BINDING), 0);
}

struct SubmitGateHost {
    push: PushTestHost,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    pause_first: Mutex<bool>,
    fail_submit: Mutex<bool>,
}

impl Host for SubmitGateHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.push.call(service, method, input)
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.push.emit(topic, data)
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            if topic == crate::manifest::TOPIC_APPROVAL_CHECK {
                let should_pause = {
                    let mut p = self.pause_first.lock().unwrap();
                    let was = *p;
                    *p = false;
                    was
                };
                if should_pause {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                if *self.fail_submit.lock().unwrap() {
                    return Err(HostError::new("storage_error", "ops id index write failed"));
                }
            }
            self.push.emit_intercept(topic, data).await
        })
    }

    fn now_ms(&self) -> i64 {
        self.push.now_ms()
    }
}

#[tokio::test]
async fn concurrent_second_push_while_first_submits_gets_push_pending() {
    let (state, transfer, push_host) = state_and_host();
    push_host.inner.set_now_ms(10_000);
    let (room_id, sid) = setup_bound_room(&state, &push_host, "acme/demo", "main").await;
    for _ in 0..3 {
        transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            Some(SHA_HEAD_1),
            &["feat: concurrent"],
            vec![file_entry("a.txt", "100644", b"data")],
        ));
    }
    push_host.queue_commit_ok(SHA_PARENT_2, SHA_TREE_1, SHA_PARENT_1);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let host = Arc::new(SubmitGateHost {
        push: push_host,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        pause_first: Mutex::new(true),
        fail_submit: Mutex::new(false),
    });

    let (state1, host1, room1, sid1) =
        (Arc::clone(&state), Arc::clone(&host), room_id.clone(), sid.clone());
    let first_task = tokio::spawn(async move {
        crate::tools::invoke_tool_for_session(
            &state1,
            host1.as_ref(),
            crate::tools::ToolTarget {
                room_id: &room1,
                session_id: &sid1,
                tool_name: dyna_room::tools::PUSH_TOOL,
            },
            json!({ "repo": "acme/demo", "branch": "main" }),
        )
        .await
        .unwrap()
    });
    entered.notified().await;

    let second = crate::tools::invoke_tool_for_session(
        &state,
        host.as_ref(),
        crate::tools::ToolTarget {
            room_id: &room_id,
            session_id: &sid,
            tool_name: dyna_room::tools::PUSH_TOOL,
        },
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await
    .unwrap();
    assert!(!second.ok && second.summary.contains("push_pending"));

    release.notify_one();
    let first = first_task.await.unwrap();
    assert!(first.ok, "{} {}", first.summary, first.output);
    assert_eq!(host.push.approval_payloads.lock().unwrap().len(), 1);
    assert_eq!(host.push.github_calls.lock().unwrap().len(), 1);
}

async fn invoke_push_on<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    sid: &str,
) -> nacho_contracts::tools::InvokeToolRes {
    crate::tools::invoke_tool_for_session(
        state,
        host,
        crate::tools::ToolTarget {
            room_id,
            session_id: sid,
            tool_name: dyna_room::tools::PUSH_TOOL,
        },
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn ops_index_failure_retains_slot_until_lease_expires_and_displaced_op_is_superseded() {
    let (state, transfer, push_host) = state_and_host();
    push_host.inner.set_now_ms(10_000);
    let (room_id, sid) = setup_bound_room(&state, &push_host, "acme/demo", "main").await;
    let host = SubmitGateHost {
        push: push_host,
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        pause_first: Mutex::new(false),
        fail_submit: Mutex::new(true),
    };
    let slot_key = push_slot_key(&sid, "acme/demo", "main");
    for _ in 0..4 {
        transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_1, Some(SHA_HEAD_1), &["feat: lease"], vec![file_entry("a.txt", "100644", b"data")]));
    }

    let failed = invoke_push_on(&state, &host, &room_id, &sid).await;
    assert!(!failed.ok && failed.summary.contains("approval_unavailable"));
    let first_slot: PushSlot = crate::store::get_kv(&host, NS_PUSH_SLOT, &slot_key).await.unwrap().unwrap();
    assert!(first_slot.op_id.is_none());

    host.push.inner.set_now_ms(10_000 + SLOT_RESERVE_LEASE_MS - 1);
    let blocked = invoke_push_on(&state, &host, &room_id, &sid).await;
    assert!(!blocked.ok && blocked.summary.contains("push_pending"));

    *host.fail_submit.lock().unwrap() = false;
    host.push.set_pending_approval();
    host.push.inner.set_now_ms(10_000 + SLOT_RESERVE_LEASE_MS);
    let takeover = invoke_push_on(&state, &host, &room_id, &sid).await;
    assert!(takeover.ok, "{} {}", takeover.summary, takeover.output);
    let successor_slot: PushSlot =
        crate::store::get_kv(&host, NS_PUSH_SLOT, &slot_key).await.unwrap().unwrap();
    assert_ne!(successor_slot.nonce, first_slot.nonce);
    assert!(successor_slot.op_id.is_some());

    let err = crate::push::execute_approved(
        &state,
        &host,
        ExecuteApprovedReq {
            op_id: "op_displaced".to_owned(),
            kind: PUSH_OP_KIND.to_owned(),
            room_id,
            actor: Principal::session(&sid),
            args: json!({
                "nonce": first_slot.nonce,
                "repo": "acme/demo",
                "branch": "main",
                "create_branch": false,
                "parent_sha": SHA_PARENT_1,
                "base_tree_sha": SHA_TREE_0,
                "expected_tree_sha": SHA_TREE_1,
                "message": "displaced",
            }),
            requested_by: crate::manifest::ID.to_owned(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "superseded");
    assert!(host.push.github_calls.lock().unwrap().is_empty());
    let still_live: PushSlot =
        crate::store::get_kv(&host, NS_PUSH_SLOT, &slot_key).await.unwrap().unwrap();
    assert_eq!(still_live.nonce, successor_slot.nonce);
}

#[tokio::test]
async fn stamp_slot_storage_faults_propagate_and_retain_lease() {
    let (state, _transfer, push_host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &push_host, "acme/demo", "main").await;
    let host = StorageFaultHost {
        push: push_host,
        fail_delete_ns: Mutex::new(None),
        fail_get_ns: Mutex::new(Some(NS_PUSH_SLOT.to_owned())),
    };
    let slot_key = push_slot_key(&sid, "acme/demo", "main");
    let slot = PushSlot {
        nonce: "push_stamp_1".to_owned(),
        room_id,
        session_id: sid,
        repo: "acme/demo".to_owned(),
        branch: "main".to_owned(),
        reserved_at_ms: 10_000,
        op_id: None,
    };
    crate::store::put_kv(&host, NS_PUSH_SLOT, &slot_key, &slot).await.unwrap();

    let read_err = crate::push_store::stamp_slot_op_under_gate(&host, &slot, "op_1")
        .await
        .unwrap_err();
    assert_eq!(read_err.code, "get_failed");

    *host.fail_get_ns.lock().unwrap() = None;
    *host.push.inner.fail_put.lock().unwrap() = Some(NS_PUSH_SLOT.to_owned());
    let write_err = crate::push_store::stamp_slot_op_under_gate(&host, &slot, "op_1")
        .await
        .unwrap_err();
    assert_eq!(write_err.code, "put_failed");
    let kept: PushSlot = crate::store::get_kv(&host, NS_PUSH_SLOT, &slot_key).await.unwrap().unwrap();
    assert!(kept.op_id.is_none());
}

#[tokio::test]
async fn pre_loss_push_approval_fails_closed_after_rehydrate() {
    let transfer = Arc::new(FakePushTransfer::default());
    let state = Arc::new(
        RoomsState::new(RoomsConfig::default())
            .with_compute_export(Some(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>))
            .with_compute_hydrate(Some(Arc::new(FakeKernelHydrate) as Arc<dyn ComputeHydrateTransfer>)),
    );
    let host = ColdRestoreHost { push: PushTestHost::new(Arc::clone(&state)) };
    let (room_id, sid) = setup_bound_room(&state, &host.push, "acme/demo", "root").await;
    let slot_key = push_slot_key(&sid, "acme/demo", "root");
    let pre_slot = PushSlot {
        nonce: "push_pre_loss".to_owned(), room_id: room_id.clone(), session_id: sid.clone(),
        repo: "acme/demo".to_owned(), branch: "root".to_owned(),
        reserved_at_ms: 10_000, op_id: Some("op_pre_loss".to_owned()),
    };
    crate::store::put_kv(&host, NS_PUSH_SLOT, &slot_key, &pre_slot).await.unwrap();
    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "main", "commit_sha": SHA_PARENT_1, "tree_sha": SHA_TREE_0, "parents": [] }));
    host.push.queue_read_branch_ok(json!({ "exists": false, "branch": "root", "parents": [] }));
    let replacement = ComputeReady {
        session_id: sid.clone(), provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(), generation: "gen-2".to_owned(), workspace_id: "ws-2".to_owned(),
    };
    on_compute_ready(&state, &host, &replacement).await.unwrap();
    *transfer.identity.lock().unwrap() = crate::attachments::WorkspaceIdentity {
        generation: "gen-2".to_owned(), workspace_id: "ws-2".to_owned(),
    };
    host.push.set_pin_generation("gen-2");
    let mut empty = make_export(SHA_TREE_0, SHA_TREE_0, Some(SHA_HEAD_0), &[], Vec::new());
    empty.generation = "gen-2".to_owned();
    empty.workspace_id = "ws-2".to_owned();
    transfer.queue_export(empty);
    let err = crate::push::execute_approved(
        &state,
        &host,
        ExecuteApprovedReq {
            op_id: "op_pre_loss".to_owned(), kind: PUSH_OP_KIND.to_owned(), room_id,
            actor: Principal::session(&sid),
            args: json!({
                "nonce": "push_pre_loss", "repo": "acme/demo", "branch": "root",
                "create_branch": true, "parent_sha": SHA_PARENT_1,
                "base_tree_sha": SHA_TREE_0, "expected_tree_sha": SHA_TREE_1, "message": "pre-loss commit",
            }),
            requested_by: crate::manifest::ID.to_owned(),
        },
    ).await.unwrap_err();
    assert_eq!(err.code, "stale_changes");
    assert!(host.push.github_calls.lock().unwrap().is_empty());
    assert!(crate::store::get_kv::<_, PushSlot>(&host, NS_PUSH_SLOT, &slot_key).await.unwrap().is_none());
}
