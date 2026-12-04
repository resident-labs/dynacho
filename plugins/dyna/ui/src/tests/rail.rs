use super::*;

use nacho_contracts::ui::{ButtonVariant, NodeStyle, UiNode, UiSurface, WindowRegion};

pub(super) fn render(host: &FakeHost, slot: &str) -> UiSurface {
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    decode(block_on(api::dispatch(host, meta, json!({ "slot": slot }))).unwrap()).unwrap()
}

pub(super) fn act(host: &FakeHost, action_id: &str, payload: Value) {
    let meta = CallMeta {
        service: SERVICE,
        method: "ui_action",
    };
    let res: UiActionRes =
        decode(block_on(api::dispatch(host, meta, action_req(action_id, payload))).unwrap())
            .unwrap();
    assert!(res.ok, "{:?}", res.message);
}

pub(super) fn last_view(host: &FakeHost) -> String {
    let calls = host.shell_calls.lock().unwrap();
    let (method, input) = calls.last().unwrap();
    assert_eq!(method, "ui_action");
    assert_eq!(input["action_id"], "set_view");
    input["payload"]["view"].as_str().unwrap().to_owned()
}

#[test]
fn rail_starts_with_a_drag_bar_and_has_a_tile_per_room() {
    let host = FakeHost::default();
    let surface = render(&host, "left_rail");
    let UiNode::Box { style, .. } = &rail_children(&surface)[0] else {
        panic!("rail starts with a window bar");
    };
    assert_eq!(style.window_region, WindowRegion::Drag);
    let rendered = serde_json::to_string(&surface).unwrap();
    assert!(!rendered.contains("window_controls"));
    assert_eq!(rendered.matches("ui.select_room").count(), 2);
    assert!(rendered.contains("ui.select_home"));
    assert!(rendered.contains("\"DY\""));
    assert!(rendered.contains("\"view\":\"dyna.settings\""));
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
    assert_eq!(last_view(&host), "dyna.room");

    act(
        &host,
        "ui.select_session",
        json!({ "room_id": "r2", "session_id": "s2" }),
    );
    act(&host, "ui.select_home", json!({}));
    let sel = selection(&host);
    assert_eq!(sel.active_room_id.as_deref(), Some("r2"));
    assert_eq!(sel.active_session_id, None);
    assert_eq!(last_view(&host), "home");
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
            "register_view",
            "register_slot_provider",
            "register_slot_provider",
            "register_slot_provider",
            "register_slot_provider",
            "ui_action"
        ]
    );
    assert_eq!(calls[0].1["id"], "dyna.settings");
    assert_eq!(calls[1].1["id"], "plugins");
    assert_eq!(calls[1].1["slot"], "dyna_plugins_main");
    assert_eq!(calls[2].1["slot"], "left_rail");
    assert_eq!(calls[3].1["slot"], "dyna_settings_main");
    assert_eq!(calls[4].1["slot"], "dyna_plugins_main");
    assert_eq!(calls[5].1["slot"], "home_notices");
    assert_eq!(calls[6].1["payload"]["view"], "home");
}

#[test]
fn selecting_a_session_opens_the_session_view_and_never_the_shells_conversation() {
    let host = FakeHost::default();
    act(&host, "ui.select_session", json!({ "session_id": "s1" }));
    assert_eq!(last_view(&host), "dyna.session");
    let calls = host.shell_calls.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .all(|(_, input)| input["action_id"] != "select_session")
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

pub(super) fn seed_studio(host: &FakeHost, studio: Value) {
    *host.studio.lock().unwrap() = studio;
}

fn rail_children(surface: &UiSurface) -> &[UiNode] {
    let UiNode::Box { children, .. } = &surface.root else {
        panic!("rail root is not a box");
    };
    let UiNode::Box { children, .. } = &children[0] else {
        panic!("rail is not first");
    };
    children
}

fn find_variant(nodes: &[UiNode], button_id: &str) -> Option<ButtonVariant> {
    nodes.iter().find_map(|node| match node {
        UiNode::ActionButton { id, variant, .. } if id == button_id => Some(*variant),
        UiNode::Box { children, .. } => find_variant(children, button_id),
        _ => None,
    })
}

pub(super) fn variant_of(surface: &UiSurface, button_id: &str) -> ButtonVariant {
    find_variant(rail_children(surface), button_id).unwrap()
}

fn sessions_panel_children(host: &FakeHost) -> usize {
    let UiNode::Box { children, .. } = render(host, "left_rail").root else {
        panic!("rail root is not a box");
    };
    children.len() - 1
}

fn seed_sessions_slot(host: &FakeHost) {
    *host.sessions_slot.lock().unwrap() = Some(vec![json!({ "type": "box", "children": [] })]);
}

#[test]
fn the_rail_still_draws_when_the_sidebar_is_closed_and_has_no_panel() {
    let host = FakeHost::default();
    seed_sessions_slot(&host);
    seed_studio(
        &host,
        json!({ "sidebar_open": false, "active_view": "dyna.room" }),
    );
    assert_eq!(sessions_panel_children(&host), 0);
    let rendered = serde_json::to_string(&render(&host, "left_rail")).unwrap();
    assert!(rendered.contains("ui.select_home"));
    assert!(rendered.contains("Show sessions"));
}

#[test]
fn the_sessions_panel_sits_beside_the_rail_in_room_views_only_when_open() {
    let host = FakeHost::default();
    seed_sessions_slot(&host);
    seed_studio(&host, json!({ "active_view": "dyna.room" }));
    assert_eq!(sessions_panel_children(&host), 1);
    seed_studio(&host, json!({ "active_view": "dyna.session" }));
    assert_eq!(sessions_panel_children(&host), 1);
    seed_studio(&host, json!({ "active_view": "home" }));
    assert_eq!(sessions_panel_children(&host), 0);
    seed_studio(&host, json!({ "active_view": "dyna.settings" }));
    assert_eq!(sessions_panel_children(&host), 0);
    seed_studio(&host, json!({ "active_view": "plugins" }));
    assert_eq!(sessions_panel_children(&host), 0);
}

#[test]
fn no_panel_when_the_sessions_slot_has_nothing() {
    let host = FakeHost::default();
    seed_studio(&host, json!({ "active_view": "dyna.room" }));
    assert_eq!(sessions_panel_children(&host), 0);
}

#[test]
fn the_toggle_button_sends_toggle_sidebar_to_the_shell() {
    let host = FakeHost::default();
    let rendered = serde_json::to_string(&render(&host, "left_rail")).unwrap();
    assert!(rendered.contains("dyna.ui.rail.toggle.hide"));
    assert!(rendered.contains("\"action_id\":\"toggle_sidebar\""));
    assert!(rendered.contains("Hide sessions"));
    seed_studio(&host, json!({ "sidebar_open": false }));
    let rendered = serde_json::to_string(&render(&host, "left_rail")).unwrap();
    assert!(rendered.contains("dyna.ui.rail.toggle.show"));
    assert!(rendered.contains("Show sessions"));
    assert!(!rendered.contains("dyna.ui.rail.toggle.hide"));
}

#[test]
fn a_missing_studio_key_means_an_open_sidebar_and_a_malformed_one_errors() {
    let host = FakeHost::default();
    assert!(!rail_children(&render(&host, "left_rail")).is_empty());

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
    seed_studio(&host, json!({ "active_view": "dyna.room" }));
    let rooms_open = render(&host, "left_rail");
    assert_eq!(
        variant_of(&rooms_open, "dyna.ui.rail.room.r1"),
        ButtonVariant::Primary
    );
    assert_eq!(
        variant_of(&rooms_open, "dyna.ui.rail.room.r2"),
        ButtonVariant::Icon
    );
    assert_eq!(
        variant_of(&rooms_open, "dyna.ui.rail.home"),
        ButtonVariant::Icon
    );

    seed_studio(&host, json!({ "active_view": "dyna.session" }));
    let session_open = render(&host, "left_rail");
    assert_eq!(
        variant_of(&session_open, "dyna.ui.rail.room.r1"),
        ButtonVariant::Primary
    );

    seed_studio(&host, json!({ "active_view": "home" }));
    let home_open = render(&host, "left_rail");
    assert_eq!(
        variant_of(&home_open, "dyna.ui.rail.room.r1"),
        ButtonVariant::Icon
    );
    assert_eq!(
        variant_of(&home_open, "dyna.ui.rail.home"),
        ButtonVariant::Primary
    );
}

fn buttons<'a>(nodes: &'a [UiNode], out: &mut Vec<&'a UiNode>) {
    for node in nodes {
        match node {
            UiNode::ActionButton { .. } => out.push(node),
            UiNode::Box { children, .. } => buttons(children, out),
            _ => {}
        }
    }
}

fn tile<'a>(nodes: &'a [UiNode], room_id: &str) -> Option<&'a UiNode> {
    let wanted = format!("dyna.ui.rail.room.{room_id}");
    nodes.iter().find_map(|node| {
        let UiNode::Box { children, .. } = node else {
            return None;
        };
        match children.first() {
            Some(UiNode::ActionButton { id, .. }) if *id == wanted => Some(node),
            _ => tile(children, room_id),
        }
    })
}

fn rooms_rail() -> UiSurface {
    let host = FakeHost::default();
    let _ = selection(&host);
    seed_studio(&host, json!({ "active_view": "dyna.room" }));
    render(&host, "left_rail")
}

fn tile_parts(surface: &UiSurface, room_id: &str) -> (NodeStyle, Vec<UiNode>) {
    let Some(UiNode::Box { style, children }) = tile(rail_children(surface), room_id) else {
        panic!("room {room_id} has a tile box");
    };
    (style.clone(), children.clone())
}

fn face(children: &[UiNode], at: usize) -> (NodeStyle, Value) {
    let UiNode::Box { style, children } = &children[at] else {
        panic!("the initials sit in a box over the button");
    };
    (style.clone(), serde_json::to_value(&children[0]).unwrap())
}

fn assert_icon_only(node: &UiNode) {
    let UiNode::ActionButton {
        label,
        icon,
        variant,
        ..
    } = node
    else {
        panic!("a rail button is an ActionButton");
    };
    assert_eq!(*label, None);
    assert!(icon.is_some());
    assert!(matches!(
        variant,
        ButtonVariant::Icon | ButtonVariant::Primary
    ));
}

#[test]
fn every_rail_button_is_one_icon_button_box() {
    let surface = rooms_rail();
    let mut all = Vec::new();
    buttons(rail_children(&surface), &mut all);
    assert_eq!(all.len(), 7);
    assert!(all.iter().any(|node| matches!(
        node,
        UiNode::ActionButton { id, icon, service, action_id, payload, .. }
            if id == "dyna.ui.rail.plugins"
                && icon.as_deref() == Some("puzzle")
                && service == "service.ui.shell"
                && action_id == "set_view"
                && *payload == json!({ "view": "plugins" })
    )));
    all.iter().copied().for_each(assert_icon_only);
    for room_id in ["r1", "r2"] {
        let (style, _) = tile_parts(&surface, room_id);
        assert_eq!((style.width, style.height), (Some(28), Some(28)));
    }
}

#[test]
fn selection_changes_the_initials_colour_only() {
    let surface = rooms_rail();
    let (_, selected_children) = tile_parts(&surface, "r1");
    let (_, other_children) = tile_parts(&surface, "r2");
    let (selected_box, selected_label) = face(&selected_children, 1);
    let (other_box, other_label) = face(&other_children, 1);
    assert_eq!(selected_children.len(), 2);
    assert_eq!(selected_box, other_box);
    assert_eq!(selected_label["value"], "DY");
    assert_eq!(selected_label["color"], "#FFFFFF");
    assert_eq!(other_label["color"], Value::Null);
    assert_eq!(selected_label["size"], other_label["size"]);
    assert_eq!(selected_label["weight"], other_label["weight"]);
}

#[test]
fn unselected_initials_are_muted_with_a_full_copy_shown_on_hover() {
    let surface = rooms_rail();
    let (other_style, other_children) = tile_parts(&surface, "r2");
    let (_, other_label) = face(&other_children, 1);
    let (hover_box, hover_label) = face(&other_children, 2);
    assert_eq!(other_label["tone"], "muted");
    assert_eq!(hover_label["tone"], "default");
    assert_eq!(hover_label["value"], other_label["value"]);
    assert!(other_style.hover_group.is_some());
    assert_eq!(hover_box.reveal_on_hover_group, other_style.hover_group);
}
