use nacho_contracts::commands::RunCommandRes;
use nacho_contracts::exec::ExecBackendHint;

const CLI: &str = "service.mock.cli";

use super::*;
use crate::{handoff_boundary, handoff_context, history};

async fn clear_context(state: &RoomsState, host: &FakeHost, sid: &str) -> RunCommandRes {
    decode(
        owner_call(state, host, "clear_context", json!({"session_id": sid}))
            .await
            .unwrap(),
    )
    .unwrap()
}

fn boundary_key(sid: &str) -> String {
    format!("handoff_boundary/{sid}")
}

fn boundary(host: &FakeHost, sid: &str) -> Option<Value> {
    host.kv
        .lock()
        .unwrap()
        .get(&(store::NS_SESS.to_owned(), boundary_key(sid)))
        .cloned()
}

fn log(host: &FakeHost, sid: &str, seq: u64, content: &str) {
    host.session_events.lock().unwrap().push(json!({
        "seq": seq, "session_id": sid, "kind": "user_message", "payload": {"content": content}
    }));
}

#[tokio::test]
async fn first_admission_seals_the_existing_log_tail_even_when_it_is_empty() {
    for tail in [0, 17] {
        let host = FakeHost::default();
        let sid = "upgrade";
        if tail > 0 {
            log(&host, sid, tail, "prior history");
        }
        assert_eq!(handoff_boundary::ensure(&host, sid).await.unwrap(), tail);
        assert_eq!(boundary(&host, sid), Some(json!({"state":"applied", "seq":tail})));
        log(&host, sid, 18, "post-upgrade history");
        assert_eq!(handoff_boundary::ensure(&host, sid).await.unwrap(), tail);
    }
}

#[tokio::test]
async fn clear_cuts_selection_at_the_tail_but_exact_history_still_reads_old_inputs() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, sid) = (created.room.id, created.root_session.id);
    log(&host, &sid, 41, "private to old conversation");
    let response = clear_context(&state, &host, &sid).await;
    assert!(response.found && response.banner.is_some() && response.error.is_none());
    assert_eq!(
        boundary(&host, &sid),
        Some(json!({"state": "applied", "seq": 41}))
    );
    assert_eq!(handoff_boundary::ensure(&host, &sid).await.unwrap(), 41);
    assert_eq!(
        *host.clears.lock().unwrap(),
        [(services::LOOP.to_owned(), json!({"session_id": sid}))]
    );
    let old = history::read(
        &host,
        (&room_id, &sid),
        json!({"action": "read", "after_seq": null, "seq": 41, "offset": null}),
    )
    .await
    .unwrap();
    assert!(old.output.contains("private to old conversation"));

    let request: RunTurnReq = decode(json!({
        "session_id": sid, "prompt": "next request", "model_config": {"provider": "api", "model": "B"}
    })).unwrap();
    let seq = handoff_boundary::ensure(&host, &sid).await.unwrap();
    assert!(
        handoff_context::select(&host, &request, seq, None)
            .await
            .unwrap()
            .is_none()
    );
    log(&host, &sid, 44, "after the boundary");
    let inline = handoff_context::select(&host, &request, seq, None)
        .await
        .unwrap()
        .unwrap();
    assert!(inline.prompt.contains("after the boundary"));
    assert!(!inline.prompt.contains("private to old conversation"));
}

#[tokio::test]
async fn clear_rejects_owned_work_without_recording_intent() {
    enum Busy {
        Room { parked: bool },
        Loop,
        Native,
    }
    for busy in [
        Busy::Room { parked: false },
        Busy::Room { parked: true },
        Busy::Loop,
        Busy::Native,
    ] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        let created = setup_room(&state, &host).await;
        let sid = created.root_session.id;
        match busy {
            Busy::Room { parked } => {
                seed_checkpoint(&host, &sid, LoopPhase::PendingModel);
                set_active_turn(&state, &host, &created.room.id, &sid, "owned").await;
                let mut rt = load_session(&state, &host, &created.room.id, &sid)
                    .await
                    .unwrap();
                rt.value.active_turn.as_mut().unwrap().parked = parked;
                rt.save(&host).await.unwrap();
            }
            Busy::Loop => *host.loop_running.lock().unwrap() = true,
            Busy::Native => {
                seed_legacy_cli(&host, &sid, true);
                host.native_binding.lock().unwrap().as_mut().unwrap()["in_flight"] = json!(true);
            }
        }
        let response = clear_context(&state, &host, &sid).await;
        assert!(response.found && response.banner.is_none());
        assert!(response.error.unwrap().contains("active turn"));
        assert!(boundary(&host, &sid).is_none());
        assert!(host.clears.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn clear_rejects_closed_session_without_recording_intent() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let sid = created.root_session.id;
    let room = created.room.id;
    let mut tree = store::get_tree(&host, &room).await.unwrap().unwrap();
    tree.sessions.get_mut(&sid).unwrap().state = SessionState::Closed;
    store::put_tree(&host, &room, &tree).await.unwrap();
    let response = clear_context(&state, &host, &sid).await;
    assert!(response.found && response.banner.is_none());
    assert_eq!(
        response.error.as_deref(),
        Some("Cannot clear a closed session.")
    );
    assert!(boundary(&host, &sid).is_none());
    assert!(host.clears.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failure_to_persist_intent_never_calls_clear() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let sid = setup_room(&state, &host).await.root_session.id;
    *host.fail_put.lock().unwrap() = Some(store::NS_SESS.to_owned());
    let response = clear_context(&state, &host, &sid).await;
    assert_eq!(response.error.as_deref(), Some("injected kv_put failure"));
    assert!(boundary(&host, &sid).is_none());
    assert!(host.clears.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reconciliation_keeps_pending_cutoff_on_reset_or_final_write_failure() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let sid = setup_room(&state, &host).await.root_session.id;
    log(&host, &sid, 19, "old");
    *host.clear_failure.lock().unwrap() = Some(services::LOOP.to_owned());
    let response = clear_context(&state, &host, &sid).await;
    assert_eq!(
        response.error.as_deref(),
        Some("could not clear conversation")
    );
    let pending = Some(json!({"state": "pending", "seq": 19}));
    assert_eq!(boundary(&host, &sid), pending);
    assert_eq!(
        handoff_boundary::ensure(&host, &sid)
            .await
            .unwrap_err()
            .code,
        "reset_failed"
    );
    assert_eq!(boundary(&host, &sid), pending);
    log(&host, &sid, 21, "arrived while the clear was pending");
    *host.clear_failure.lock().unwrap() = None;
    *host.fail_put.lock().unwrap() = Some(store::NS_SESS.to_owned());
    assert_eq!(
        handoff_boundary::ensure(&host, &sid)
            .await
            .unwrap_err()
            .code,
        "put_failed"
    );
    assert_eq!(boundary(&host, &sid), pending);
    assert_eq!(handoff_boundary::ensure(&host, &sid).await.unwrap(), 19);
    assert_eq!(
        boundary(&host, &sid),
        Some(json!({"state": "applied", "seq": 19}))
    );
    assert!(host.turn_reqs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn registered_legacy_cli_checkpoint_resets_only_verified_native_owner_after_loop() {
    for known_owner in [false, true] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        let sid = setup_room(&state, &host).await.root_session.id;
        seed_legacy_cli(&host, &sid, known_owner);
        let response = clear_context(&state, &host, &sid).await;
        assert!(response.error.is_none(), "{:?}", response.error);
        let mut expected = vec![(services::LOOP.to_owned(), json!({"session_id": sid}))];
        if known_owner {
            expected.push((
                CLI.to_owned(),
                json!({
                    "session_id": sid, "provider_id": "cli", "account_id": "current-pin"
                }),
            ));
        }
        assert_eq!(*host.clears.lock().unwrap(), expected);
    }
}

fn seed_checkpoint(host: &FakeHost, sid: &str, phase: LoopPhase) {
    *host.handoff_checkpoint.lock().unwrap() = Some(
        decode(json!({
            "session_id": sid, "turn_id": 1, "step": 1, "max_steps": 10, "phase": phase, "messages": [],
            "model_config": {"provider": "cli", "model": "old", "account_id": "older-pin"}
        })).unwrap(),
    );
}

fn seed_legacy_cli(host: &FakeHost, sid: &str, known_owner: bool) {
    *host.account_providers.lock().unwrap() = decode(json!([
        {"id":"cli","name":"CLI","icon":"","service":CLI,"runtime_id":"cli"}
    ]))
    .unwrap();
    seed_checkpoint(
        host,
        sid,
        LoopPhase::Completed {
            answer: "old".to_owned(),
        },
    );
    if known_owner {
        *host.native_binding.lock().unwrap() = Some(json!({
            "owner": {"provider_id": "cli", "account_id": "current-pin", "native_session_id": "old-sid"},
            "unusable": false, "in_flight": false
        }));
    }
}

#[tokio::test]
async fn idle_pending_checkpoints_use_checked_clear_and_advance_the_cutoff() {
    for phase in [
        LoopPhase::PendingModel,
        LoopPhase::PendingExec {
            call_id: "old-call".to_owned(),
            code: String::new(),
            language: "sh".to_owned(),
            backend: ExecBackendHint::Isolate,
        },
    ] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        let sid = setup_room(&state, &host).await.root_session.id;
        seed_checkpoint(&host, &sid, phase);
        log(&host, &sid, 19, "old");
        let response = clear_context(&state, &host, &sid).await;
        assert!(response.found && response.banner.is_some() && response.error.is_none());
        assert_eq!(
            boundary(&host, &sid),
            Some(json!({"state": "applied", "seq": 19}))
        );
        assert_eq!(
            *host.clears.lock().unwrap(),
            [(services::LOOP.to_owned(), json!({"session_id": sid}))]
        );
    }
}

#[tokio::test]
async fn loop_busy_preserves_the_old_cutoff_but_native_busy_leaves_the_new_reset_pending() {
    for (busy, expected) in [(services::LOOP, "applied"), (CLI, "pending")] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        let sid = setup_room(&state, &host).await.root_session.id;
        seed_legacy_cli(&host, &sid, true);
        store::put_kv(
            &host,
            store::NS_SESS,
            &boundary_key(&sid),
            &json!({"state": "applied", "seq": 3}),
        )
        .await
        .unwrap();
        log(&host, &sid, 19, "old");
        *host.clear_busy.lock().unwrap() = Some(busy.to_owned());
        let response = clear_context(&state, &host, &sid).await;
        assert!(response.error.is_some());
        let seq = if busy == services::LOOP { 3 } else { 19 };
        assert_eq!(
            boundary(&host, &sid),
            Some(json!({"state": expected, "seq": seq}))
        );
        assert_eq!(
            host.clears.lock().unwrap().len(),
            if busy == services::LOOP { 1 } else { 2 }
        );
        *host.clear_busy.lock().unwrap() = None;
        assert_eq!(handoff_boundary::ensure(&host, &sid).await.unwrap(), seq);
        assert_eq!(
            boundary(&host, &sid),
            Some(json!({"state": "applied", "seq": seq}))
        );
    }
}
