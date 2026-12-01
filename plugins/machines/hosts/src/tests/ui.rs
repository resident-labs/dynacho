use nacho_contracts::topics;
use nacho_contracts::ui::UiSurface;

use super::*;
use crate::ui::reserved_percent;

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
fn a_healthy_machine_shows_its_name_and_reserved_percentages_only() {
    let host = FakeHost::default();
    seed_host(&host, make_host("local", 4000, 8192, true));
    reserve(&host, "r1", "local");
    let rendered = render(&host, "home_cards").unwrap();
    assert!(rendered.contains("MACHINES"));
    assert!(rendered.contains("CPU 25% · Mem 25% reserved"));
    assert!(rendered.contains("\"tone\":\"success\""));
    for absent in ["badge", "progress", "\"up\"", "agents on", "1000", "8192"] {
        assert!(!rendered.contains(absent), "{absent}");
    }
}

#[test]
fn percentages_are_whole_numbers_of_what_is_reserved() {
    assert_eq!(reserved_percent(2000, 3000), Some(33));
    assert_eq!(reserved_percent(1000, 3000), Some(67));
    assert_eq!(reserved_percent(0, 4000), Some(100));
    assert_eq!(reserved_percent(5000, 4000), Some(0));
    assert_eq!(reserved_percent(0, 0), None);
}

#[test]
fn only_the_exception_gets_a_muted_word() {
    let host = FakeHost::default();
    seed_host(&host, make_host("local", 4000, 8192, true));
    let mut far = make_host("far", 2000, 4096, false);
    far.agents_enabled = false;
    seed_host(&host, far);
    let rendered = render(&host, "home_cards").unwrap();
    assert!(rendered.contains("\"value\":\"Down · Agents off\""));
    assert!(rendered.contains("\"tone\":\"danger\""));
    assert_eq!(rendered.matches("Down").count(), 1);
    assert_eq!(rendered.matches("Agents off").count(), 1);
    assert!(!rendered.contains("badge"));
    assert_eq!(rendered.matches("reserved").count(), 1);
}

#[test]
fn a_host_with_zero_totals_shows_only_its_name() {
    let host = FakeHost::default();
    seed_host(&host, make_host("local", 0, 0, true));
    let rendered = render(&host, "home_cards").unwrap();
    assert!(rendered.contains("local"));
    assert!(!rendered.contains("CPU"));
    assert!(!rendered.contains("Mem"));
}

#[test]
fn no_hosts_shows_a_muted_line_and_another_slot_is_an_error() {
    let host = FakeHost::default();
    let rendered = render(&host, "home_cards").unwrap();
    assert!(rendered.contains("MACHINES"));
    assert!(rendered.contains("No machines registered"));
    seed_host(&host, make_host("local", 4000, 8192, true));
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
    let _ = ok(
        &host,
        "add_host",
        json!({ "id": "ovh", "label": "OVH", "ssh_target": "dyna@ovh" }),
    );
    assert_eq!(ui_updates(&host), 1);
    reserve(&host, "r1", "ovh");
    assert_eq!(ui_updates(&host), 2);
    let _ = ok(&host, "renew", json!({ "reservation_id": "r1" }));
    assert_eq!(ui_updates(&host), 2);
    let _ = ok(&host, "release", json!({ "reservation_id": "r1" }));
    let _ = ok(
        &host,
        "set_agents",
        json!({ "host_id": "ovh", "enabled": false }),
    );
    let _ = ok(&host, "remove_host", json!({ "id": "ovh" }));
    assert_eq!(ui_updates(&host), 5);
    let _ = call(&host, "reserve", json!({ "reservation_id": "" }));
    assert_eq!(ui_updates(&host), 5);
}

#[test]
fn rendering_calls_only_storage() {
    let host = FakeHost::default();
    seed_host(&host, make_host("local", 4000, 8192, true));
    let _ = render(&host, "home_cards").unwrap();
    assert!(host.calls().iter().all(|(service, _, _)| service == services::STORAGE));
}
