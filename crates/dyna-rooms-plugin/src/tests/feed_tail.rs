use super::*;

use nacho_contracts::ui::{ScrollMode, UiNode, UiSurface};

#[tokio::test]
async fn the_scroll_follows_the_tail_with_one_child_per_feed_entry() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some(room_id.clone());
    let before = store::read_feed(&host, room_id, 0, None)
        .await
        .unwrap()
        .len();
    for text in ["one", "two", "three"] {
        let _ = link_call(
            &state,
            &host,
            "post_notice",
            json!({"room_id": room_id, "text": text}),
        )
        .await
        .unwrap();
    }
    let entries = store::read_feed(&host, room_id, 0, None)
        .await
        .unwrap()
        .len();
    assert_eq!(entries, before + 3);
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
    let UiNode::Scroll {
        mode,
        children: rows,
        ..
    } = &children[1]
    else {
        panic!("second child is not the scroll area");
    };
    assert_eq!(*mode, ScrollMode::VirtualizedTail);
    assert_eq!(rows.len(), 1 + entries);
    assert!(matches!(rows[0], UiNode::Column { .. }));
    assert!(
        rows[1..]
            .iter()
            .all(|row| matches!(row, UiNode::Row { .. }))
    );
}
