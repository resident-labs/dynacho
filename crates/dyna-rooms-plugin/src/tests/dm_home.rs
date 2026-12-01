use dyna_room::types::Conversation;
use nacho_contracts::agent::{LoopPhase, TurnRes};

use super::*;

#[tokio::test]
async fn owner_dm_sets_dm_reply_home_and_final_reply_targets_dm() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let worker = start_child(&state, &host, &room_id, "worker", &created.root_session.id).await;
    let sid = worker.session.id;

    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id": &room_id, "session_id": &sid, "text": "private question"}),
    )
    .await
    .unwrap();

    let expected_home = Conversation::Dm {
        session: sid.clone(),
    };
    let feed = store::read_feed(&host, &room_id, 0, None).await.unwrap();
    let dm = feed
        .iter()
        .find(|e| e.post.text == "private question")
        .unwrap();
    assert_eq!(dm.post.home, expected_home);
    assert_eq!(dm.deliveries.len(), 1);
    assert_eq!(dm.deliveries[0].reply.home, expected_home);

    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "private answer".to_owned(),
        },
        steps_executed: 1,
    }));
    wake::wake_session(&state, &host, &room_id, &sid)
        .await
        .unwrap();

    let feed = store::read_feed(&host, &room_id, 0, None).await.unwrap();
    let reply = feed
        .iter()
        .find(|e| e.post.text == "private answer")
        .unwrap();
    assert_eq!(reply.from, Principal::session(&sid));
    assert_eq!(reply.post.home, expected_home);
    assert_eq!(reply.post.mentions, vec![Principal::Owner]);
}
