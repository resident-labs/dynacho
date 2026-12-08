use dyna_session_contracts::ComputeReady;
use nacho_contracts::accounts::AccountCredentialRes;
use nacho_contracts::github::{GithubAuthMode, GithubStatusRes};
use nacho_contracts::services;
use nacho_kernel::{InterceptOutcome, Payload};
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
use crate::push::{NS_PUSH_INFLIGHT, PushToolReq};
use crate::push_store::{InFlightState, PushInFlight};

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
    crate::store::put_kv(&host, NS_PUSH_INFLIGHT, &key, &inflight)
        .await
        .unwrap();
    mark_session_closed(&host, &room_id, &sid).await;
    queue_closed_mode_reply(&host, mode);

    let diagnostics = crate::push::reconcile_retained_intents(&state, &host)
        .await
        .unwrap();
    assert!(host.github_calls.lock().unwrap().is_empty());
    let expected = usize::from(!matches!(mode, "landed" | "unlanded" | "verified"));
    assert_eq!(diagnostics.len(), expected, "mode={mode}");
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_INFLIGHT), expected, "mode={mode}");
    assert_eq!(count_ns(&host.inner.kv, NS_PUSH_BINDING), expected, "mode={mode}");
    let expected_owned = usize::from(matches!(mode, "landed" | "verified"));
    assert_eq!(
        count_ns(&host.inner.kv, crate::push_store::NS_PUSH_OWNED_BRANCH),
        expected_owned,
        "mode={mode}"
    );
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
        push: PushTestHost::new(),
    };
    let (room_id, sid) = setup_bound_room(&state, &host.push, "acme/demo", "root").await;
    let key = push_binding_key(&sid, "acme/demo");
    let inflight = sample_inflight(&room_id, &sid, "root", inflight_state.clone());
    crate::store::put_kv(&host, NS_PUSH_INFLIGHT, &key, &inflight)
        .await
        .unwrap();
    if matches!(inflight_state, InFlightState::InFlight) {
        host.push.queue_read_branch_ok(json!({
            "exists": true,
            "branch": "root",
            "commit_sha": SHA_PARENT_2,
            "tree_sha": SHA_TREE_1,
            "parents": [SHA_PARENT_1]
        }));
    }
    host.push.queue_read_branch_ok(json!({
        "exists": true,
        "branch": "main",
        "commit_sha": SHA_PARENT_1,
        "tree_sha": SHA_TREE_0,
        "parents": []
    }));
    host.push.queue_read_branch_ok(json!({
        "exists": true,
        "branch": "root",
        "commit_sha": SHA_PARENT_2,
        "tree_sha": SHA_TREE_1,
        "parents": [SHA_PARENT_1]
    }));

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
    let rebound: CheckoutBinding = crate::store::get_kv(&host, NS_PUSH_BINDING, &key)
        .await
        .unwrap()
        .unwrap();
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
    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["feat: race"],
        vec![file_entry("a.txt", "100644", b"data")],
    ));

    let room_guard = state
        .gate(&crate::store::room_key(&room_id))
        .hold_owned()
        .await;
    let (state_task, host_task, room_task, sid_task) = (
        Arc::clone(&state),
        Arc::clone(&host),
        room_id.clone(),
        sid.clone(),
    );
    let task = tokio::spawn(async move {
        crate::push::push_tool(
            &state_task,
            host_task.as_ref(),
            &room_task,
            &sid_task,
            PushToolReq {
                repo: "acme/demo".to_owned(),
                branch: "main".to_owned(),
                message: Some("race".to_owned()),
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
async fn failed_closed_binding_delete_retains_inflight_until_next_tick() {
    let (state, _transfer, push_host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &push_host, "acme/demo", "main").await;
    let host = StorageFaultHost {
        push: push_host,
        fail_delete_ns: Mutex::new(Some(NS_PUSH_BINDING.to_owned())),
    };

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

#[tokio::test]
async fn rehydrate_to_empty_workspace_passes_classify_and_never_commits() {
    let transfer = Arc::new(FakePushTransfer::default());
    let state = Arc::new(
        RoomsState::new(RoomsConfig::default())
            .with_compute_export(Some(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>))
            .with_compute_hydrate(Some(Arc::new(FakeKernelHydrate) as Arc<dyn ComputeHydrateTransfer>)),
    );
    let host = ColdRestoreHost { push: PushTestHost::new() };
    let (room_id, sid) = setup_bound_room(&state, &host.push, "acme/demo", "root").await;
    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "main", "commit_sha": SHA_PARENT_1, "tree_sha": SHA_TREE_0, "parents": [] }));
    host.push.queue_read_branch_ok(json!({ "exists": false, "branch": "root", "parents": [] }));
    let replacement = ComputeReady {
        session_id: sid.clone(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(),
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
    };
    on_compute_ready(&state, &host, &replacement).await.unwrap();
    *transfer.identity.lock().unwrap() = crate::attachments::WorkspaceIdentity {
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
    };
    host.push.set_pin_generation("gen-2");
    for _ in 0..2 {
        let mut empty = make_export(SHA_TREE_0, SHA_TREE_0, Some(SHA_HEAD_0), &[], Vec::new());
        empty.generation = "gen-2".to_owned();
        empty.workspace_id = "ws-2".to_owned();
        transfer.queue_export(empty);
    }
    let classify_res = crate::ops_policy::classify(
        &state,
        &host,
        Payload::json(&json!({
            "room_id": room_id, "session_id": sid,
            "tool_name": dyna_room::tools::PUSH_TOOL,
            "arguments": { "repo": "acme/demo", "branch": "root" },
        }))
        .unwrap(),
    )
    .await
    .unwrap();
    assert!(matches!(classify_res, InterceptOutcome::Pass(_)));
    let res = crate::push::push_tool(
        &state,
        &host,
        &room_id,
        &sid,
        PushToolReq { repo: "acme/demo".to_owned(), branch: "root".to_owned(), message: None },
    )
    .await
    .unwrap();
    assert_eq!(res["status"], "nothing_to_push");
    assert!(host.push.github_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reset_rehydrates_last_pushed_topic_branch_and_continues_push() {
    let transfer = Arc::new(FakePushTransfer::default());
    let state = Arc::new(
        RoomsState::new(RoomsConfig::default())
            .with_compute_export(Some(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>))
            .with_compute_hydrate(Some(Arc::new(FakeKernelHydrate) as Arc<dyn ComputeHydrateTransfer>)),
    );
    let host = ColdRestoreHost { push: PushTestHost::new() };
    let (room_id, sid) = setup_bound_room(&state, &host.push, "acme/demo", "root").await;
    transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_1, Some(SHA_HEAD_1), &["feat: part 1"], vec![file_entry("a.txt", "100644", b"one\n")]));
    host.push.queue_read_branch_ok(json!({ "exists": false, "branch": "root-topic", "parents": [] }));
    host.push.queue_commit_ok(SHA_PARENT_2, SHA_TREE_1, SHA_PARENT_1);
    let req = PushToolReq { repo: "acme/demo".to_owned(), branch: "root-topic".to_owned(), message: None };
    let first = crate::push::push_tool(&state, &host, &room_id, &sid, req.clone()).await.unwrap();
    assert_eq!(first["commit_sha"], SHA_PARENT_2);

    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "main", "commit_sha": SHA_PARENT_1, "tree_sha": SHA_TREE_0, "parents": [] }));
    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "root-topic", "commit_sha": SHA_PARENT_2, "tree_sha": SHA_TREE_1, "parents": [SHA_PARENT_1] }));
    let replacement = ComputeReady {
        session_id: sid.clone(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(),
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
    };
    on_compute_ready(&state, &host, &replacement).await.unwrap();
    assert_eq!(count_ns(&host.push.inner.kv, crate::push::NS_PUSH_BRANCH), 0);
    assert_eq!(count_ns(&host.push.inner.kv, crate::push_store::NS_PUSH_OWNED_BRANCH), 1);

    *transfer.identity.lock().unwrap() = crate::attachments::WorkspaceIdentity { generation: "gen-2".to_owned(), workspace_id: "ws-2".to_owned() };
    host.push.set_pin_generation("gen-2");
    let mut export2 = make_export(SHA_TREE_1, SHA_TREE_2, Some(SHA_HEAD_1), &["feat: part 2"], vec![file_entry("b.txt", "100644", b"two\n")]);
    export2.generation = "gen-2".to_owned();
    export2.workspace_id = "ws-2".to_owned();
    transfer.queue_export(export2);
    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "root-topic", "commit_sha": SHA_PARENT_2, "tree_sha": SHA_TREE_1, "parents": [SHA_PARENT_1] }));
    host.push.queue_commit_ok(SHA_PARENT_3, SHA_TREE_2, SHA_PARENT_2);
    let second = crate::push::push_tool(&state, &host, &room_id, &sid, req).await.unwrap();
    assert_eq!(second["commit_sha"], SHA_PARENT_3);
    assert_eq!(second["parent_sha"], SHA_PARENT_2);
    let calls = host.push.github_calls.lock().unwrap();
    assert_eq!(calls[1]["parent_sha"], SHA_PARENT_2);
    assert_eq!(calls[1]["create_branch"], false);
}

#[tokio::test]
async fn concurrent_push_from_second_session_conflicts_before_commit() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid_a) = setup_bound_room(&state, &host, "acme/demo", "root").await;
    let sid_b = "ses_concurrent_b".to_owned();
    let binding_b = CheckoutBinding {
        session_id: sid_b.clone(),
        workspace_id: "ws-1".to_owned(),
        repo_subpath: "acme/demo".to_owned(),
        repo: "acme/demo".to_owned(),
        branch: "root".to_owned(),
        state: crate::hydrate::CheckoutBindingState::Ready {
            github_parent_sha: SHA_PARENT_1.to_owned(),
            expected_base_tree_sha: SHA_TREE_0.to_owned(),
            last_head_sha: Some(SHA_HEAD_0.to_owned()),
        },
    };
    crate::store::put_kv(&host, NS_PUSH_BINDING, &push_binding_key(&sid_b, "acme/demo"), &binding_b)
        .await
        .unwrap();
    crate::push::record_owned_branch(&host, &room_id, &sid_a, "acme/demo", "root-shared")
        .await
        .unwrap();
    host.queue_read_branch_ok(json!({
        "exists": true,
        "branch": "root-shared",
        "commit_sha": SHA_PARENT_2,
        "tree_sha": SHA_TREE_1,
        "parents": [SHA_PARENT_1],
    }));

    let err = crate::push::push_tool(
        &state,
        &host,
        &room_id,
        &sid_b,
        PushToolReq { repo: "acme/demo".to_owned(), branch: "root-shared".to_owned(), message: None },
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "push_conflict");
    assert!(err.message.contains(SHA_PARENT_2), "{}", err.message);
    assert!(err.message.contains(SHA_PARENT_1), "{}", err.message);
    assert!(err.message.contains("continue 'root-shared' from a session named 'root-shared'"), "{}", err.message);
    assert!(err.message.contains("push your change to a new branch"), "{}", err.message);
    assert!(transfer.export_calls.lock().unwrap().is_empty());
    assert!(host.github_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn two_session_handoff_then_first_session_reset_hydrates_latest_topic_tip() {
    let transfer = Arc::new(FakePushTransfer::default());
    let state = Arc::new(
        RoomsState::new(RoomsConfig::default())
            .with_compute_export(Some(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>))
            .with_compute_hydrate(Some(Arc::new(FakeKernelHydrate) as Arc<dyn ComputeHydrateTransfer>)),
    );
    let host = ColdRestoreHost { push: PushTestHost::new() };
    let (room_id, sid_fix) = setup_bound_room(&state, &host.push, "acme/demo", "root").await;
    let sid_parser = "ses_root_parser".to_owned();
    let parser_binding = CheckoutBinding {
        session_id: sid_parser.clone(),
        workspace_id: "ws-1".to_owned(),
        repo_subpath: "acme/demo".to_owned(),
        repo: "acme/demo".to_owned(),
        branch: "root-parser".to_owned(),
        state: crate::hydrate::CheckoutBindingState::Ready {
            github_parent_sha: SHA_PARENT_2.to_owned(),
            expected_base_tree_sha: SHA_TREE_1.to_owned(),
            last_head_sha: Some(SHA_HEAD_1.to_owned()),
        },
    };
    crate::store::put_kv(&host, NS_PUSH_BINDING, &push_binding_key(&sid_parser, "acme/demo"), &parser_binding)
        .await
        .unwrap();

    transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_1, Some(SHA_HEAD_1), &["feat: part 1"], vec![file_entry("a.txt", "100644", b"one\n")]));
    host.push.queue_read_branch_ok(json!({ "exists": false, "branch": "root-parser", "parents": [] }));
    host.push.queue_commit_ok(SHA_PARENT_2, SHA_TREE_1, SHA_PARENT_1);
    let req = PushToolReq { repo: "acme/demo".to_owned(), branch: "root-parser".to_owned(), message: None };
    let first = crate::push::push_tool(&state, &host, &room_id, &sid_fix, req.clone()).await.unwrap();
    assert_eq!(first["commit_sha"], SHA_PARENT_2);

    crate::push::record_owned_branch(&host, &room_id, &sid_parser, "acme/demo", "root-parser")
        .await
        .unwrap();

    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "main", "commit_sha": SHA_PARENT_1, "tree_sha": SHA_TREE_0, "parents": [] }));
    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "root-parser", "commit_sha": SHA_PARENT_3, "tree_sha": SHA_TREE_2, "parents": [SHA_PARENT_2] }));
    let replacement = ComputeReady {
        session_id: sid_fix.clone(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(),
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
    };
    host.push.read_branch_calls.lock().unwrap().clear();
    on_compute_ready(&state, &host, &replacement).await.unwrap();
    let reads: Vec<Option<String>> = host.push.read_branch_calls.lock().unwrap().iter().map(|c| c.get("branch").and_then(Value::as_str).map(str::to_owned)).collect();
    assert_eq!(reads, vec![None, Some("root-parser".to_owned())]);

    *transfer.identity.lock().unwrap() = crate::attachments::WorkspaceIdentity { generation: "gen-2".to_owned(), workspace_id: "ws-2".to_owned() };
    host.push.set_pin_generation("gen-2");
    let mut export3 = make_export(SHA_TREE_2, SHA_TREE_0, Some(SHA_HEAD_0), &["feat: part 3"], vec![file_entry("c.txt", "100644", b"three\n")]);
    export3.generation = "gen-2".to_owned();
    export3.workspace_id = "ws-2".to_owned();
    transfer.queue_export(export3);
    host.push.queue_read_branch_ok(json!({ "exists": true, "branch": "root-parser", "commit_sha": SHA_PARENT_3, "tree_sha": SHA_TREE_2, "parents": [SHA_PARENT_2] }));
    host.push.queue_commit_ok(SHA_PARENT_1, SHA_TREE_0, SHA_PARENT_3);
    let third = crate::push::push_tool(&state, &host, &room_id, &sid_fix, req).await.unwrap();
    assert_eq!(third["parent_sha"], SHA_PARENT_3);
}
