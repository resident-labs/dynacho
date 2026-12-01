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

fn row_text(root: &UiNode, n: usize) -> (String, String) {
    let row = card_rows_nth(root, n);
    let UiNode::Box { children, .. } = &row[1] else {
        panic!("the name and state sit in a column beside the tile");
    };
    let name = serde_json::to_string(&children[0]).unwrap();
    let state = serde_json::to_value(&children[1]).unwrap();
    assert_eq!(state["tone"], "muted");
    (name, state["value"].as_str().unwrap().to_owned())
}

fn row_dot(root: &UiNode, n: usize) -> Value {
    let row = card_rows_nth(root, n);
    let UiNode::Box { children, .. } = &row[0] else {
        panic!("the tile comes first");
    };
    let UiNode::Box { children: dot, .. } = &children[1] else {
        panic!("the status dot sits over the tile");
    };
    serde_json::to_value(&dot[0]).unwrap()
}

#[tokio::test]
async fn each_row_says_its_state_in_one_muted_line() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let lead_id = lead.session.id.clone();
    for name in ["worker-a", "worker-b"] {
        let worker = start_child(&state, &host, room_id, name, &lead_id).await;
        set_active_turn(&state, &host, room_id, &worker.session.id, "turn_1").await;
    }
    let solo = start_child(&state, &host, room_id, "solo", &created.root_session.id).await;
    set_active_turn(&state, &host, room_id, &solo.session.id, "turn_2").await;
    select(&host, room_id, None);
    let root = render_sidebar(&state, &host).await;
    let mut states = Vec::new();
    for n in 0..5 {
        states.push(row_text(&root, n));
    }
    let state_of = |name: &str| {
        let quoted = format!("\"{name}\"");
        states
            .iter()
            .find(|(shown, _)| shown.contains(&quoted))
            .unwrap()
            .1
            .clone()
    };
    assert_eq!(state_of(&created.root_session.name), "Waiting on 1 child");
    assert_eq!(state_of("lead"), "Waiting on 2 children");
    assert_eq!(state_of("worker-a"), "Working");
    assert_eq!(state_of("solo"), "Working");
}

#[tokio::test]
async fn the_dot_is_accent_while_working_and_muted_otherwise() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    set_active_turn(&state, &host, room_id, &lead.session.id, "turn_1").await;
    select(&host, room_id, None);
    let root = render_sidebar(&state, &host).await;
    assert_eq!(row_dot(&root, 0)["tone"], "muted");
    assert_eq!(row_dot(&root, 1)["tone"], "accent");
    assert_eq!(row_text(&root, 0).1, "Waiting on 1 child");
}

#[tokio::test]
async fn an_idle_leaf_reads_idle_and_the_working_pill_is_gone() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    set_active_turn(&state, &host, room_id, &lead.session.id, "turn_1").await;
    select(&host, room_id, None);
    let root = render_sidebar(&state, &host).await;
    let rendered = serde_json::to_string(&root).unwrap();
    assert_eq!(rendered.matches("\"Working\"").count(), 1);
    assert!(!rendered.contains("<circle"));
    assert!(!rendered.contains("child session"));
    assert!(!rendered.contains("\"bot\""));
    start_child(
        &state,
        &host,
        room_id,
        "idle-leaf",
        &created.root_session.id,
    )
    .await;
    let root = render_sidebar(&state, &host).await;
    let mut leaf = (String::new(), String::new());
    for n in 0..3 {
        let row = row_text(&root, n);
        if row.0.contains("\"idle-leaf\"") {
            leaf = row;
        }
    }
    assert_eq!(leaf.1, "Idle");
}

#[tokio::test]
async fn the_tile_is_the_feed_tile_at_row_size_and_the_name_takes_its_hue() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    select(&host, room_id, None);
    let root = render_sidebar(&state, &host).await;
    let row = card_rows_nth(&root, 1);
    let UiNode::Box { children, .. } = &row[0] else {
        panic!("the tile comes first");
    };
    let expected = crate::ui_identity::tile("lead", crate::ui_identity::Face::Hue, 28);
    assert_eq!(children[0], expected);
    let root_row = card_rows(&cards_of(&root)[0]);
    let UiNode::Box {
        children: root_tile,
        ..
    } = &root_row[0]
    else {
        panic!("the root tile comes first");
    };
    let root_face = crate::ui_identity::Face::Root;
    let root_expected = crate::ui_identity::tile(&created.root_session.name, root_face, 28);
    assert_eq!(root_tile[0], root_expected);
    let (name, _) = row_text(&root, 1);
    let hue = crate::ui_identity::color("lead");
    assert!(name.contains(&format!("\"color\":\"{hue}\"")));
    assert!(name.contains("\"bold\":true"));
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
    let (idle_top, _) = row_text(&cards, 1);
    assert!(idle_top.contains("\"a-session-with-a-ve…\""), "{idle_top}");
    let (nested_top, _) = row_text(&cards, 2);
    assert!(
        nested_top.contains("\"nested-busy-name-…\""),
        "{nested_top}"
    );
}

fn cards_of(root: &UiNode) -> &[UiNode] {
    let UiNode::Box { children, .. } = root else {
        panic!("root is not a box");
    };
    let UiNode::Scroll {
        children: cards, ..
    } = &children[2]
    else {
        panic!("third child is not the scroll");
    };
    cards
}

fn card_rows_nth(root: &UiNode, n: usize) -> &[UiNode] {
    card_rows(&cards_of(root)[n])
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
