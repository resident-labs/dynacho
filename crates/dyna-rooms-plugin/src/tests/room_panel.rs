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
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some(room_id.to_owned());
    *host.ui_session.lock().unwrap_or_else(|e| e.into_inner()) = session_id.map(str::to_owned);
}

#[tokio::test]
async fn the_view_is_a_horizontal_box_with_the_panel_second() {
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
    let surface: UiSurface = decode(value).unwrap();
    let UiNode::Box { style, children } = surface.root else {
        panic!("root is not a box");
    };
    assert_eq!(style.axis, Axis::Horizontal);
    assert_eq!(children.len(), 2);
    let UiNode::Box {
        style,
        children: panel,
    } = &children[1]
    else {
        panic!("second child is not the panel");
    };
    assert_eq!(style.width, Some(280));
    assert_eq!(panel.len(), 2);
    assert!(matches!(panel[0], UiNode::Scroll { .. }));
    let tree = serde_json::to_string(&panel[0]).unwrap();
    assert!(tree.contains("ui.select_session"));
    let UiNode::TextInput {
        placeholder,
        submit_action,
        field_id,
        ..
    } = &panel[1]
    else {
        panic!("panel does not end with the input");
    };
    assert_eq!(placeholder, "New session");
    assert_eq!(submit_action.as_deref(), Some("rooms.new_session"));
    assert_eq!(
        *field_id,
        format!("dyna.rooms.new-session.{}", created.room.id)
    );
    let main = serde_json::to_string(&children[0]).unwrap();
    assert!(!main.contains("ui.select_session"));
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
