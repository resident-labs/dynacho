use dyna_room::types::{Principal, Surface};

use super::*;
use crate::compaction::{on_post_compact, on_prompt_updated};

async fn engine_notices(host: &FakeHost, room: &str) -> Vec<crate::models::FeedEntry> {
    store::read_feed(host, room, 0, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.post.text.ends_with("compacted its context."))
        .collect()
}

#[tokio::test]
async fn completed_compaction_posts_one_quiet_notice_per_event_without_wakes() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    host.wakes.lock().unwrap().clear();

    let event = json!({ "session_id": sid, "turn_id": 1, "summary": "secret", "prompt": "secret" });
    on_post_compact(&state, &host, event.clone()).await.unwrap();
    on_post_compact(&state, &host, event).await.unwrap();

    let notices = engine_notices(&host, room).await;
    assert_eq!(notices.len(), 2);
    for notice in &notices {
        assert_eq!(notice.from, Principal::Engine);
        assert_eq!(notice.surface, Surface::Engine);
        assert!(notice.deliveries.is_empty() && !notice.end_turn);
        assert!(notice.post.mentions.is_empty());
        assert!(!notice.post.text.contains("secret"));
    }
    assert!(host.wakes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_closed_or_malformed_compaction_events_post_nothing() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);

    on_post_compact(&state, &host, json!({ "session_id": "missing" }))
        .await
        .unwrap();
    assert!(
        on_post_compact(&state, &host, json!({ "turn_id": 1 }))
            .await
            .is_err()
    );

    let child = api::dispatch(
        &state,
        &host,
        CallMeta {
            service: SERVICE,
            method: "owner_start_session",
        },
        json!({
            "room_id": room, "name": "worker", "profile": "test",
            "goal": "g", "done_when": "d", "brief": "b"
        }),
    )
    .await
    .unwrap();
    let child_id = child["session"]["id"].as_str().unwrap().to_owned();
    api::dispatch(
        &state,
        &host,
        CallMeta {
            service: SERVICE,
            method: "owner_close_session",
        },
        json!({ "room_id": room, "session_id": child_id }),
    )
    .await
    .unwrap();

    on_post_compact(&state, &host, json!({ "session_id": child_id }))
        .await
        .unwrap();
    assert!(engine_notices(&host, room).await.is_empty());
    on_post_compact(&state, &host, json!({ "session_id": root }))
        .await
        .unwrap();
    assert_eq!(engine_notices(&host, room).await.len(), 1);
}

#[tokio::test]
async fn a_prompt_update_posts_one_generic_quiet_notice_without_wakes() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    host.wakes.lock().unwrap().clear();

    on_prompt_updated(&state, &host, json!({ "session_id": sid, "diff": "secret" }))
        .await
        .unwrap();
    on_prompt_updated(&state, &host, json!({ "session_id": "missing" }))
        .await
        .unwrap();
    assert!(on_prompt_updated(&state, &host, json!({})).await.is_err());

    let notices: Vec<_> = store::read_feed(&host, room, 0, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.from == Principal::Engine && entry.post.text.ends_with("prompt update."))
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].post.text,
        format!("{} received a prompt update.", created.root_session.name)
    );
    assert!(notices[0].deliveries.is_empty() && !notices[0].end_turn);
    assert!(notices[0].post.mentions.is_empty());
    assert!(host.wakes.lock().unwrap().is_empty());
}
