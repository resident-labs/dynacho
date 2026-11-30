use super::*;

use nacho_contracts::ui::{UiActionRes, UiNode, UiSurface};

async fn post_text(state: &RoomsState, host: &FakeHost, payload: Value) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.rooms.composer",
        "plugin_id": "dyna.rooms",
        "service": "service.dyna_rooms",
        "action_id": "rooms.post_text",
        "payload": payload,
    });
    decode(owner_call(state, host, "ui_action", req).await.unwrap()).unwrap()
}

fn select(host: &FakeHost, room_id: &str) {
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some(room_id.to_owned());
}

#[tokio::test]
async fn submitted_text_posts_to_the_active_room_as_the_owner() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    select(&host, room_id);
    let res = post_text(&state, &host, json!({ "text": "hello room" })).await;
    assert!(res.ok, "{:?}", res.message);
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let posted: Vec<_> = feed
        .iter()
        .filter(|e| e.post.text == "hello room")
        .collect();
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].from, Principal::Owner);
    assert_eq!(posted[0].surface, Surface::Feed);
}

#[tokio::test]
async fn empty_text_posts_nothing() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    select(&host, room_id);
    let before = store::read_feed(&host, room_id, 0, None)
        .await
        .unwrap()
        .len();
    let res = post_text(&state, &host, json!({ "text": "  " })).await;
    assert!(res.ok);
    let after = store::read_feed(&host, room_id, 0, None)
        .await
        .unwrap()
        .len();
    assert_eq!(before, after);
}

#[tokio::test]
async fn no_selected_room_is_a_failed_action() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let res = post_text(&state, &host, json!({ "text": "hello" })).await;
    assert!(!res.ok);
    assert!(res.message.is_some());
}

#[tokio::test]
async fn the_main_view_ends_with_a_composer_for_the_active_room() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    select(&host, &created.room.id);
    let value = owner_call(
        &state,
        &host,
        "render_ui",
        json!({ "slot": "dyna_rooms_main" }),
    )
    .await
    .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    let rendered = serde_json::to_string(&surface).unwrap();
    assert!(rendered.contains("rooms.post_text"));
    assert!(rendered.contains(&format!("dyna.rooms.composer.{}", created.room.id)));
    assert!(rendered.contains(&format!("Message {}", created.room.name)));
}

#[tokio::test]
async fn the_composer_sits_below_the_scroll_area() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    select(&host, &created.room.id);
    let value = owner_call(
        &state,
        &host,
        "render_ui",
        json!({ "slot": "dyna_rooms_main" }),
    )
    .await
    .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    let UiNode::Box { children, .. } = surface.root else {
        panic!("main view root is not a box");
    };
    let UiNode::Box { children, .. } = &children[0] else {
        panic!("first child is not the main column");
    };
    let UiNode::Scroll {
        id,
        children: scrolled,
        ..
    } = &children[1]
    else {
        panic!("second child is not the feed scroll");
    };
    assert_eq!(*id, format!("dyna.rooms.main-scroll.{}", created.room.id));
    assert!(
        !serde_json::to_string(scrolled)
            .unwrap()
            .contains("rooms.post_text")
    );
    let UiNode::Box {
        children: bottom, ..
    } = &children[2]
    else {
        panic!("last child is not the composer box");
    };
    assert!(matches!(bottom[0], UiNode::Composer { .. }));
    assert_eq!(children.len(), 3);
}
