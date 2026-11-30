use super::*;

use nacho_contracts::ui::{ScrollMode, UiNode, UiSurface};

async fn feed_rows(state: &RoomsState, host: &FakeHost) -> Vec<UiNode> {
    let value = owner_call(
        state,
        host,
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
        mode,
        children: rows,
        ..
    } = &children[1]
    else {
        panic!("second child is not the feed scroll");
    };
    assert_eq!(*mode, ScrollMode::VirtualizedTail);
    rows.clone()
}

async fn notice(state: &RoomsState, host: &FakeHost, room_id: &str, text: &str) {
    let _ = link_call(
        state,
        host,
        "post_notice",
        json!({"room_id": room_id, "text": text}),
    )
    .await
    .unwrap();
}

async fn head(host: &FakeHost, room_id: &str) -> u64 {
    store::read_feed(host, room_id, 0, None)
        .await
        .unwrap()
        .last()
        .unwrap()
        .seq
}

#[tokio::test]
async fn the_feed_scroll_holds_one_row_per_entry_and_no_sessions_tree() {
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
        notice(&state, &host, room_id, text).await;
    }
    let rows = feed_rows(&state, &host).await;
    assert_eq!(rows.len(), before + 3);
    assert!(rows.iter().all(|row| matches!(row, UiNode::Row { .. })));
}

#[tokio::test]
async fn the_feed_window_moves_in_steps_and_a_post_only_appends() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some(room_id.clone());
    for n in 0..120 {
        notice(&state, &host, room_id, &format!("post-{n:03}")).await;
    }
    while head(&host, room_id).await.saturating_sub(49) % 50 == 0 {
        notice(&state, &host, room_id, "filler").await;
    }
    let first_head = head(&host, room_id).await;
    let tail = first_head.saturating_sub(50) / 50 * 50;
    assert_eq!(tail % 50, 0);
    let rows = feed_rows(&state, &host).await;
    assert_eq!(rows.len() as u64, first_head - tail);
    assert!(rows.len() >= 50 && rows.len() < 100);
    let entries = store::read_feed(&host, room_id, tail, Some(1))
        .await
        .unwrap();
    let first_text = entries[0].post.text.clone();
    assert!(
        serde_json::to_string(&rows[0])
            .unwrap()
            .contains(&first_text)
    );

    notice(&state, &host, room_id, "one more").await;
    let next = feed_rows(&state, &host).await;
    assert_eq!(next.len(), rows.len() + 1);
    assert_eq!(next[..rows.len()], rows[..]);
}
