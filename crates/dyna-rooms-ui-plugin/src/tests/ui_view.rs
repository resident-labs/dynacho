use super::*;

use nacho_contracts::ui::{UiNode, UiSurface};

async fn render_main(host: &FakeHost, slot: &str) -> Result<Value, HostError> {
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    api::dispatch(&host.ui_state, host, meta, json!({ "slot": slot })).await
}

#[tokio::test]
async fn main_view_renders_header_feed_and_one_row_per_session() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let _child = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), None);
    let _ = link_call(&host, "post_notice", json!({"room_id": room_id, "text": "hello feed"}))
        .await
        .unwrap();

    let surface: UiSurface = decode(render_main(&host, "dyna_rooms_main").await.unwrap()).unwrap();
    assert_eq!(surface.id, "dyna.rooms.main-view");
    let rendered = serde_json::to_string(&surface).unwrap();
    assert!(rendered.contains("hello feed"));
    assert!(!rendered.contains("rooms.set_paused"));
    assert!(!rendered.contains("ui.select_session"));
}

#[tokio::test]
async fn main_view_without_a_feed_head_reads_the_feed_from_the_start() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    let _ = link_call(&host, "post_notice", json!({"room_id": room_id, "text": "hello feed"}))
        .await
        .unwrap();
    drop_feed_head(&host, room_id).await;

    let surface: UiSurface = decode(render_main(&host, "dyna_rooms_main").await.unwrap()).unwrap();
    assert!(serde_json::to_string(&surface).unwrap().contains("hello feed"));
}

#[tokio::test]
async fn main_view_rejects_an_unknown_slot() {
    let host = FakeHost::default();
    let err = render_main(&host, "nope").await.unwrap_err();
    assert_eq!(err.code, "unknown_slot");
}

#[tokio::test]
async fn main_view_header_is_the_room_name_alone() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    let surface: UiSurface = decode(render_main(&host, "dyna_rooms_main").await.unwrap()).unwrap();
    let UiNode::Box { children, .. } = surface.root else {
        panic!("main view root is not a box");
    };
    let header = serde_json::to_string(&children[0]).unwrap();
    assert!(header.contains(&created.room.name));
    assert!(!header.contains("Active"));
    assert!(!header.contains(&format!("dyna.rooms.toggle_pause.{room_id}")));
    assert!(!header.contains("rooms.set_paused"));
}
