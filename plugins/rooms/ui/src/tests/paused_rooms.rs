use super::*;

use nacho_contracts::ui::ButtonVariant;

use super::rail::{act, last_view, render, seed_studio, variant_of};

fn set_rooms(host: &FakeHost, r1_paused: bool, r2_paused: bool) {
    *host.rooms.lock().unwrap() = Some(json!([
        { "id": "r1", "name": "dyna", "paused": r1_paused },
        { "id": "r2", "name": "work", "paused": r2_paused },
    ]));
}

fn drawn(host: &FakeHost, slot: &str) -> String {
    serde_json::to_string(&render(host, slot)).unwrap()
}

#[test]
fn the_rail_skips_a_paused_room_and_lists_it_again_once_resumed() {
    let host = FakeHost::default();
    set_rooms(&host, false, true);
    let rail = drawn(&host, "left_rail");
    assert!(rail.contains("dyna.ui.rail.room.r1"));
    assert!(!rail.contains("dyna.ui.rail.room.r2"));

    set_rooms(&host, false, false);
    assert!(drawn(&host, "left_rail").contains("dyna.ui.rail.room.r2"));
}

fn room_paused(host: &FakeHost) {
    let data = json!({ "room_id": "r2", "paused": true });
    block_on(crate::paused::on_event(host, "dyna.room.paused", data)).unwrap();
}

fn last_notice(host: &FakeHost) -> String {
    block_on(store::notice(host)).unwrap()
}

fn on_a_session_of_a_paused_room(host: &FakeHost) {
    act(
        host,
        "ui.select_session",
        json!({ "room_id": "r2", "session_id": "s2" }),
    );
    seed_studio(host, json!({ "active_view": "dyna.session" }));
    set_rooms(host, false, true);
}

#[test]
fn pausing_the_room_on_screen_selects_home_with_a_notice() {
    let host = FakeHost::default();
    on_a_session_of_a_paused_room(&host);
    room_paused(&host);
    assert_eq!(last_view(&host), "dyna.home");
    assert_eq!(selection(&host).active_session_id, None);
    assert_eq!(last_notice(&host), "Paused work. It's in Settings > Rooms.");
}

#[test]
fn notice_slot_renders_when_present_and_dismiss_clears_it() {
    let host = FakeHost::default();
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    let empty = block_on(api::dispatch(
        &host,
        meta,
        json!({ "slot": "dyna.home.notices" }),
    ))
    .unwrap_err();
    assert_eq!(empty.code, "empty");

    on_a_session_of_a_paused_room(&host);
    room_paused(&host);
    let rendered = drawn(&host, "dyna.home.notices");
    assert!(rendered.contains("Paused work. It's in Settings > Rooms."));
    assert!(rendered.contains("ui.dismiss_notice"));

    act(&host, "ui.dismiss_notice", Value::Null);
    assert_eq!(last_notice(&host), "");
}

#[test]
fn drawing_the_rail_with_the_room_on_screen_paused_writes_nothing() {
    let host = FakeHost::default();
    on_a_session_of_a_paused_room(&host);
    let calls = host.shell_calls.lock().unwrap().len();
    let kv = host.kv.lock().unwrap().clone();
    render(&host, "left_rail");
    assert_eq!(host.shell_calls.lock().unwrap().len(), calls);
    assert_eq!(*host.kv.lock().unwrap(), kv);
}

#[test]
fn other_updates_and_a_paused_room_elsewhere_leave_the_view_alone() {
    let host = FakeHost::default();
    act(&host, "ui.select_room", json!({ "room_id": "r1" }));
    seed_studio(&host, json!({ "active_view": "dyna.rooms" }));
    set_rooms(&host, false, true);
    let calls = host.shell_calls.lock().unwrap().len();
    room_paused(&host);
    let data = json!({ "kind": "room_paused", "plugin_id": "dyna.rooms" });
    block_on(crate::paused::on_event(&host, topics::UI_UPDATED, data)).unwrap();
    assert_eq!(host.shell_calls.lock().unwrap().len(), calls);
    assert_eq!(last_notice(&host), "");
    let rail = render(&host, "left_rail");
    assert_eq!(
        variant_of(&rail, "dyna.ui.rail.room.r1"),
        ButtonVariant::Primary
    );
}

#[test]
fn resuming_or_opening_a_room_clears_the_notice() {
    let host = FakeHost::default();
    on_a_session_of_a_paused_room(&host);
    room_paused(&host);
    set_rooms(&host, false, false);
    room_paused(&host);
    assert_eq!(last_notice(&host), "");

    on_a_session_of_a_paused_room(&host);
    room_paused(&host);
    act(&host, "ui.select_room", json!({ "room_id": "r1" }));
    assert_eq!(last_notice(&host), "");
}

#[test]
fn the_first_selection_skips_a_paused_room() {
    let host = FakeHost::default();
    set_rooms(&host, true, false);
    assert_eq!(selection(&host).active_room_id.as_deref(), Some("r2"));
}

#[test]
fn ui_updated_is_not_handled_even_with_the_room_on_screen_paused() {
    let host = FakeHost::default();
    on_a_session_of_a_paused_room(&host);
    let calls = host.shell_calls.lock().unwrap().len();
    let kv = host.kv.lock().unwrap().clone();
    let data = json!({ "kind": "selection", "plugin_id": "dyna.ui" });
    block_on(crate::paused::on_event(&host, topics::UI_UPDATED, data)).unwrap();
    assert_eq!(host.shell_calls.lock().unwrap().len(), calls);
    assert_eq!(*host.kv.lock().unwrap(), kv);
}
