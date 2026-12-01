use super::*;

use nacho_contracts::ui::UiSurface;

fn render_home(host: &FakeHost) -> String {
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    let surface: UiSurface = decode(
        block_on(api::dispatch(
            host,
            meta,
            json!({ "slot": "dyna_home_main" }),
        ))
        .unwrap(),
    )
    .unwrap();
    serde_json::to_string(&surface).unwrap()
}

#[test]
fn home_shows_the_dyna_home_slot_nodes_below_the_room_list() {
    let host = FakeHost::default();
    *host.home_slot.lock().unwrap() = Some(vec![
        json!({ "type": "text", "value": "Machines card", "tone": "default", "bold": false }),
    ]);
    let rendered = render_home(&host);
    let rooms = rendered.rfind("ui.select_room").unwrap();
    let card = rendered.find("Machines card").unwrap();
    assert!(rooms < card);
}

#[test]
fn a_failing_slot_leaves_the_room_list_intact() {
    let host = FakeHost::default();
    let rendered = render_home(&host);
    assert_eq!(rendered.matches("ui.select_room").count(), 2);
    assert!(!rendered.contains("Machines card"));
}

#[test]
fn the_session_count_is_singular_for_one() {
    assert_eq!(crate::home::session_count_label(0), "0 sessions");
    assert_eq!(crate::home::session_count_label(1), "1 session");
    assert_eq!(crate::home::session_count_label(2), "2 sessions");
}

#[test]
fn the_session_count_is_muted_text_not_a_chip() {
    let host = FakeHost::default();
    let rendered = render_home(&host);
    assert!(rendered.contains("\"value\":\"2 sessions\",\"size\":\"xs\",\"tone\":\"muted\""));
    assert!(!rendered.contains("\"label\":\"2 sessions\""));
}
