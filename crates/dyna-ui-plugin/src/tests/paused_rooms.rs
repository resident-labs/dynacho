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
fn the_rail_and_home_skip_a_paused_room_and_list_it_again_once_resumed() {
    let host = FakeHost::default();
    set_rooms(&host, false, true);
    let rail = drawn(&host, "left_rail");
    assert!(rail.contains("dyna.ui.rail.room.r1"));
    assert!(!rail.contains("dyna.ui.rail.room.r2"));
    let home = drawn(&host, "dyna_home_main");
    assert!(home.contains("dyna.ui.home.room.r1"));
    assert!(!home.contains("dyna.ui.home.room.r2"));

    set_rooms(&host, false, false);
    assert!(drawn(&host, "left_rail").contains("dyna.ui.rail.room.r2"));
    assert!(drawn(&host, "dyna_home_main").contains("dyna.ui.home.room.r2"));
}

#[test]
fn pausing_the_selected_room_selects_home() {
    let host = FakeHost::default();
    act(
        &host,
        "ui.select_session",
        json!({ "room_id": "r2", "session_id": "s2" }),
    );
    seed_studio(&host, json!({ "active_view": "dyna.session" }));
    set_rooms(&host, false, true);
    let rail = render(&host, "left_rail");
    assert_eq!(last_view(&host), "dyna.home");
    assert_eq!(
        variant_of(&rail, "dyna.ui.rail.home"),
        ButtonVariant::Primary
    );
    let sel = selection(&host);
    assert_eq!(sel.active_session_id, None);
}

#[test]
fn a_paused_room_elsewhere_leaves_the_view_alone() {
    let host = FakeHost::default();
    act(&host, "ui.select_room", json!({ "room_id": "r1" }));
    seed_studio(&host, json!({ "active_view": "dyna.rooms" }));
    set_rooms(&host, false, true);
    let calls = host.shell_calls.lock().unwrap().len();
    let rail = render(&host, "left_rail");
    assert_eq!(host.shell_calls.lock().unwrap().len(), calls);
    assert_eq!(
        variant_of(&rail, "dyna.ui.rail.room.r1"),
        ButtonVariant::Primary
    );
}

#[test]
fn the_first_selection_skips_a_paused_room() {
    let host = FakeHost::default();
    set_rooms(&host, true, false);
    assert_eq!(selection(&host).active_room_id.as_deref(), Some("r2"));
}
