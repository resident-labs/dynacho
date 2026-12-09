use super::*;

fn completed(sid: &str) -> Result<TurnRes, HostError> {
    Ok(TurnRes {
        session_id: sid.to_owned(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "done".to_owned(),
        },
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
async fn a_fresh_start_posts_one_muted_notice_and_a_resume_posts_none() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id": room, "session_id": sid, "text": "wake me"}),
    )
    .await
    .unwrap();
    host.turn_results.lock().unwrap().push_back(completed(sid));
    wake::wake_session(&state, &host, room, sid).await.unwrap();

    let found = woke_notices(&host, room).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].post.text, format!("{} woke.", created.root_session.name));
    assert!(found[0].post.mentions.is_empty());
    assert!(found[0].deliveries.iter().all(|d| !d.wake));

    set_active_turn(&state, &host, room, sid, "parked").await;
    let mut rt = load_session(&state, &host, room, sid).await.unwrap();
    rt.value.active_turn.as_mut().unwrap().parked = true;
    rt.save(&host).await.unwrap();
    drop(rt);
    host.turn_results.lock().unwrap().push_back(completed(sid));
    wake::wake_session(&state, &host, room, sid).await.unwrap();

    assert_eq!(host.resume_reqs.lock().unwrap().len(), 1);
    assert_eq!(woke_notices(&host, room).await.len(), 1);
}
