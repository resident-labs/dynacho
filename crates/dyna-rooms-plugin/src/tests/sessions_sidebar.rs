use super::*;

use nacho_contracts::ui::{Axis, UiActionRes, UiNode, UiSurface};

async fn new_session(state: &RoomsState, host: &FakeHost, payload: Value) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.rooms.new-session",
        "plugin_id": "dyna.rooms",
        "service": "service.dyna_rooms",
        "action_id": "rooms.new_session",
        "payload": payload,
    });
    decode(owner_call(state, host, "ui_action", req).await.unwrap()).unwrap()
}

async fn sessions(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
) -> Vec<crate::ops::SessionSummary> {
    let list: ListSessionsRes = decode(
        owner_call(state, host, "list_sessions", json!({"room_id": room_id}))
            .await
            .unwrap(),
    )
    .unwrap();
    list.sessions
}

fn select(host: &FakeHost, room_id: &str, session_id: Option<&str>) {
    host.set_selection(Some(room_id), session_id);
}

async fn render_sidebar(state: &RoomsState, host: &FakeHost) -> UiNode {
    let value = owner_call(state, host, "render_ui", json!({ "slot": "dyna.sessions" }))
        .await
        .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    surface.root
}

#[tokio::test]
async fn the_sidebar_has_a_top_bar_the_input_and_a_card_per_open_session() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    select(&host, room_id, None);
    let UiNode::Box { style, children } = render_sidebar(&state, &host).await else {
        panic!("root is not a box");
    };
    assert_eq!(style.axis, Axis::Vertical);
    assert_eq!(children.len(), 3);
    let bar = serde_json::to_string(&children[0]).unwrap();
    assert!(bar.contains(&created.room.name));
    let UiNode::Box {
        children: input, ..
    } = &children[1]
    else {
        panic!("second child is not the input box");
    };
    let UiNode::TextInput {
        placeholder,
        submit_action,
        field_id,
        ..
    } = &input[0]
    else {
        panic!("second child does not hold the input");
    };
    assert_eq!(placeholder, "New session");
    assert_eq!(submit_action.as_deref(), Some("rooms.new_session"));
    assert_eq!(*field_id, format!("dyna.rooms.new-session.{room_id}"));
    let UiNode::Scroll {
        children: cards, ..
    } = &children[2]
    else {
        panic!("third child is not the scroll");
    };
    assert_eq!(cards.len(), 2);
    let rendered = serde_json::to_string(&cards).unwrap();
    assert_eq!(rendered.matches("ui.select_session").count(), 2);
    let root_name = format!("\"value\":\"{}\"", created.root_session.name);
    assert_eq!(rendered.matches(&root_name).count(), 1);
    assert!(rendered.contains("\"Copy session ID\""));
    assert!(rendered.contains("client.clipboard"));
    assert!(!rendered.contains("child session"));
    assert!(!rendered.contains("Working"));
}

fn card_rows(card: &UiNode) -> &[UiNode] {
    let clickable = match card {
        UiNode::Row { children, .. } => &children[1],
        other => other,
    };
    let UiNode::Clickable { children, .. } = clickable else {
        panic!("card is not clickable");
    };
    children
}

#[tokio::test]
async fn each_card_shows_its_own_busy_state_and_its_busy_children() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    set_active_turn(&state, &host, room_id, &lead.session.id, "turn_1").await;
    select(&host, room_id, None);
    let UiNode::Box { children, .. } = render_sidebar(&state, &host).await else {
        panic!("root is not a box");
    };
    let UiNode::Scroll {
        children: cards, ..
    } = &children[2]
    else {
        panic!("third child is not the scroll");
    };
    assert_eq!(cards.len(), 2);
    let root = card_rows(&cards[0]);
    let child = card_rows(&cards[1]);
    assert_eq!(root.len(), 2);
    let top = serde_json::to_string(&root[0]).unwrap();
    assert!(top.contains(&created.root_session.name));
    assert!(!top.contains("Working"));
    assert!(!top.contains("circle"));
    let line = serde_json::to_string(&root[1]).unwrap();
    assert!(!line.contains("idle"));
    assert!(line.contains("\"1 child session working\""));
    let top = serde_json::to_string(&child[0]).unwrap();
    assert!(top.contains("lead"));
    assert!(top.contains("Working"));
    assert!(top.contains("circle"));
    assert!(!top.contains("spinner"));
    assert_eq!(child.len(), 1);
}

#[tokio::test]
async fn a_long_name_ends_with_an_ellipsis_inside_its_width() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let long = "a-session-with-a-very-long-name-of-thirty";
    let idle = start_child(&state, &host, room_id, long, &created.root_session.id).await;
    let nested = start_child(
        &state,
        &host,
        room_id,
        "nested-busy-name-with-forty-chars",
        &idle.session.id,
    )
    .await;
    set_active_turn(&state, &host, room_id, &nested.session.id, "turn_1").await;
    select(&host, room_id, None);
    let cards = render_sidebar(&state, &host).await;
    let idle_top = serde_json::to_string(&card_rows_nth(&cards, 1)[0]).unwrap();
    assert!(
        idle_top.contains("a-session-with-a-very-long-name-of…"),
        "{idle_top}"
    );
    let nested_top = serde_json::to_string(&card_rows_nth(&cards, 2)[0]).unwrap();
    assert!(nested_top.contains("nested-busy-name-wi…"), "{nested_top}");
}

fn card_rows_nth(root: &UiNode, n: usize) -> &[UiNode] {
    let UiNode::Box { children, .. } = root else {
        panic!("root is not a box");
    };
    let UiNode::Scroll {
        children: cards, ..
    } = &children[2]
    else {
        panic!("third child is not the scroll");
    };
    let UiNode::Row { children, .. } = &cards[n] else {
        panic!("card {n} is not in an indent row");
    };
    card_rows(&children[1])
}

#[tokio::test]
async fn the_sidebar_renders_without_calling_dyna_ui() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    select(&host, &created.room.id, None);
    let err = host
        .handle("service.dyna_ui", "get_selection", Value::Null)
        .unwrap_err();
    assert_eq!(err.code, "service_not_found");
    let UiNode::Box { children, .. } = render_sidebar(&state, &host).await else {
        panic!("root is not a box");
    };
    let UiNode::Scroll {
        children: cards, ..
    } = &children[2]
    else {
        panic!("third child is not the scroll");
    };
    assert_eq!(cards.len(), 1);
}

#[tokio::test]
async fn the_main_view_no_longer_lists_sessions() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    select(&host, &created.room.id, None);
    let value = owner_call(
        &state,
        &host,
        "render_ui",
        json!({ "slot": "dyna_rooms_main" }),
    )
    .await
    .unwrap();
    let main = serde_json::to_string(&decode::<UiSurface>(value).unwrap()).unwrap();
    assert!(!main.contains("ui.select_session"));
}

#[tokio::test]
async fn no_selected_room_fails_the_sidebar_render() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let err = owner_call(
        &state,
        &host,
        "render_ui",
        json!({ "slot": "dyna.sessions" }),
    )
    .await;
    assert_eq!(err.unwrap_err().code, "no_room");
}

#[tokio::test]
async fn a_typed_name_starts_a_session_under_the_selected_parent() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    select(&host, room_id, Some(&lead.session.id));
    let res = new_session(
        &state,
        &host,
        json!({ "text": " worker ", "value": " worker " }),
    )
    .await;
    assert!(res.ok, "{:?}", res.message);
    let listed = sessions(&state, &host, room_id).await;
    let worker = listed.iter().find(|s| s.session.name == "worker").unwrap();
    assert_eq!(
        worker.session.parent.as_deref(),
        Some(lead.session.id.as_str())
    );

    select(&host, room_id, None);
    let res = new_session(&state, &host, json!({ "text": "top" })).await;
    assert!(res.ok, "{:?}", res.message);
    let listed = sessions(&state, &host, room_id).await;
    let top = listed.iter().find(|s| s.session.name == "top").unwrap();
    assert_eq!(
        top.session.parent.as_deref(),
        Some(created.root_session.id.as_str())
    );
}

#[tokio::test]
async fn a_closed_selected_session_gives_a_session_under_the_root() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let _ = owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({"room_id": room_id, "session_id": &lead.session.id}),
    )
    .await
    .unwrap();
    select(&host, room_id, Some(&lead.session.id));
    let res = new_session(&state, &host, json!({ "text": "fresh" })).await;
    assert!(res.ok, "{:?}", res.message);
    let listed = sessions(&state, &host, room_id).await;
    let fresh = listed.iter().find(|s| s.session.name == "fresh").unwrap();
    assert_eq!(
        fresh.session.parent.as_deref(),
        Some(created.root_session.id.as_str())
    );
}

#[tokio::test]
async fn blank_text_starts_nothing() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    select(&host, room_id, None);
    let before = sessions(&state, &host, room_id).await.len();
    let res = new_session(&state, &host, json!({ "text": "   " })).await;
    assert!(res.ok);
    assert_eq!(sessions(&state, &host, room_id).await.len(), before);
}

#[tokio::test]
async fn no_selected_room_is_a_failed_action() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let res = new_session(&state, &host, json!({ "text": "worker" })).await;
    assert!(!res.ok);
    assert!(res.message.is_some());
}
