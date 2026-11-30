use nacho_contracts::topics;
use nacho_contracts::ui::UiSurface;

use super::*;

fn render(host: &FakeHost, slot: &str) -> Result<String, HostError> {
    let value = call(host, "render_ui", json!({ "slot": slot }))?;
    let surface: UiSurface = decode(value)?;
    Ok(serde_json::to_string(&surface).unwrap())
}

fn reserve(host: &FakeHost, id: &str, host_id: &str) {
    let _ = ok(
        host,
        "reserve",
        json!({ "reservation_id": id, "host_id": host_id, "cpu_milli": 1000, "memory_mb": 2048 }),
    );
}

#[test]
fn the_card_shows_each_hosts_state_boxes_and_reserved_bars() {
    let host = FakeHost::default();
    register(&host, make_host("local", 4000, 8192, true));
    let mut down = make_host("far", 2000, 4096, false);
    down.agents_enabled = false;
    register(&host, down);
    reserve(&host, "r1", "local");
    let one = render(&host, "dyna.home").unwrap();
    assert!(one.contains("1 box\""));
    assert!(!one.contains("1 boxes"));
    reserve(&host, "r2", "local");
    let rendered = render(&host, "dyna.home").unwrap();
    assert!(rendered.contains("Machines"));
    assert!(rendered.contains("\"up\""));
    assert!(rendered.contains("\"down\""));
    assert!(rendered.contains("agents off"));
    assert!(rendered.contains("2 boxes"));
    assert!(rendered.contains("0 boxes"));
    assert!(rendered.contains("\"value\":2000,\"max\":4000,\"label\":\"CPU reserved\""));
    assert!(rendered.contains("\"value\":4096,\"max\":8192,\"label\":\"Memory reserved\""));
}

#[test]
fn a_host_with_zero_totals_has_no_bars() {
    let host = FakeHost::default();
    register(&host, make_host("local", 0, 0, true));
    let rendered = render(&host, "dyna.home").unwrap();
    assert!(rendered.contains("\"up\""));
    assert!(!rendered.contains("progress"));
}

#[test]
fn no_hosts_shows_a_muted_line_and_another_slot_is_an_error() {
    let host = FakeHost::default();
    let rendered = render(&host, "dyna.home").unwrap();
    assert!(rendered.contains("Machines"));
    assert!(rendered.contains("No machines registered"));
    register(&host, make_host("local", 4000, 8192, true));
    assert_eq!(
        render(&host, "status_bar").unwrap_err().code,
        "unknown_slot"
    );
}

#[test]
fn changes_to_hosts_and_reservations_emit_ui_updated() {
    let host = FakeHost::default();
    let ui_updates = |host: &FakeHost| {
        host.emitted()
            .iter()
            .filter(|topic| *topic == topics::UI_UPDATED)
            .count()
    };
    register(&host, make_host("local", 4000, 8192, true));
    assert_eq!(ui_updates(&host), 1);
    reserve(&host, "r1", "local");
    assert_eq!(ui_updates(&host), 2);
    let _ = ok(&host, "renew", json!({ "reservation_id": "r1" }));
    assert_eq!(ui_updates(&host), 2);
    let _ = ok(&host, "release", json!({ "reservation_id": "r1" }));
    let _ = ok(
        &host,
        "set_agents",
        json!({ "host_id": "local", "enabled": false }),
    );
    let _ = ok(&host, "unregister", json!({ "id": "local" }));
    assert_eq!(ui_updates(&host), 5);
    let _ = call(&host, "reserve", json!({ "reservation_id": "" }));
    assert_eq!(ui_updates(&host), 5);
}

#[test]
fn rendering_calls_only_storage_and_kernel_status() {
    let host = FakeHost::default();
    register(&host, make_host("local", 4000, 8192, true));
    let _ = render(&host, "dyna.home").unwrap();
    assert!(host.calls().iter().all(|(service, _, _)| {
        service == services::STORAGE || service == services::KERNEL_CONTROL
    }));
}
