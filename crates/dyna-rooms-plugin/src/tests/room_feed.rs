use super::*;

use nacho_contracts::ui::{SurfaceBg, UiNode, UiTone};

use super::feed_tail::feed_rows;

async fn session_post(state: &RoomsState, host: &FakeHost, room_id: &str, from: &str, text: &str) {
    let input = PostInput {
        room_id: room_id.to_owned(),
        from: Principal::session(from),
        surface: Surface::Feed,
        req: PostReq {
            text: text.to_owned(),
            mentions: Vec::new(),
            reply_to: String::new(),
            end_turn: false,
        },
    };
    ops::post_message(state, host, input).await.unwrap();
}

fn row_with(rows: &[UiNode], text: &str) -> (UiNode, String) {
    rows.iter()
        .map(|row| (row.clone(), serde_json::to_string(row).unwrap()))
        .find(|(_, json)| json.contains(text))
        .unwrap_or_else(|| panic!("no row holds {text}"))
}

#[tokio::test]
async fn an_owner_post_is_a_user_bubble() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "hi from aria"}),
    )
    .await
    .unwrap();
    let (_, json) = row_with(&feed_rows(&state, &host).await, "hi from aria");
    let bubble = serde_json::to_string(&SurfaceBg::UserBubble).unwrap();
    assert!(json.contains(&bubble));
    assert!(json.contains("Copy message"));
}

#[tokio::test]
async fn consecutive_session_posts_are_markdown_under_one_name() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root = &created.root_session;
    let lead = start_child(&state, &host, room_id, "planner-two", &root.id).await;
    host.set_selection(Some(room_id.as_str()), None);
    session_post(&state, &host, room_id, &root.id, "first **point**").await;
    session_post(&state, &host, room_id, &root.id, "second point").await;
    session_post(&state, &host, room_id, &lead.session.id, "from the lead").await;
    let rows = feed_rows(&state, &host).await;

    let (_, run) = row_with(&rows, "first **point**");
    assert!(run.contains("second point"));
    assert!(!run.contains("from the lead"));
    assert_eq!(run.matches("\"type\":\"markdown\"").count(), 2);
    assert_eq!(run.matches(&format!("\"{}\"", root.name)).count(), 1);
    assert!(run.contains("Copy response"));

    let (_, other) = row_with(&rows, "from the lead");
    assert!(other.contains("\"planner-two\""));
}

#[tokio::test]
async fn an_engine_post_is_a_muted_line() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    let _ = link_call(
        &state,
        &host,
        "post_notice",
        json!({"room_id": room_id, "text": "room notice"}),
    )
    .await
    .unwrap();
    let (row, _) = row_with(&feed_rows(&state, &host).await, "room notice");
    assert!(matches!(
        row,
        UiNode::RichText {
            tone: UiTone::Muted,
            ..
        }
    ));
}

#[tokio::test]
async fn a_long_post_is_not_cut() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    let text = "é".repeat(2000);
    session_post(&state, &host, room_id, &created.root_session.id, &text).await;
    let (_, json) = row_with(&feed_rows(&state, &host).await, &"é".repeat(100));
    assert!(json.contains(&text));
    assert!(!json.contains('…'));
}
