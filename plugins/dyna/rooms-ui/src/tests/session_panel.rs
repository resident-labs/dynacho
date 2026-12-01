use super::*;

use nacho_contracts::ui::{UiActionRes, UiSurface};

pub(super) async fn page(host: &FakeHost) -> Value {
    let value = owner_call(
        host,
        "render_ui",
        json!({ "slot": "dyna_rooms_session" }),
    )
    .await
    .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    encode(&surface).unwrap()
}

async fn selected_lead(host: &FakeHost) -> String {
    let created = setup_room(host).await;
    let room_id = &created.room.id;
    let lead = start_child(host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    lead.session.id
}

pub(super) async fn act(host: &FakeHost, action_id: &str, payload: Value) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.rooms.session-view",
        "plugin_id": "dyna.rooms",
        "service": "service.dyna_rooms",
        "action_id": action_id,
        "payload": payload,
    });
    decode(owner_call(host, "ui_action", req).await.unwrap()).unwrap()
}

fn stored(host: &FakeHost, key: &str) -> Option<Value> {
    host.kv
        .lock()
        .unwrap()
        .get(&("dyna_rooms_ui_state".to_owned(), key.to_owned()))
        .cloned()
}

pub(super) fn open_panel(host: &FakeHost) {
    host.kv.lock().unwrap().insert(
        ("dyna_rooms_ui_state".to_owned(), "ui_panel_open".to_owned()),
        json!(true),
    );
}

pub(super) fn find<'a>(node: &'a Value, key: &str, value: &str) -> Option<&'a Value> {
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

fn set_reading(host: &FakeHost, session_id: &str) {
    *host.box_stats.lock().unwrap() = Some(Ok(json!({
        "session_id": session_id,
        "reading": {
            "cpu_used": 0.25,
            "cpu_limit": 1.0,
            "mem_used_bytes": 86_u64 * 1024 * 1024,
            "mem_limit_bytes": 2048_u64 * 1024 * 1024,
            "disk_used_bytes": 4_509_715_660_u64,
            "measured_at_ms": 1,
        },
    })));
}

#[tokio::test]
async fn a_box_with_a_reading_shows_its_reserved_size_meters_and_disk() {
    let host = FakeHost::default();
    let lead = selected_lead(&host).await;
    open_panel(&host);
    set_reading(&host, &lead);
    let rendered = page(&host).await;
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
    assert!(find_text(&rendered, "Box not running").is_none());
    assert!(!text.contains("Unavailable"));
    assert!(!text.contains("sleep_compute"));
}

#[tokio::test]
async fn without_a_running_box_the_block_is_one_muted_line() {
    let host = FakeHost::default();
    let lead = selected_lead(&host).await;
    open_panel(&host);
    let rendered = page(&host).await;
    assert_eq!(
        find_text(&rendered, "Box not running").unwrap()["tone"],
        "muted"
    );
    assert!(find_text(&rendered, "Reserved").is_none());

    *host.box_stats.lock().unwrap() = Some(Ok(json!({ "session_id": &lead, "reading": null })));
    let rendered = page(&host).await;
    assert_eq!(
        find_text(&rendered, "Box not running").unwrap()["tone"],
        "muted"
    );
    assert!(find_text(&rendered, "Reserved").is_none());
    assert!(find(&rendered, "type", "progress").is_none());
}

#[tokio::test]
async fn an_unreadable_box_says_unavailable_without_meters() {
    let host = FakeHost::default();
    selected_lead(&host).await;
    open_panel(&host);
    for code in ["host_unavailable", "box_stats_failed"] {
        *host.box_stats.lock().unwrap() = Some(Err(HostError::new(code, "no reading")));
        let rendered = page(&host).await;
        assert_eq!(
            find_text(&rendered, "Box · Unavailable").unwrap()["tone"],
            "muted"
        );
        assert!(find_text(&rendered, "Reserved").is_none());
        assert!(find(&rendered, "type", "progress").is_none());
        assert!(find_text(&rendered, "Box not running").is_none());
    }
}

#[tokio::test]
async fn a_pending_box_shows_loading_and_requests_cached_only() {
    let seen_cached_only = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&seen_cached_only);
    let host = FakeHost {
        services: Some(Box::new(move |service, method, input| {
            if service == "service.runtime.podman" && method == "box_stats" {
                *seen.lock().unwrap() = input.get("cached_only").and_then(Value::as_bool);
                return Some(Ok(json!({
                    "session_id": input["session_id"],
                    "reading": null,
                    "pending": true,
                })));
            }
            None
        })),
        ..FakeHost::default()
    };
    selected_lead(&host).await;
    open_panel(&host);
    let rendered = page(&host).await;
    assert_eq!(*seen_cached_only.lock().unwrap(), Some(true));
    assert_eq!(
        find_text(&rendered, "Box · Loading…").unwrap()["tone"],
        "muted"
    );
    assert!(find_text(&rendered, "Reserved").is_none());
    assert!(find(&rendered, "type", "progress").is_none());
    assert!(find_text(&rendered, "Box not running").is_none());
}

#[tokio::test]
async fn the_panel_renders_without_dyna_ui_available() {
    let host = FakeHost::default();
    selected_lead(&host).await;
    open_panel(&host);
    let err = host
        .handle("service.dyna_ui", "get_selection", Value::Null)
        .unwrap_err();
    assert_eq!(err.code, "service_not_found");
    let rendered = page(&host).await;
    assert!(rendered.to_string().contains("dyna.rooms.panel-scroll"));
    assert!(find_text(&rendered, "Box not running").is_some());
}

#[tokio::test]
async fn the_panel_starts_closed_with_its_show_toggle() {
    let host = FakeHost::default();
    selected_lead(&host).await;
    let text = page(&host).await.to_string();
    assert!(!text.contains("dyna.rooms.panel-scroll"));
    assert!(!text.contains("Box not running"));
    assert!(!text.contains("Child sessions"));
    assert!(text.contains("dyna.rooms.panel.show"));
    assert!(text.contains("Show details"));
    assert!(text.contains("rooms.toggle_panel"));
    assert!(text.contains("rooms.post_dm"));
    assert!(!text.contains("dyna.rooms.panel.hide"));
    assert!(!text.contains("toggle_drawer"));
    assert!(!text.contains("conv-drawer-changes"));
    assert_eq!(stored(&host, "ui_panel_open"), None);
}

#[tokio::test]
async fn the_toggle_flips_the_stored_key_and_the_panel_comes_and_goes() {
    let host = FakeHost::default();
    selected_lead(&host).await;
    let res = act(&host, "rooms.toggle_panel", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(stored(&host, "ui_panel_open"), Some(json!(true)));
    let events = host.events.lock().unwrap().clone();
    assert!(events.iter().any(|(topic, data)| {
        topic == nacho_contracts::topics::UI_UPDATED && data["kind"] == "panel_toggled"
    }));
    let text = page(&host).await.to_string();
    assert!(text.contains("dyna.rooms.panel-scroll"));
    assert!(text.contains("Box not running"));
    assert!(text.contains("Holds"));
    assert!(text.contains("Child sessions"));
    assert!(text.contains("dyna.rooms.panel.hide"));
    assert!(text.contains("Hide details"));
    assert!(!text.contains("Show details"));
    assert!(text.contains("rooms.post_dm"));

    let res = act(&host, "rooms.toggle_panel", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(stored(&host, "ui_panel_open"), Some(json!(false)));
    let text = page(&host).await.to_string();
    assert!(!text.contains("dyna.rooms.panel-scroll"));
    assert!(text.contains("dyna.rooms.panel.show"));
}

struct Tree {
    room_id: String,
    root: String,
    lead: String,
    workers: Vec<String>,
    grandchild: String,
}

async fn tree(host: &FakeHost) -> Tree {
    let created = setup_room(host).await;
    let room_id = created.room.id.clone();
    let root = created.root_session.id.clone();
    let lead = start_child(host, &room_id, "lead", &root)
        .await
        .session
        .id;
    let mut workers = Vec::new();
    for name in ["w1", "w2", "w3"] {
        workers.push(
            start_child(host, &room_id, name, &lead)
                .await
                .session
                .id,
        );
    }
    let grandchild = start_child(host, &room_id, "g1", &workers[0])
        .await
        .session
        .id;
    owner_call(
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
        grandchild,
    }
}

fn holds_count(page: &Value) -> Value {
    let row = find(page, "id", "dyna.rooms.holds.child-sessions").unwrap();
    assert_eq!(row["type"], "clickable");
    assert_eq!(row["action_id"], "rooms.open_hold_modal");
    row["children"][0]["children"][2]["value"].clone()
}

fn overlay(page: &Value) -> Option<&Value> {
    page["root"]["children"]
        .as_array()
        .unwrap()
        .last()
        .filter(|node| node["type"] == "overlay")
}

async fn open_modal(host: &FakeHost) {
    let res = act(
        host,
        "rooms.open_hold_modal",
        json!({ "kind": "child_sessions" }),
    )
    .await;
    assert!(res.ok, "{:?}", res.message);
}

#[tokio::test]
async fn the_child_count_counts_only_open_direct_children() {
    let host = FakeHost::default();
    let tree = tree(&host).await;
    open_panel(&host);
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    assert_eq!(holds_count(&page(&host).await), "2");
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.root.as_str()));
    assert_eq!(holds_count(&page(&host).await), "1");
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.workers[1].as_str()));
    assert_eq!(holds_count(&page(&host).await), "0");
}

#[tokio::test]
async fn the_child_sessions_row_opens_a_modal_of_the_children() {
    let host = FakeHost::default();
    let tree = tree(&host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    assert!(overlay(&page(&host).await).is_none());
    open_modal(&host).await;
    assert_eq!(
        stored(&host, "ui_hold_modal"),
        Some(json!({ "kind": "child_sessions", "session_id": &tree.lead }))
    );
    let rendered = page(&host).await;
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
    let host = FakeHost::default();
    let tree = tree(&host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    open_modal(&host).await;
    let res = act(&host, "rooms.close_hold_modal", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(stored(&host, "ui_hold_modal"), None);
    assert!(overlay(&page(&host).await).is_none());

    open_modal(&host).await;
    let rendered = page(&host).await;
    let dismiss = overlay(&rendered).unwrap()["dismiss"].clone();
    assert_eq!(dismiss["service"], SERVICE);
    assert_eq!(dismiss["plugin_id"], ID);
    let action_id = dismiss["action_id"].as_str().unwrap();
    let res = act(&host, action_id, dismiss["payload"].clone()).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(stored(&host, "ui_hold_modal"), None);
    assert!(overlay(&page(&host).await).is_none());
}

#[tokio::test]
async fn opening_a_child_from_the_modal_leaves_it_closed_behind() {
    let host = FakeHost::default();
    let tree = tree(&host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    open_modal(&host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.workers[0].as_str()));
    assert!(overlay(&page(&host).await).is_none());
    assert_eq!(stored(&host, "ui_hold_modal"), None);
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    assert!(overlay(&page(&host).await).is_none());
}

#[tokio::test]
async fn a_session_without_children_shows_the_empty_text() {
    let host = FakeHost::default();
    let tree = tree(&host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.workers[1].as_str()));
    open_modal(&host).await;
    let rendered = page(&host).await;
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
    let host = FakeHost::default();
    selected_lead(&host).await;
    let res = act(
        &host,
        "rooms.open_hold_modal",
        json!({ "kind": "terminals" }),
    )
    .await;
    assert!(!res.ok);
    assert_eq!(stored(&host, "ui_hold_modal"), None);
}

#[tokio::test]
async fn modal_rows_show_a_busy_child_and_a_child_with_busy_children() {
    let host = FakeHost::default();
    let tree = tree(&host).await;
    set_active_turn(&host, &tree.workers[1], "turn_1").await;
    set_active_turn(&host, &tree.grandchild, "turn_2").await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    open_modal(&host).await;
    let rendered = page(&host).await;
    let modal = overlay(&rendered).unwrap();
    let card = |id: &str| find(modal, "id", &format!("dyna.rooms.select_session.{id}")).unwrap();
    let busy = card(tree.workers[1].as_str());
    assert_eq!(find(busy, "type", "status_dot").unwrap()["tone"], "accent");
    assert_eq!(find_text(busy, "Working").unwrap()["tone"], "muted");
    assert!(!busy.to_string().contains("circle cx"));
    let parent = card(tree.workers[0].as_str());
    assert_eq!(find(parent, "type", "status_dot").unwrap()["tone"], "muted");
    assert_eq!(
        find_text(parent, "Waiting on 1 child").unwrap()["tone"],
        "muted"
    );
    assert!(!parent.to_string().contains("Working"));
}

#[tokio::test]
async fn modal_rows_keep_the_sidebar_height_and_a_long_list_scrolls_under_its_cap() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = created.room.id.clone();
    let lead = start_child(&host, &room_id, "lead", &created.root_session.id)
        .await
        .session
        .id;
    host.set_selection(Some(room_id.as_str()), Some(lead.as_str()));
    for index in 0..2 {
        start_child(&host, &room_id, &format!("w{index}"), &lead).await;
    }
    open_modal(&host).await;
    let rendered = page(&host).await;
    let scroll = find(&rendered, "id", "dyna.rooms.hold-modal-scroll").unwrap();
    assert!(scroll["style"]["height"].is_null());
    let rows = scroll["children"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row["type"], "row");
        assert_eq!(row["children"][0]["type"], "clickable");
    }

    for index in 2..12 {
        start_child(&host, &room_id, &format!("w{index}"), &lead).await;
    }
    let rendered = page(&host).await;
    let scroll = find(&rendered, "id", "dyna.rooms.hold-modal-scroll").unwrap();
    assert_eq!(scroll["type"], "scroll");
    assert_eq!(scroll["style"]["height"], json!(420));
    assert_eq!(scroll["children"].as_array().unwrap().len(), 12);
    assert!(find_text(overlay(&rendered).unwrap(), "12").is_some());
}

fn keybinding_calls(host: &FakeHost) -> Vec<Value> {
    host.shell_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "register_keybindings")
        .map(|(_, input)| input.clone())
        .collect()
}

#[tokio::test]
async fn an_open_modal_redraws_its_rows_and_count_from_each_render() {
    let host = FakeHost::default();
    let tree = tree(&host).await;
    open_panel(&host);
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    open_modal(&host).await;
    let rendered = page(&host).await;
    let scroll = find(&rendered, "id", "dyna.rooms.hold-modal-scroll").unwrap();
    assert_eq!(scroll["children"].as_array().unwrap().len(), 2);

    let added = start_child(&host, &tree.room_id, "w4", &tree.lead)
        .await
        .session
        .id;
    let rendered = page(&host).await;
    assert_eq!(holds_count(&rendered), "3");
    let modal = overlay(&rendered).unwrap();
    let scroll = find(modal, "id", "dyna.rooms.hold-modal-scroll").unwrap();
    assert_eq!(scroll["children"].as_array().unwrap().len(), 3);
    assert!(find(modal, "id", &format!("dyna.rooms.select_session.{added}")).is_some());
    assert!(find_text(modal, "3").is_some());
}

#[tokio::test]
async fn escape_is_bound_only_while_the_modal_is_open() {
    let host = FakeHost::default();
    let tree = tree(&host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    page(&host).await;
    let calls = keybinding_calls(&host);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["bindings"], json!([]));
    page(&host).await;
    assert_eq!(keybinding_calls(&host).len(), 1);
    open_modal(&host).await;
    page(&host).await;
    let calls = keybinding_calls(&host);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["plugin_id"], ID);
    let binding = &calls[1]["bindings"][0];
    assert_eq!(binding["chord"], "escape");
    assert_eq!(binding["scope"], "global");
    assert_eq!(binding["priority"], json!(1));
    assert_eq!(binding["service"], SERVICE);
    assert_eq!(binding["action_id"], "rooms.escape");
    page(&host).await;
    assert_eq!(keybinding_calls(&host).len(), 2);

    let res = act(&host, "rooms.close_hold_modal", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    page(&host).await;
    let calls = keybinding_calls(&host);
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2]["bindings"], json!([]));
}

#[tokio::test]
async fn leaving_the_session_releases_escape() {
    let host = FakeHost::default();
    let tree = tree(&host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    open_modal(&host).await;
    page(&host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.workers[0].as_str()));
    page(&host).await;
    let calls = keybinding_calls(&host);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["bindings"], json!([]));
    page(&host).await;
    assert_eq!(keybinding_calls(&host).len(), 2);
}

#[tokio::test]
async fn escape_closes_the_open_modal() {
    let host = FakeHost::default();
    let tree = tree(&host).await;
    host.set_selection(Some(tree.room_id.as_str()), Some(tree.lead.as_str()));
    open_modal(&host).await;
    assert!(overlay(&page(&host).await).is_some());
    let res = act(&host, "rooms.escape", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    assert!(overlay(&page(&host).await).is_none());
}
