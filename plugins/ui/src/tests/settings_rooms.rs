use super::*;

use super::rail::{act, render};
use super::settings::seed_accounts;

fn seed_rooms(host: &FakeHost) {
    *host.rooms.lock().unwrap() = Some(json!([
        { "id": "r1", "name": "dyna", "paused": false, "approval_required": true },
        { "id": "r2", "name": "work", "paused": false },
        { "id": "r3", "name": "old", "paused": true },
    ]));
}

fn open_rooms_tab(host: &FakeHost) {
    seed_rooms(host);
    act(host, "ui.set_settings_tab", json!({ "tab": "rooms" }));
}

fn settings(host: &FakeHost) -> Value {
    serde_json::to_value(render(host, crate::shell::SLOT_SETTINGS)).unwrap()
}

pub(super) fn find<'a>(node: &'a Value, key: &str, value: &str) -> Option<&'a Value> {
    if node[key] == value {
        return Some(node);
    }
    let children = node.as_object().into_iter().flat_map(|map| map.values());
    for child in children {
        let nested: Vec<&Value> = match child {
            Value::Array(items) => items.iter().collect(),
            Value::Object(_) => vec![child],
            _ => Vec::new(),
        };
        for item in nested {
            if let Some(found) = find(item, key, value) {
                return Some(found);
            }
        }
    }
    None
}

fn update_calls(host: &FakeHost) -> Vec<Value> {
    let calls = host.owner_calls.lock().unwrap();
    let mut updates = Vec::new();
    for (method, input) in calls.iter() {
        if method == "service.dyna_rooms.update_room" {
            updates.push(input.clone());
        }
    }
    updates
}

#[test]
fn rooms_comes_last_after_appearance_accounts_and_profiles_with_its_count() {
    let host = FakeHost::default();
    seed_accounts(&host);
    host.settings_sections.lock().unwrap().push(json!({
        "id": "profiles",
        "plugin_id": "dyna.profiles",
        "label": "Profiles",
        "icon": "sliders-horizontal",
        "slot": "settings:dyna-profiles",
    }));
    seed_rooms(&host);
    let rendered = serde_json::to_string(&settings(&host)).unwrap();
    let mut order = Vec::new();
    for tab in ["appearance", "accounts", "profiles", "rooms"] {
        order.push(rendered.find(&format!("settings-tab-{tab}")).unwrap());
    }
    assert!(order.is_sorted(), "{order:?}");
    let tree = settings(&host);
    let tab = find(&tree, "id", "settings-tab-rooms").unwrap();
    assert_eq!(tab["title"], "Rooms");
    assert_eq!(tab["badge"], "3");
    let appearance = find(&tree, "id", "settings-tab-appearance").unwrap();
    assert_eq!(appearance["badge"], "Dark");
}

#[test]
fn the_list_shows_every_room_and_marks_the_paused_one() {
    let host = FakeHost::default();
    open_rooms_tab(&host);
    let tree = settings(&host);
    assert!(find(&tree, "value", "ROOMS · 3").is_some());
    for (id, name) in [("r1", "dyna"), ("r2", "work"), ("r3", "old")] {
        let row = find(&tree, "id", &format!("dyna.ui.settings.room.{id}")).unwrap();
        assert_eq!(row["action_id"], "ui.open_room_settings");
        assert_eq!(row["payload"]["room_id"], id);
        assert!(find(row, "value", name).is_some(), "{name}");
        let paused = find(row, "value", "Paused");
        assert_eq!(paused.is_some(), id == "r3", "{id}");
    }
    assert_eq!(find(&tree, "value", "Paused").unwrap()["tone"], "muted");
    assert!(find(&tree, "action_id", "ui.rename_room").is_none());
}

#[test]
fn an_open_room_shows_its_name_approval_and_pause() {
    let host = FakeHost::default();
    open_rooms_tab(&host);
    act(&host, "ui.open_room_settings", json!({ "room_id": "r1" }));
    let tree = settings(&host);
    let input = find(&tree, "field_id", "dyna.ui.settings.room-name.r1").unwrap();
    assert_eq!(input["type"], "text_input");
    assert_eq!(input["value"], "dyna");
    assert_eq!(input["submit_action"], "ui.rename_room");
    let toggle = find(&tree, "id", "dyna.ui.settings.room-approval").unwrap();
    assert_eq!(toggle["checked"], true);
    assert_eq!(toggle["action_id"], "ui.set_room_approval");
    assert_eq!(toggle["payload"]["room_id"], "r1");
    let pause = find(&tree, "id", "dyna.ui.settings.room-pause").unwrap();
    assert_eq!(pause["label"], "Pause room");
    assert_eq!(pause["service"], "service.dyna_rooms_ui");
    assert_eq!(pause["plugin_id"], "dyna.rooms-ui");
    assert_eq!(pause["action_id"], "rooms.set_paused");
    assert_eq!(pause["payload"], json!({ "room_id": "r1", "paused": true }));
    assert!(find(&tree, "value", "Delete room").is_none());
}

#[test]
fn a_paused_room_offers_resume_and_its_approval_is_off() {
    let host = FakeHost::default();
    open_rooms_tab(&host);
    act(&host, "ui.open_room_settings", json!({ "room_id": "r3" }));
    let tree = settings(&host);
    let pause = find(&tree, "id", "dyna.ui.settings.room-pause").unwrap();
    assert_eq!(pause["label"], "Resume room");
    assert_eq!(
        pause["payload"],
        json!({ "room_id": "r3", "paused": false })
    );
    let toggle = find(&tree, "id", "dyna.ui.settings.room-approval").unwrap();
    assert_eq!(toggle["checked"], false);
}

#[test]
fn opening_the_open_room_again_closes_it() {
    let host = FakeHost::default();
    open_rooms_tab(&host);
    act(&host, "ui.open_room_settings", json!({ "room_id": "r2" }));
    assert!(
        find(
            &settings(&host),
            "field_id",
            "dyna.ui.settings.room-name.r2"
        )
        .is_some()
    );
    act(&host, "ui.open_room_settings", json!({ "room_id": "r2" }));
    assert!(find(&settings(&host), "action_id", "ui.rename_room").is_none());
}

#[test]
fn renaming_sends_update_room_with_the_typed_name() {
    let host = FakeHost::default();
    open_rooms_tab(&host);
    act(&host, "ui.open_room_settings", json!({ "room_id": "r2" }));
    let field = "dyna.ui.settings.room-name.r2";
    act(
        &host,
        "ui.rename_room",
        json!({ "value": "office", "text": "office", "field_id": field }),
    );
    act(
        &host,
        "ui.rename_room",
        json!({ "fields": { "dyna.ui.settings.room-name.r2": "studio" } }),
    );
    assert_eq!(
        update_calls(&host),
        vec![
            json!({ "room_id": "r2", "name": "office" }),
            json!({ "room_id": "r2", "name": "studio" }),
        ]
    );
}

#[test]
fn flipping_the_switch_sends_update_room_with_approval() {
    let host = FakeHost::default();
    open_rooms_tab(&host);
    act(
        &host,
        "ui.set_room_approval",
        json!({ "room_id": "r2", "checked": true }),
    );
    assert_eq!(
        update_calls(&host),
        vec![json!({ "room_id": "r2", "approval_required": true })]
    );
}

#[test]
fn renaming_with_no_open_room_sends_nothing() {
    let host = FakeHost::default();
    open_rooms_tab(&host);
    let meta = CallMeta {
        service: SERVICE,
        method: "ui_action",
    };
    let req = action_req("ui.rename_room", json!({ "text": "office" }));
    let res: UiActionRes = decode(block_on(api::dispatch(&host, meta, req)).unwrap()).unwrap();
    assert!(!res.ok);
    assert!(update_calls(&host).is_empty());
}
