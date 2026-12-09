use super::*;

async fn started_worker(state: &RoomsState, host: &FakeHost, room_id: &str, root: &str) -> String {
    let worker: StartSessionRes = decode(
        link_call(
            state,
            host,
            "start_session",
            json!({"room_id": room_id, "name": "worker", "parent": root, "profile": "test", "brief": "private brief", "step_budget": 1}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    worker.session.id
}

fn turn(sid: &str, step: u32, phase: LoopPhase) -> Result<TurnRes, HostError> {
    Ok(TurnRes {
        session_id: sid.to_owned(),
        turn_id: 1,
        step,
        phase,
        steps_executed: 1,
    })
}

async fn woke_notices(host: &FakeHost, room_id: &str) -> Vec<FeedEntry> {
    store::read_feed(host, room_id, 0, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.from == Principal::Engine && e.post.text.ends_with(" woke."))
        .collect()
}

#[tokio::test]
async fn an_accepted_initial_dispatch_posts_one_muted_notice_across_slices() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let sid = started_worker(&state, &host, room_id, &created.root_session.id).await;
    host.turn_results.lock().unwrap().push_back(turn(&sid, 1, LoopPhase::PendingModel));
    host.turn_results
        .lock()
        .unwrap()
        .push_back(turn(&sid, 2, LoopPhase::Completed { answer: "done".to_owned() }));

    wake::wake_session(&state, &host, room_id, &sid).await.unwrap();
    let found = woke_notices(&host, room_id).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].post.text, "worker woke.");
    assert!(found[0].deliveries.iter().all(|d| !d.wake));
    assert!(found[0].post.mentions.is_empty());

    wake::wake_session(&state, &host, room_id, &sid).await.unwrap();
    assert_eq!(woke_notices(&host, room_id).await.len(), 1);
}

#[tokio::test]
async fn a_refused_initial_dispatch_posts_no_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let sid = started_worker(&state, &host, room_id, &created.root_session.id).await;
    host.turn_results
        .lock()
        .unwrap()
        .push_back(Err(HostError::new("unavailable", "runtime refused")));

    wake::wake_session(&state, &host, room_id, &sid).await.unwrap();
    assert!(woke_notices(&host, room_id).await.is_empty());
}

#[tokio::test]
async fn a_paused_session_posts_no_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let sid = started_worker(&state, &host, room_id, &created.root_session.id).await;
    link_call(
        &state,
        &host,
        "set_session_paused",
        json!({"room_id": room_id, "session_id": &sid, "paused": true}),
    )
    .await
    .unwrap();

    wake::wake_session(&state, &host, room_id, &sid).await.unwrap();
    assert!(woke_notices(&host, room_id).await.is_empty());
    assert!(host.turn_reqs.lock().unwrap().is_empty());
}
