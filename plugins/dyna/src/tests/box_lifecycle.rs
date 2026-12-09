use dyna_machines_contracts::{BoxLifecycle, BoxLifecycleEvent};
use dyna_room::types::{Principal, Surface};

use super::*;
use crate::box_lifecycle::on_box_lifecycle;

async fn box_notices(host: &FakeHost, room: &str) -> Vec<crate::models::FeedEntry> {
    store::read_feed(host, room, 0, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.post.text.contains(" box "))
        .collect()
}

fn event(session_id: &str, change: BoxLifecycle) -> Value {
    serde_json::to_value(BoxLifecycleEvent {
        session_id: session_id.to_owned(),
        change,
    })
    .unwrap()
}

#[tokio::test]
async fn start_and_stop_post_one_muted_untargeted_line_each() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    host.wakes.lock().unwrap().clear();

    on_box_lifecycle(&state, &host, event(sid, BoxLifecycle::Started))
        .await
        .unwrap();
    on_box_lifecycle(&state, &host, event(sid, BoxLifecycle::Stopped))
        .await
        .unwrap();

    let notices = box_notices(&host, room).await;
    let name = &created.root_session.name;
    let texts: Vec<_> = notices.iter().map(|n| n.post.text.clone()).collect();
    assert_eq!(texts, [format!("{name} box started."), format!("{name} box stopped.")]);
    for notice in &notices {
        assert_eq!(notice.from, Principal::Engine);
        assert_eq!(notice.surface, Surface::Engine);
        assert!(notice.deliveries.is_empty() && !notice.end_turn);
        assert!(notice.post.mentions.is_empty());
        assert!(!notice.post.text.contains(sid.as_str()));
    }
    assert!(host.wakes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_closed_or_malformed_events_post_nothing() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room = &created.room.id;

    on_box_lifecycle(&state, &host, event("missing", BoxLifecycle::Started))
        .await
        .unwrap();
    assert!(
        on_box_lifecycle(&state, &host, json!({ "session_id": created.root_session.id }))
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

    on_box_lifecycle(&state, &host, event(&child_id, BoxLifecycle::Stopped))
        .await
        .unwrap();
    assert!(box_notices(&host, room).await.is_empty());
}
