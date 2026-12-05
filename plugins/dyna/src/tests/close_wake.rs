use crate::manifest::TOPIC_WORKSPACE_PREPARE;

use super::*;

#[tokio::test]
async fn a_close_during_workspace_preparation_stops_the_wake() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    *host.sandbox_instance_id.lock().unwrap() = Some("box-1".to_owned());
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "demo", "root_profile": "haiku", "runtime": "incus-a" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let room_id = created.room.id.clone();
    let worker = start_child(&state, &host, &room_id, "worker", &created.root_session.id).await;
    let worker_id = worker.session.id.clone();
    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({ "room_id": &room_id, "text": "go", "mentions": ["@worker"] }),
    )
    .await
    .unwrap();
    host.turn_results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Ok(TurnRes {
            session_id: worker_id.clone(),
            turn_id: 1,
            step: 1,
            phase: LoopPhase::Completed {
                answer: "ok".to_owned(),
            },
            steps_executed: 1,
        }));

    let barrier = host.barrier(&format!("topic:{TOPIC_WORKSPACE_PREPARE}"));
    let wake = wake::wake_session(&state, &host, &room_id, &worker_id);
    let (wake_res, ()) = tokio::join!(wake, async {
        barrier.entered.notified().await;
        let rt = load_session(&state, &host, &room_id, &worker_id)
            .await
            .unwrap()
            .value;
        assert!(
            rt.active_turn.is_some(),
            "the wake should claim its turn before preparing the workspace"
        );
        let closed = owner_call(
            &state,
            &host,
            "owner_close_session",
            json!({ "room_id": &room_id, "session_id": &worker_id }),
        )
        .await;
        assert!(closed.is_ok(), "close failed: {closed:?}");
        barrier.release.notify_one();
    });

    wake_res.unwrap();
    assert!(
        host.turn_reqs.lock().unwrap().is_empty(),
        "the wake dispatched run_turn after the session closed"
    );
    assert!(host.resume_reqs.lock().unwrap().is_empty());
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 1);
}
