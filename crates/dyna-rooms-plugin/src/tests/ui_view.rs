use super::*;

use nacho_contracts::ui::UiSurface;

use crate::store::NS_INDEX;

async fn render_main(state: &RoomsState, host: &FakeHost, slot: &str) -> Result<Value, HostError> {
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    api::dispatch(state, host, meta, json!({ "slot": slot })).await
}

#[tokio::test]
async fn main_view_renders_header_feed_and_one_row_per_session() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let _child = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some(room_id.clone());
    let _ = link_call(&state, &host, "post_notice", json!({"room_id": room_id, "text": "hello feed"}))
        .await
        .unwrap();

    let surface: UiSurface = decode(render_main(&state, &host, "dyna_rooms_main").await.unwrap()).unwrap();
    assert_eq!(surface.id, "dyna.rooms.main-view");
    let rendered = serde_json::to_string(&surface).unwrap();
    assert!(rendered.contains("hello feed"));
    assert!(rendered.contains("rooms.set_paused"));
    assert_eq!(rendered.matches("ui.select_session").count(), 2);
}

#[tokio::test]
async fn main_view_without_a_feed_head_shows_no_feed() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some(room_id.clone());
    let _ = link_call(&state, &host, "post_notice", json!({"room_id": room_id, "text": "hello feed"}))
        .await
        .unwrap();
    store::del_kv(&host, NS_INDEX, &store::feed_head_key(room_id)).await.unwrap();

    let surface: UiSurface = decode(render_main(&state, &host, "dyna_rooms_main").await.unwrap()).unwrap();
    assert!(!serde_json::to_string(&surface).unwrap().contains("hello feed"));
}

#[tokio::test]
async fn main_view_rejects_an_unknown_slot() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let err = render_main(&state, &host, "nope").await.unwrap_err();
    assert_eq!(err.code, "unknown_slot");
}

#[tokio::test]
async fn a_post_writes_the_feed_head() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let res: PostRes = decode(
        link_call(&state, &host, "post_notice", json!({"room_id": room_id, "text": "x"}))
            .await
            .unwrap(),
    )
    .unwrap();
    let head: Option<u64> = store::get_kv(&host, NS_INDEX, &store::feed_head_key(room_id))
        .await
        .unwrap();
    assert_eq!(head, Some(res.seq));
}

#[tokio::test]
async fn main_view_shortens_a_long_post() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some(room_id.clone());
    let text = "é".repeat(1000);
    let _ = link_call(&state, &host, "post_notice", json!({"room_id": room_id, "text": text}))
        .await
        .unwrap();

    let surface: UiSurface = decode(render_main(&state, &host, "dyna_rooms_main").await.unwrap()).unwrap();
    let rendered = serde_json::to_string(&surface).unwrap();
    assert!(rendered.contains(&format!("{}…", "é".repeat(300))));
    assert!(!rendered.contains(&"é".repeat(301)));
}
