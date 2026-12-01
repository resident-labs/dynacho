use nacho_contracts::ui::UiSurface;
use serde_json::json;

use super::*;
use crate::ui_home;

async fn render_home_card(host: &FakeHost) -> UiSurface {
    decode(
        owner_call(host, "render_ui", json!({ "slot": ui_home::SLOT }))
            .await
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn home_card_shows_empty_row_when_no_rooms_exist() {
    let host = FakeHost::default();
    let surface = render_home_card(&host).await;
    assert_eq!(surface.id, ui_home::PROVIDER_ID);
    assert_eq!(surface.priority, 0);
    let rendered = serde_json::to_string(&surface).unwrap();
    assert!(rendered.contains("ROOMS"));
    assert!(rendered.contains("No rooms yet"));
    assert!(!rendered.contains("ui.select_room"));
}

#[tokio::test]
async fn home_card_lists_active_rooms_with_counts_and_skips_paused_rooms() {
    let host = FakeHost::default();
    let dyna = setup_room(&host).await;
    let _child = start_child(&host, &dyna.room.id, "worker", &dyna.root_session.id).await;
    let work: CreateRoomRes = decode(
        owner_call(
            &host,
            "create_room",
            json!({"name": "work", "root_profile": "test"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    hold_wakes(&host, &work.room.id, &work.root_session.id).await;

    let rendered = serde_json::to_string(&render_home_card(&host).await).unwrap();
    assert_eq!(rendered.matches("ui.select_room").count(), 2);
    assert!(rendered.contains("\"service\":\"service.dyna_ui\""));
    assert!(rendered.contains("\"value\":\"2 sessions\",\"size\":\"xs\",\"tone\":\"muted\""));
    assert!(rendered.contains("\"value\":\"1 session\",\"size\":\"xs\",\"tone\":\"muted\""));

    owner_call(
        &host,
        "owner_set_paused",
        json!({ "room_id": work.room.id, "paused": true }),
    )
    .await
    .unwrap();
    let after_pause = serde_json::to_string(&render_home_card(&host).await).unwrap();
    assert!(after_pause.contains(&format!("dyna.rooms-ui.home.room.{}", dyna.room.id)));
    assert!(!after_pause.contains(&format!("dyna.rooms-ui.home.room.{}", work.room.id)));
}

#[test]
fn the_session_count_is_singular_for_one() {
    assert_eq!(ui_home::session_count_label(0), "0 sessions");
    assert_eq!(ui_home::session_count_label(1), "1 session");
    assert_eq!(ui_home::session_count_label(2), "2 sessions");
}
