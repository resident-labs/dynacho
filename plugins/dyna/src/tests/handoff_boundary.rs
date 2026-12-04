use nacho_contracts::commands::RunCommandRes;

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
async fn clear_cuts_selection_at_the_tail_but_exact_history_still_reads_old_inputs() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let sid = setup_room(&state, &host).await.root_session.id;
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
    let old = history::read(&host, &sid, json!({"action": "read", "seq": 41}))
        .await
        .unwrap();
    assert!(old.output.contains("private to old conversation"));

    let request: RunTurnReq = decode(json!({
        "session_id": sid, "prompt": "next request", "model_config": {"provider": "api", "model": "B"}
    })).unwrap();
    let seq = handoff_boundary::ensure(&host, &sid).await.unwrap();
    assert!(
        handoff_context::select(&host, &request, seq)
            .await
            .unwrap()
            .is_none()
    );
    log(&host, &sid, 44, "after the boundary");
    let inline = handoff_context::select(&host, &request, seq)
        .await
        .unwrap()
        .unwrap();
    assert!(inline.prompt.contains("after the boundary"));
    assert!(!inline.prompt.contains("private to old conversation"));
}

#[tokio::test]
async fn clear_rejects_busy_rooms_or_loop_without_recording_intent() {
    for rooms_busy in [true, false] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        let created = setup_room(&state, &host).await;
        let sid = created.root_session.id;
        if rooms_busy {
            set_active_turn(&state, &host, &created.room.id, &sid, "running").await;
        } else {
            *host.loop_running.lock().unwrap() = true;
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
        let service = "service.mock.cli";
        *host.account_providers.lock().unwrap() = decode(json!([
            {"id":"cli","name":"CLI","icon":"","service":service,"runtime_id":"cli"}
        ]))
        .unwrap();
        *host.handoff_checkpoint.lock().unwrap() = Some(
            decode(json!({
                "session_id": sid, "turn_id": 1, "step": 1, "max_steps": 10,
                "phase": LoopPhase::Completed { answer: "old".to_owned() }, "messages": [],
                "model_config": {"provider": "cli", "model": "old", "account_id": "older-pin"}
            }))
            .unwrap(),
        );
        if known_owner {
            *host.native_binding.lock().unwrap() = Some(json!({
                "owner": {"provider_id": "cli", "account_id": "current-pin", "native_session_id": "old-sid"},
                "unusable": false, "in_flight": false
            }));
        }
        let response = clear_context(&state, &host, &sid).await;
        assert!(response.error.is_none(), "{:?}", response.error);
        let mut expected = vec![(services::LOOP.to_owned(), json!({"session_id": sid}))];
        if known_owner {
            expected.push((
                service.to_owned(),
                json!({
                    "session_id": sid, "provider_id": "cli", "account_id": "current-pin"
                }),
            ));
        }
        assert_eq!(*host.clears.lock().unwrap(), expected);
    }
}
