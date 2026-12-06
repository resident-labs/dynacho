use dyna_room::types::Principal;
use dyna_session_contracts::ComputeReady;
use nacho_contracts::accounts::AccountCredentialRes;
use nacho_contracts::github::{GithubAuthMode, GithubStatusRes};
use nacho_contracts::services;
use serde_json::{Value, json};

use super::push::{
    FakeKernelHydrate, FakePushTransfer, PushTestHost, SHA_HEAD_0, SHA_HEAD_1, SHA_PARENT_1,
    SHA_PARENT_2, SHA_PARENT_3, SHA_TREE_0, SHA_TREE_1, SHA_TREE_2, file_entry, invoke_push,
    setup_bound_room, state_and_host,
};
use super::push_lifecycle::count_ns;
use super::*;
use crate::attachments::ComputeExportTransfer;
use crate::hydrate::{
    CheckoutBinding, CheckoutBindingState, ComputeHydrateTransfer, NS_PUSH_BINDING,
    checkout_gate_key, on_compute_ready, on_sessions_closed, push_binding_key,
};
use crate::ops::ExecuteApprovedReq;
use crate::push::{
    DEFAULT_PENDING_TTL_MS, NS_PUSH_INFLIGHT, NS_PUSH_PENDING, PUSH_OP_KIND, check_inflight_locked,
    sweep_expired_pending,
};
use crate::push_store::{
    InFlightState, NS_PUSH_PENDING_META, PendingPush, PushInFlight, delete_pending, put_pending,
};

fn sample_pending(room_id: &str, sid: &str, pending_id: &str, msg: &str) -> PendingPush {
    PendingPush {
        pending_id: pending_id.to_owned(),
        room_id: room_id.to_owned(),
        session_id: sid.to_owned(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(),
        workspace_id: "ws-1".to_owned(),
        generation: "gen-1".to_owned(),
        repo_subpath: Some("acme/demo".to_owned()),
        repo: "acme/demo".to_owned(),
        branch: "main".to_owned(),
        create_branch: false,
        message: msg.to_owned(),
        parent_sha: SHA_PARENT_1.to_owned(),
        expected_tree_sha: SHA_TREE_2.to_owned(),
        base_tree_sha: SHA_TREE_0.to_owned(),
        head_sha: Some(SHA_HEAD_1.to_owned()),
        expires_at_ms: 10_000 + DEFAULT_PENDING_TTL_MS,
        entries: vec![file_entry("b.txt", "100644", b"push-b")],
    }
}

fn sample_inflight(pending_id: &str, state: InFlightState) -> PushInFlight {
    PushInFlight {
        pending_id: pending_id.to_owned(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(),
        workspace_id: "ws-1".to_owned(),
        generation: "gen-1".to_owned(),
        repo_subpath: Some("acme/demo".to_owned()),
        repo: "acme/demo".to_owned(),
        branch: "main".to_owned(),
        create_branch: false,
        parent_sha: SHA_PARENT_1.to_owned(),
        expected_tree_sha: SHA_TREE_1.to_owned(),
        head_sha: Some(SHA_HEAD_0.to_owned()),
        files_committed: 1,
        files_deleted: 0,
        state,
    }
}

async fn run_different_pending_case(inflight_state: InFlightState) {
    let (state, _transfer, host) = state_and_host();
    host.inner.set_now_ms(10_000);
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    let key = push_binding_key(&sid, "acme/demo");
    if matches!(inflight_state, InFlightState::InFlight) {
        host.queue_read_branch_ok(json!({
            "exists": true,
            "branch": "main",
            "commit_sha": SHA_PARENT_2,
            "tree_sha": SHA_TREE_1,
            "parents": [SHA_PARENT_1],
        }));
    }
    crate::store::put_kv(&host, NS_PUSH_INFLIGHT, &key, &sample_inflight("push_a", inflight_state))
        .await
        .unwrap();
    let pending_b = sample_pending(&room_id, &sid, "push_b", "push B");
    put_pending(&host, &pending_b, Some("op_b".to_owned())).await.unwrap();

    let err = crate::push::execute_approved(
        &state,
        &host,
        ExecuteApprovedReq {
            op_id: "op_b".to_owned(),
            kind: PUSH_OP_KIND.to_owned(),
            room_id,
            actor: Principal::session(&sid),
            args: json!({ "pending_id": "push_b" }),
            requested_by: crate::manifest::ID.to_owned(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "stale_push");
    assert!(host.github_calls.lock().unwrap().is_empty());
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 0);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING), 0);
    let binding: CheckoutBinding = crate::store::get_kv(&host, NS_PUSH_BINDING, &key).await.unwrap().unwrap();
    assert_eq!(
        binding.state,
        CheckoutBindingState::Ready {
            github_parent_sha: SHA_PARENT_2.to_owned(),
            expected_base_tree_sha: SHA_TREE_1.to_owned(),
            last_head_sha: Some(SHA_HEAD_0.to_owned()),
        }
    );
}

#[tokio::test]
async fn different_pending_b_never_completes_with_inflight_a_result() {
    run_different_pending_case(InFlightState::InFlight).await;
    run_different_pending_case(InFlightState::VerifiedReceipt {
        commit_sha: SHA_PARENT_2.to_owned(),
    })
    .await;
}

#[tokio::test]
async fn reconcile_under_gate_preserves_concurrent_w1_to_w2_rebind() {
    let (state, _transfer, host) = state_and_host();
    let host = Arc::new(host);
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    let key = push_binding_key(&sid, "acme/demo");
    let receipt = sample_inflight(
        "push_a",
        InFlightState::VerifiedReceipt {
            commit_sha: SHA_PARENT_2.to_owned(),
        },
    );
    crate::store::put_kv(host.as_ref(), NS_PUSH_INFLIGHT, &key, &receipt).await.unwrap();

    let gate = state.gate(&checkout_gate_key(&sid, "acme/demo")).hold_owned().await;
    let (state_task, host_task, room_task, sid_task) =
        (Arc::clone(&state), Arc::clone(&host), room_id.clone(), sid.clone());
    let task = tokio::spawn(async move {
        invoke_push(&state_task, &host_task, &room_task, &sid_task, json!({ "repo": "acme/demo", "branch": "main" })).await
    });
    tokio::task::yield_now().await;

    let mut rebound: CheckoutBinding = crate::store::get_kv(host.as_ref(), NS_PUSH_BINDING, &key).await.unwrap().unwrap();
    rebound.workspace_id = "ws-2".to_owned();
    crate::store::put_kv(host.as_ref(), NS_PUSH_BINDING, &key, &rebound).await.unwrap();
    drop(gate);

    let res = task.await.unwrap();
    assert!(res.ok, "{} {}", res.summary, res.output);
    let body: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(body["status"], "reconciled_prior_push");
    let final_binding: CheckoutBinding = crate::store::get_kv(host.as_ref(), NS_PUSH_BINDING, &key).await.unwrap().unwrap();
    assert_eq!(final_binding.workspace_id, "ws-2");
    assert_eq!(
        final_binding.state,
        CheckoutBindingState::Ready {
            github_parent_sha: SHA_PARENT_2.to_owned(),
            expected_base_tree_sha: SHA_TREE_1.to_owned(),
            last_head_sha: Some(SHA_HEAD_0.to_owned()),
        }
    );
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
}

async fn run_cold_replacement_case(inflight_state: InFlightState) {
    let transfer = Arc::new(FakePushTransfer::default());
    let state = Arc::new(
        RoomsState::new(RoomsConfig::default())
            .with_compute_export(Some(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>))
            .with_compute_hydrate(Some(
                Arc::new(FakeKernelHydrate) as Arc<dyn ComputeHydrateTransfer>
            )),
    );
    let host = ColdRestoreHost {
        push: PushTestHost::new(Arc::clone(&state)),
    };
    let (room_id, sid) = setup_bound_room(&state, &host.push, "acme/demo", "root").await;
    let key = push_binding_key(&sid, "acme/demo");
    crate::store::put_kv(
        &host,
        NS_PUSH_INFLIGHT,
        &key,
        &PushInFlight {
            branch: "root".to_owned(),
            ..sample_inflight("push_cold", inflight_state.clone())
        },
    )
    .await
    .unwrap();
    let cold_ready = ComputeReady {
        session_id: sid.clone(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(),
        generation: "gen-2".to_owned(),
        workspace_id: "ws-cold".to_owned(),
    };
    let blocked = on_compute_ready(&state, &host, &cold_ready).await.unwrap_err();
    assert_eq!(blocked.code, "published_unreconciled");

    transfer.identity.lock().unwrap().workspace_id = "ws-cold".to_owned();
    if matches!(inflight_state, InFlightState::InFlight) {
        host.push.queue_read_branch_ok(json!({
            "exists": true,
            "branch": "root",
            "commit_sha": SHA_PARENT_2,
            "tree_sha": SHA_TREE_1,
            "parents": [SHA_PARENT_1],
        }));
    }
    let rec = invoke_push(&state, &host.push, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "root" })).await;
    assert!(rec.ok, "{} {}", rec.summary, rec.output);
    let body: Value = serde_json::from_str(&rec.output).unwrap();
    assert_eq!(body["status"], "reconciled_prior_push");
    assert_eq!(count_ns(&host.push.inner.kv, NS_PUSH_INFLIGHT), 0);

    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "main", "commit_sha": SHA_PARENT_1, "tree_sha": SHA_TREE_0, "parents": [] }));
    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "root", "commit_sha": SHA_PARENT_2, "tree_sha": SHA_TREE_1, "parents": [SHA_PARENT_1] }));
    on_compute_ready(&state, &host, &cold_ready).await.unwrap();
    let rebound: CheckoutBinding = crate::store::get_kv(&host, NS_PUSH_BINDING, &key).await.unwrap().unwrap();
    assert_eq!(rebound.workspace_id, "ws-cold");
}

#[tokio::test]
async fn cold_replacement_recovers_verified_receipt_and_inflight_then_rehydrates() {
    run_cold_replacement_case(InFlightState::InFlight).await;
    run_cold_replacement_case(InFlightState::VerifiedReceipt {
        commit_sha: SHA_PARENT_2.to_owned(),
    })
    .await;
}

#[tokio::test]
async fn advanced_remote_tip_fails_closed_with_push_conflict_without_reuploading() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    let key = push_binding_key(&sid, "acme/demo");
    crate::store::put_kv(
        &host,
        NS_PUSH_INFLIGHT,
        &key,
        &sample_inflight("push_adv", InFlightState::InFlight),
    )
    .await
    .unwrap();

    host.queue_read_branch_ok(json!({
        "exists": true,
        "branch": "main",
        "commit_sha": SHA_PARENT_3,
        "tree_sha": SHA_TREE_2,
        "parents": [SHA_PARENT_2],
    }));
    let conflict = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(!conflict.ok && conflict.summary.contains("push_conflict"));
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 1);
    assert!(transfer.export_calls.lock().unwrap().is_empty());
    assert!(host.github_calls.lock().unwrap().is_empty());
}

struct DeleteFaultHost {
    inner: FakeHost,
    fail_delete_ns: Mutex<Option<String>>,
}

impl Host for DeleteFaultHost {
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
            self.inner.call(service, method, input).await
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.inner.emit(topic, data)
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

#[tokio::test]
async fn partial_delete_failure_retains_metadata_index_for_subsequent_sweep() {
    let host = DeleteFaultHost {
        inner: FakeHost::default(),
        fail_delete_ns: Mutex::new(Some(NS_PUSH_PENDING.to_owned())),
    };
    host.inner.set_now_ms(10_000);
    let pending = sample_pending("room_1", "ses_1", "push_del", "msg");
    put_pending(&host, &pending, Some("op_del".to_owned()))
        .await
        .unwrap();
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING), 1);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING_META), 1);

    delete_pending(&host, "push_del").await;
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING), 1);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING_META), 1);

    *host.fail_delete_ns.lock().unwrap() = None;
    host.inner.set_now_ms(10_000 + DEFAULT_PENDING_TTL_MS + 1);
    sweep_expired_pending(&host).await;
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING), 0);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_PENDING_META), 0);
}

async fn run_closed_session_settle_case(adopted: bool) {
    let (state, _transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    let key = push_binding_key(&sid, "acme/demo");
    let inflight = if adopted {
        sample_inflight(
            "push_closed_adopt",
            InFlightState::VerifiedReceipt {
                commit_sha: SHA_PARENT_2.to_owned(),
            },
        )
    } else {
        sample_inflight("push_closed_clear", InFlightState::InFlight)
    };
    crate::store::put_kv(&host, NS_PUSH_INFLIGHT, &key, &inflight)
        .await
        .unwrap();

    let meta = crate::store::get_meta(&host, &room_id)
        .await
        .unwrap()
        .unwrap();
    let mut tree = crate::store::get_tree_for_room(&host, &meta)
        .await
        .unwrap()
        .unwrap();
    tree.sessions.get_mut(&sid).unwrap().state = dyna_room::types::SessionState::Closed;
    crate::store::put_tree(&host, &room_id, &tree)
        .await
        .unwrap();
    on_sessions_closed(&state, &host, std::slice::from_ref(&sid)).await;
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_BINDING), 1);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 1);

    if !adopted {
        host.queue_read_branch_ok(json!({
            "exists": true,
            "branch": "main",
            "commit_sha": SHA_PARENT_1,
            "tree_sha": SHA_TREE_0,
            "parents": [],
        }));
    }
    let settled = check_inflight_locked(&state, &host, &sid, "acme/demo", "main")
        .await
        .unwrap();
    assert_eq!(settled.is_some(), adopted);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), 0);
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_BINDING), 0);
}

#[tokio::test]
async fn closed_session_keeps_binding_until_inflight_settles_then_deletes_it() {
    run_closed_session_settle_case(true).await;
    run_closed_session_settle_case(false).await;
}
