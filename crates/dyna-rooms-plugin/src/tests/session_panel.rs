use super::*;

use nacho_contracts::ui::{UiActionRes, UiSurface};

async fn page(state: &RoomsState, host: &FakeHost) -> Value {
    let value = owner_call(
        state,
        host,
        "render_ui",
        json!({ "slot": "dyna_rooms_session" }),
    )
    .await
    .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    encode(&surface).unwrap()
}

async fn selected_lead(state: &RoomsState, host: &FakeHost) -> String {
    let created = setup_room(state, host).await;
    let room_id = &created.room.id;
    let lead = start_child(state, host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    lead.session.id
}

async fn act(state: &RoomsState, host: &FakeHost, action_id: &str, payload: Value) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.rooms.session-view",
        "plugin_id": "dyna.rooms",
        "service": "service.dyna_rooms",
        "action_id": action_id,
        "payload": payload,
    });
    decode(owner_call(state, host, "ui_action", req).await.unwrap()).unwrap()
}

fn stored(host: &FakeHost, key: &str) -> Option<Value> {
    host.kv
        .lock()
        .unwrap()
        .get(&("dyna_rooms_meta".to_owned(), key.to_owned()))
        .cloned()
}

fn find_text<'a>(node: &'a Value, value: &str) -> Option<&'a Value> {
    if node["value"] == value {
        return Some(node);
    }
    match node {
        Value::Array(items) => items.iter().find_map(|item| find_text(item, value)),
        Value::Object(fields) => fields.values().find_map(|item| find_text(item, value)),
        _ => None,
    }
}

#[tokio::test]
async fn the_panel_shows_the_box_state_and_its_reserved_size() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let lead = selected_lead(&state, &host).await;
    *host.compute.lock().unwrap() = Some(json!({
        "session_id": lead,
        "state": "awake",
        "instance_size": "1000m CPU / 2048MB",
        "can_sleep": true,
        "can_pull_changes": true,
    }));
    let rendered = page(&state, &host).await;
    let text = rendered.to_string();
    assert!(text.contains("dyna.rooms.panel-scroll"));
    assert!(text.contains("Details"));
    assert_eq!(
        find_text(&rendered, "Box · Awake").unwrap()["tone"],
        "success"
    );
    assert!(find_text(&rendered, "Reserved").is_some());
    assert_eq!(
        find_text(&rendered, "1000m CPU / 2048MB").unwrap()["mono"],
        json!(true)
    );
    assert!(find_text(&rendered, "No box").is_none());
    assert!(!text.contains("sleep_compute"));
    assert!(!text.contains("pull_changes"));
}

#[tokio::test]
async fn without_a_box_the_block_is_one_muted_no_box_line() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let lead = selected_lead(&state, &host).await;
    let rendered = page(&state, &host).await;
    assert_eq!(find_text(&rendered, "No box").unwrap()["tone"], "muted");
    assert!(find_text(&rendered, "Reserved").is_none());

    *host.compute.lock().unwrap() = Some(json!({
        "session_id": lead,
        "state": "none",
        "instance_size": "1000m CPU / 2048MB",
    }));
    let rendered = page(&state, &host).await;
    assert_eq!(find_text(&rendered, "No box").unwrap()["tone"], "muted");
    assert!(find_text(&rendered, "Reserved").is_none());
    assert!(find_text(&rendered, "1000m CPU / 2048MB").is_none());
}

#[tokio::test]
async fn the_panel_renders_without_dyna_ui_available() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    selected_lead(&state, &host).await;
    let err = host
        .handle("service.dyna_ui", "get_selection", Value::Null)
        .unwrap_err();
    assert_eq!(err.code, "service_not_found");
    let rendered = page(&state, &host).await;
    assert!(rendered.to_string().contains("dyna.rooms.panel-scroll"));
    assert!(find_text(&rendered, "No box").is_some());
}

#[tokio::test]
async fn the_panel_is_open_by_default_with_its_hide_toggle() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    selected_lead(&state, &host).await;
    let text = page(&state, &host).await.to_string();
    assert!(text.contains("dyna.rooms.panel-scroll"));
    assert!(text.contains("No box"));
    assert!(text.contains("dyna.rooms.panel.hide"));
    assert!(text.contains("Hide details"));
    assert!(text.contains("rooms.toggle_panel"));
    assert!(!text.contains("dyna.rooms.panel.show"));
    assert!(!text.contains("toggle_drawer"));
    assert!(!text.contains("conv-drawer-changes"));
    assert_eq!(stored(&host, "ui_panel_open"), None);
}

#[tokio::test]
async fn the_toggle_flips_the_stored_key_and_the_panel_goes_and_comes_back() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    selected_lead(&state, &host).await;
    let res = act(&state, &host, "rooms.toggle_panel", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(stored(&host, "ui_panel_open"), Some(json!(false)));
    let events = host.events.lock().unwrap().clone();
    assert!(events.iter().any(|(topic, data)| {
        topic == nacho_contracts::topics::UI_UPDATED && data["kind"] == "panel_toggled"
    }));
    let text = page(&state, &host).await.to_string();
    assert!(!text.contains("dyna.rooms.panel-scroll"));
    assert!(!text.contains("No box"));
    assert!(text.contains("dyna.rooms.panel.show"));
    assert!(text.contains("Show details"));
    assert!(!text.contains("Hide details"));
    assert!(text.contains("rooms.post_dm"));

    let res = act(&state, &host, "rooms.toggle_panel", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(stored(&host, "ui_panel_open"), Some(json!(true)));
    let text = page(&state, &host).await.to_string();
    assert!(text.contains("dyna.rooms.panel-scroll"));
    assert!(text.contains("dyna.rooms.panel.hide"));
}
