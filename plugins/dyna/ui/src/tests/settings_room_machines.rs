use super::*;

use super::rail::{act, render};
use super::settings_rooms::find;

fn open_room(host: &FakeHost, room_id: &str) {
    *host.rooms.lock().unwrap() = Some(json!([
        { "id": "r1", "name": "dyna", "paused": false, "approval_required": true },
        { "id": "r2", "name": "work", "paused": false },
    ]));
    act(host, "ui.set_settings_tab", json!({ "tab": "rooms" }));
    act(host, "ui.open_room_settings", json!({ "room_id": room_id }));
}

fn settings(host: &FakeHost) -> Value {
    serde_json::to_value(render(host, crate::shell::SLOT_SETTINGS)).unwrap()
}

#[test]
fn room_settings_renders_contributed_slot_provider_and_removes_when_unregistered() {
    let host = FakeHost::default();
    host.slot_providers.lock().unwrap().push(json!({
        "id": "ext.room-machines",
        "service": "service.ext_room_machines",
        "slot": "room_settings",
        "priority": 10
    }));
    host.slot_provider_surfaces.lock().unwrap().insert(
        "service.ext_room_machines".to_owned(),
        json!({
            "id": "ext.room-machines",
            "plugin_id": "ext.room-machines",
            "service": "service.ext_room_machines",
            "priority": 10,
            "root": {
                "type": "text",
                "value": "Contributed Machines Section",
                "size": "xs",
                "tone": "default",
                "bold": false,
                "mono": false
            }
        }),
    );
    open_room(&host, "r1");
    let tree = settings(&host);
    assert!(find(&tree, "value", "Contributed Machines Section").is_some());
    let calls = host.owner_calls.lock().unwrap().clone();
    assert!(calls.iter().any(|(name, payload)| {
        name == "service.ext_room_machines.render_ui"
            && payload["slot"] == "room_settings"
            && payload["room_id"] == "r1"
    }));

    host.slot_providers.lock().unwrap().clear();
    let without_provider = settings(&host);
    assert!(find(&without_provider, "value", "Contributed Machines Section").is_none());
}
