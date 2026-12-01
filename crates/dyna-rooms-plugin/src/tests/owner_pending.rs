use super::*;

use crate::models::FeedEntry;

async fn pending(state: &RoomsState, host: &FakeHost, room_id: &str, session_id: &str) -> Vec<String> {
    let input = json!({"room_id": room_id, "session_id": session_id});
    let entries: Vec<FeedEntry> =
        decode(owner_call(state, host, "owner_pending", input).await.unwrap()).unwrap();
    entries.into_iter().map(|e| e.post.text).collect()
}

#[tokio::test]
async fn owner_pending_lists_the_owner_posts_a_session_has_not_read() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let lead_id = &lead.session.id;
    let dm = json!({"room_id": room_id, "session_id": lead_id, "text": "look here"});
    let _ = owner_call(&state, &host, "owner_dm", dm).await.unwrap();
    let feed = json!({"room_id": room_id, "text": "for root"});
    let _ = owner_call(&state, &host, "owner_post", feed).await.unwrap();

    assert_eq!(pending(&state, &host, room_id, lead_id).await, vec!["look here".to_owned()]);
    assert!(
        !pending(&state, &host, room_id, &created.root_session.id)
            .await
            .contains(&"look here".to_owned())
    );
}

#[tokio::test]
async fn owner_pending_drops_a_post_once_the_session_has_read_it() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let lead_id = &lead.session.id;
    let dm = json!({"room_id": room_id, "session_id": lead_id, "text": "read me"});
    let posted: PostRes = decode(owner_call(&state, &host, "owner_dm", dm).await.unwrap()).unwrap();
    let mut rt = load_session(&state, &host, room_id, lead_id).await.unwrap();
    rt.value.watermark = posted.seq;
    rt.value.open_deliveries.clear();
    rt.save(&host).await.unwrap();
    drop(rt);

    assert!(pending(&state, &host, room_id, lead_id).await.is_empty());
}
