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
fn room_settings_shows_empty_machines_state_when_none_enrolled() {
    let host = FakeHost::default();
    open_room(&host, "r1");
    let tree = settings(&host);
    assert!(find(&tree, "value", "Machines").is_some());
    assert_eq!(
        find(&tree, "value", "No machines enrolled yet.").unwrap()["tone"],
        "muted"
    );
}

#[test]
fn room_settings_renders_machines_badges_and_toggles_eligibility() {
    let host = FakeHost::default();
    *host.machines.lock().unwrap() = Some(json!([
        {
            "record": {
                "enrollment_id": "mch_1",
                "slug": "ovh-rise5",
                "label": "OVH Rise 5",
                "state": "active",
                "exec_ssh": { "destination": "100.64.0.10", "port": 22, "user": "dyna" }
            }
        },
        {
            "record": {
                "enrollment_id": "mch_2",
                "slug": "mac-studio",
                "label": "Mac Studio",
                "state": "draining",
                "exec_ssh": { "destination": "100.64.0.11", "port": 2222, "user": "aria" }
            }
        }
    ]));
    open_room(&host, "r1");
    let tree = settings(&host);
    assert!(find(&tree, "value", "OVH Rise 5").is_some());
    assert!(find(&tree, "value", "ovh-rise5 · dyna@100.64.0.10:22").is_some());
    assert!(find(&tree, "label", "Draining").is_some());

    let toggle_id = "dyna.ui.settings.room-machine.r1.mch_1";
    let toggle = find(&tree, "id", toggle_id).unwrap();
    assert_eq!(toggle["checked"], false);
    assert_eq!(toggle["action_id"], "ui.set_room_machine_eligibility");

    act(
        &host,
        "ui.set_room_machine_eligibility",
        json!({
            "room_id": "r1",
            "enrollment_id": "mch_1",
            "checked": true
        }),
    );
    let updated = settings(&host);
    assert_eq!(find(&updated, "id", toggle_id).unwrap()["checked"], true);
}
