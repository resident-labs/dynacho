use super::*;

use nacho_contracts::ui::{ButtonVariant, UiNode, UiSurface, WindowRegion};

fn render(host: &FakeHost, slot: &str) -> UiSurface {
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    decode(block_on(api::dispatch(host, meta, json!({ "slot": slot }))).unwrap()).unwrap()
}

fn act(host: &FakeHost, action_id: &str, payload: Value) {
    let meta = CallMeta {
        service: SERVICE,
        method: "ui_action",
    };
    let res: UiActionRes =
        decode(block_on(api::dispatch(host, meta, action_req(action_id, payload))).unwrap())
            .unwrap();
    assert!(res.ok, "{:?}", res.message);
}

fn last_view(host: &FakeHost) -> String {
    let calls = host.shell_calls.lock().unwrap();
    let (method, input) = calls.last().unwrap();
    assert_eq!(method, "ui_action");
    assert_eq!(input["action_id"], "set_view");
    input["payload"]["view"].as_str().unwrap().to_owned()
}

#[test]
fn rail_starts_with_window_controls_and_has_a_tile_per_room() {
    let host = FakeHost::default();
    let surface = render(&host, "left_rail");
    let UiNode::Box { children, .. } = &surface.root else {
        panic!("rail root is not a box");
    };
    let UiNode::Box {
        style,
        children: bar,
    } = &children[0]
    else {
        panic!("rail starts with a window bar");
    };
    assert_eq!(style.window_region, WindowRegion::Drag);
    assert!(matches!(bar[0], UiNode::WindowControls));
    let rendered = serde_json::to_string(&surface).unwrap();
    assert_eq!(rendered.matches("ui.select_room").count(), 2);
    assert!(rendered.contains("ui.select_home"));
    assert!(rendered.contains("\"DY\""));
    assert!(rendered.contains("\"view\":\"settings\""));
}

#[test]
fn selecting_a_room_and_home_update_the_selection_and_the_view() {
    let host = FakeHost::default();
    act(
        &host,
        "ui.select_session",
        json!({ "room_id": "r1", "session_id": "s1" }),
    );
    act(&host, "ui.select_room", json!({ "room_id": "r2" }));
    assert_eq!(selection(&host).active_room_id.as_deref(), Some("r2"));
    assert_eq!(last_view(&host), "dyna.rooms");

    act(
        &host,
        "ui.select_session",
        json!({ "room_id": "r2", "session_id": "s2" }),
    );
    act(&host, "ui.select_home", json!({}));
    let sel = selection(&host);
    assert_eq!(sel.active_room_id.as_deref(), Some("r2"));
    assert_eq!(sel.active_session_id, None);
    assert_eq!(last_view(&host), "dyna.home");
}

#[test]
fn home_lists_rooms_with_open_session_counts_and_paused_badges() {
    let host = FakeHost::default();
    let rendered = serde_json::to_string(&render(&host, "dyna_home_main")).unwrap();
    assert_eq!(rendered.matches("ui.select_room").count(), 2);
    assert_eq!(rendered.matches("2 sessions").count(), 2);
    assert_eq!(rendered.matches("Paused").count(), 1);
}

#[test]
fn an_unknown_slot_errors() {
    let host = FakeHost::default();
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    let err = block_on(api::dispatch(&host, meta, json!({ "slot": "nope" }))).unwrap_err();
    assert_eq!(err.code, "unknown_slot");
}

#[test]
fn mount_registers_the_view_and_providers_and_opens_home() {
    let host = FakeHost::default();
    block_on(crate::shell::mount(&host));
    let calls = host.shell_calls.lock().unwrap().clone();
    let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        methods,
        [
            "register_view",
            "register_slot_provider",
            "register_slot_provider",
            "ui_action"
        ]
    );
    assert_eq!(calls[0].1["slot"], "dyna_home_main");
    assert_eq!(calls[3].1["payload"]["view"], "dyna.home");
}

#[test]
fn opening_a_session_in_the_conversation_writes_only_two_studio_fields() {
    let host = FakeHost::default();
    host.kv.lock().unwrap().insert(
        ("ui_state".to_owned(), "studio".to_owned()),
        json!({
            "selected_session_id": "old",
            "sidebar_open": false,
            "active_view": "settings",
            "drawer": "files",
            "theme_mode": "light",
        }),
    );
    act(&host, "ui.select_session", json!({ "session_id": "s1" }));
    let studio = host
        .kv
        .lock()
        .unwrap()
        .get(&("ui_state".to_owned(), "studio".to_owned()))
        .cloned()
        .unwrap();
    assert_eq!(
        studio,
        json!({
            "selected_session_id": "s1",
            "sidebar_open": false,
            "active_view": "chat",
            "drawer": "files",
            "theme_mode": "light",
        })
    );
}

#[test]
fn unmount_removes_the_shell_records() {
    let host = FakeHost::default();
    block_on(crate::shell::unmount(&host));
    let calls = host.shell_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "unregister_plugin");
    assert_eq!(calls[0].1["plugin_id"], "dyna.ui");
}

fn seed_studio(host: &FakeHost, studio: Value) {
    host.kv
        .lock()
        .unwrap()
        .insert(("ui_state".to_owned(), "studio".to_owned()), studio);
}

fn variant_of(surface: &UiSurface, button_id: &str) -> ButtonVariant {
    let UiNode::Box { children, .. } = &surface.root else {
        panic!("rail root is not a box");
    };
    children
        .iter()
        .find_map(|node| match node {
            UiNode::ActionButton { id, variant, .. } if id == button_id => Some(*variant),
            _ => None,
        })
        .unwrap()
}

#[test]
fn rail_is_an_empty_box_when_the_sidebar_is_closed() {
    let host = FakeHost::default();
    seed_studio(&host, json!({ "sidebar_open": false }));
    let surface = render(&host, "left_rail");
    let UiNode::Box { children, .. } = &surface.root else {
        panic!("rail root is not a box");
    };
    assert!(children.is_empty());
}

#[test]
fn a_missing_studio_key_means_an_open_sidebar_and_a_malformed_one_errors() {
    let host = FakeHost::default();
    let UiNode::Box { children, .. } = render(&host, "left_rail").root else {
        panic!("rail root is not a box");
    };
    assert!(!children.is_empty());

    seed_studio(&host, json!("broken"));
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    assert!(block_on(api::dispatch(&host, meta, json!({ "slot": "left_rail" }))).is_err());
}

#[test]
fn tile_and_home_highlights_follow_the_active_view() {
    let host = FakeHost::default();
    let _ = selection(&host);
    seed_studio(&host, json!({ "active_view": "dyna.rooms" }));
    let rooms_open = render(&host, "left_rail");
    assert_eq!(
        variant_of(&rooms_open, "dyna.ui.rail.room.r1"),
        ButtonVariant::Primary
    );
    assert_eq!(
        variant_of(&rooms_open, "dyna.ui.rail.room.r2"),
        ButtonVariant::Secondary
    );
    assert_eq!(
        variant_of(&rooms_open, "dyna.ui.rail.home"),
        ButtonVariant::Icon
    );

    seed_studio(&host, json!({ "active_view": "dyna.home" }));
    let home_open = render(&host, "left_rail");
    assert_eq!(
        variant_of(&home_open, "dyna.ui.rail.room.r1"),
        ButtonVariant::Secondary
    );
    assert_eq!(
        variant_of(&home_open, "dyna.ui.rail.home"),
        ButtonVariant::Primary
    );
}
