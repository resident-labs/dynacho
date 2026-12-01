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

fn find<'a>(node: &'a Value, key: &str, value: &str) -> Option<&'a Value> {
    if node[key] == value {
        return Some(node);
    }
    match node {
        Value::Array(items) => items.iter().find_map(|item| find(item, key, value)),
        Value::Object(fields) => fields.values().find_map(|item| find(item, key, value)),
        _ => None,
    }
}

fn find_text<'a>(node: &'a Value, value: &str) -> Option<&'a Value> {
    find(node, "value", value)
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
    assert!(text.contains("Holds"));
    assert!(text.contains("Child sessions"));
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
    assert!(!text.contains("Child sessions"));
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

struct Tree {
    room_id: String,
    root: String,
    lead: String,
    workers: Vec<String>,
}

async fn tree(state: &RoomsState, host: &FakeHost) -> Tree {
    let created = setup_room(state, host).await;
    let room_id = created.room.id.clone();
    let root = created.root_session.id.clone();
    let lead = start_child(state, host, &room_id, "lead", &root)
        .await
        .session
        .id;
    let mut workers = Vec::new();
    for name in ["w1", "w2", "w3"] {
        workers.push(
            start_child(state, host, &room_id, name, &lead)
                .await
                .session
                .id,
        );
    }
    start_child(state, host, &room_id, "g1", &workers[0]).await;
    owner_call(
        state,
        host,
        "owner_close_session",
        json!({ "room_id": &room_id, "session_id": &workers[2] }),
    )
    .await
    .unwrap();
    Tree {
        room_id,
        root,
        lead,
        workers,
    }
}

fn holds_count(page: &Value) -> Value {
    let row = find(page, "id", "dyna.rooms.holds.child-sessions").unwrap();
    assert_eq!(row["type"], "clickable");
    assert_eq!(row["action_id"], "rooms.open_hold_modal");
    row["children"][1]["children"][0]["value"].clone()
}

fn overlay(page: &Value) -> Option<&Value> {
    page["root"]["children"]
        .as_array()
        .unwrap()
        .last()
        .filter(|node| node["type"] == "overlay")
}

async fn open_modal(state: &RoomsState, host: &FakeHost) {
    let res = act(
        state,
        host,
        "rooms.open_hold_modal",
        json!({ "kind": "child_sessions" }),
    )
    .await;
    assert!(res.ok, "{:?}", res.message);
}

#[tokio::test]
async fn the_child_count_counts_only_open_direct_children() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let tree = tree(&state, &host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    assert_eq!(holds_count(&page(&state, &host).await), "2");
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.root.as_str()));
    assert_eq!(holds_count(&page(&state, &host).await), "1");
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.workers[1].as_str()));
    assert_eq!(holds_count(&page(&state, &host).await), "0");
}

#[tokio::test]
async fn the_child_sessions_row_opens_a_modal_of_the_children() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let tree = tree(&state, &host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    assert!(overlay(&page(&state, &host).await).is_none());
    open_modal(&state, &host).await;
    assert_eq!(
        stored(&host, "ui_hold_modal"),
        Some(json!({ "kind": "child_sessions", "session_id": &tree.lead }))
    );
    let rendered = page(&state, &host).await;
    let modal = overlay(&rendered).unwrap();
    assert_eq!(modal["id"], "dyna.rooms.hold-modal");
    assert_eq!(modal["dim_backdrop"], json!(true));
    assert_eq!(modal["dismiss"]["action_id"], "rooms.close_hold_modal");
    assert_eq!(
        find_text(modal, "Child sessions").unwrap()["bold"],
        json!(true)
    );
    assert!(find_text(modal, "2").is_some());
    let close = find(modal, "id", "dyna.rooms.hold-modal.close").unwrap();
    assert_eq!(close["icon"], "x");
    assert_eq!(close["action_id"], "rooms.close_hold_modal");
    for worker in &tree.workers[..2] {
        let card = find(modal, "id", &format!("dyna.rooms.select_session.{worker}")).unwrap();
        assert_eq!(card["action_id"], "ui.select_session");
        assert_eq!(card["payload"]["session_id"], worker.as_str());
    }
    let closed = format!("dyna.rooms.select_session.{}", tree.workers[2]);
    assert!(find(modal, "id", &closed).is_none());
    assert!(find_text(modal, "g1").is_none());
    assert!(find_text(modal, "No child sessions").is_none());
}

#[tokio::test]
async fn the_close_button_and_the_backdrop_both_clear_the_modal() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let tree = tree(&state, &host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    open_modal(&state, &host).await;
    let res = act(&state, &host, "rooms.close_hold_modal", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(stored(&host, "ui_hold_modal"), None);
    assert!(overlay(&page(&state, &host).await).is_none());

    open_modal(&state, &host).await;
    let rendered = page(&state, &host).await;
    let dismiss = overlay(&rendered).unwrap()["dismiss"].clone();
    assert_eq!(dismiss["service"], "service.dyna_rooms");
    assert_eq!(dismiss["plugin_id"], "dyna.rooms");
    let action_id = dismiss["action_id"].as_str().unwrap();
    let res = act(&state, &host, action_id, dismiss["payload"].clone()).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(stored(&host, "ui_hold_modal"), None);
    assert!(overlay(&page(&state, &host).await).is_none());
}

#[tokio::test]
async fn opening_a_child_from_the_modal_leaves_it_closed_behind() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let tree = tree(&state, &host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    open_modal(&state, &host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.workers[0].as_str()));
    assert!(overlay(&page(&state, &host).await).is_none());
    assert_eq!(stored(&host, "ui_hold_modal"), None);
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    assert!(overlay(&page(&state, &host).await).is_none());
}

#[tokio::test]
async fn a_session_without_children_shows_the_empty_text() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let tree = tree(&state, &host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.workers[1].as_str()));
    open_modal(&state, &host).await;
    let rendered = page(&state, &host).await;
    let modal = overlay(&rendered).unwrap();
    assert_eq!(
        find_text(modal, "No child sessions").unwrap()["tone"],
        "muted"
    );
    assert!(find_text(modal, "0").is_some());
    assert!(find(modal, "action_id", "ui.select_session").is_none());
}

#[tokio::test]
async fn an_unknown_hold_kind_opens_nothing() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    selected_lead(&state, &host).await;
    let res = act(
        &state,
        &host,
        "rooms.open_hold_modal",
        json!({ "kind": "prs" }),
    )
    .await;
    assert!(!res.ok);
    assert_eq!(stored(&host, "ui_hold_modal"), None);
}

fn set_compute(host: &FakeHost, session_id: &str, state: &str) {
    *host.compute.lock().unwrap() = Some(json!({
        "session_id": session_id,
        "state": state,
        "instance_size": "1000m CPU / 2048MB",
    }));
}

#[tokio::test]
async fn an_awake_box_shows_cpu_and_memory_meters_and_its_disk() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let lead = selected_lead(&state, &host).await;
    set_compute(&host, &lead, "awake");
    *host.box_stats.lock().unwrap() = Some(Ok(json!({
        "session_id": &lead,
        "reading": {
            "cpu_used": 0.25,
            "cpu_limit": 1.0,
            "mem_used_bytes": 86_u64 * 1024 * 1024,
            "mem_limit_bytes": 2048_u64 * 1024 * 1024,
            "disk_used_bytes": 4_509_715_660_u64,
            "measured_at_ms": 1,
        },
    })));
    let rendered = page(&state, &host).await;
    let cpu = find(&rendered, "label", "CPU (millicores)").unwrap();
    assert_eq!(cpu["type"], "progress");
    assert_eq!(
        (cpu["value"].clone(), cpu["max"].clone()),
        (json!(250), json!(1000))
    );
    let memory = find(&rendered, "label", "Memory (MB)").unwrap();
    assert_eq!(
        (memory["value"].clone(), memory["max"].clone()),
        (json!(86), json!(2048))
    );
    assert!(find_text(&rendered, "Disk (box only)").is_some());
    assert!(find_text(&rendered, "4.2 GB").is_some());
    assert!(find_text(&rendered, "Unavailable").is_none());
}

#[tokio::test]
async fn an_unreadable_box_says_unavailable_and_a_sleeping_one_shows_no_meters() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let lead = selected_lead(&state, &host).await;
    set_compute(&host, &lead, "awake");
    for code in ["host_unavailable", "box_stats_failed"] {
        *host.box_stats.lock().unwrap() = Some(Err(HostError::new(code, "no reading")));
        let rendered = page(&state, &host).await;
        assert_eq!(
            find_text(&rendered, "Unavailable").unwrap()["tone"],
            "muted"
        );
        assert!(find(&rendered, "type", "progress").is_none());
    }

    *host.box_stats.lock().unwrap() = Some(Ok(json!({ "session_id": &lead, "reading": null })));
    let rendered = page(&state, &host).await;
    assert!(find(&rendered, "type", "progress").is_none());
    assert!(find_text(&rendered, "Unavailable").is_none());

    set_compute(&host, &lead, "sleeping");
    *host.box_stats.lock().unwrap() = Some(Err(HostError::new("box_stats_failed", "stopped")));
    let rendered = page(&state, &host).await;
    assert!(find_text(&rendered, "Box · Sleeping").is_some());
    assert!(find_text(&rendered, "Unavailable").is_none());
    assert!(find(&rendered, "type", "progress").is_none());
}
