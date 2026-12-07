use nacho_contracts::ui::{Axis, UiNode, UiSurface};

use super::*;

async fn page(host: &FakeHost) -> UiSurface {
    let value = owner_call(host, "render_ui", json!({ "slot": "dyna_rooms_session" }))
        .await
        .unwrap();
    decode(value).unwrap()
}

fn clock_row_text_cell(node: &UiNode) -> Option<&[UiNode]> {
    match node {
        UiNode::Box { style, children } => {
            if style.axis == Axis::Horizontal
                && let [
                    _,
                    UiNode::Box {
                        children: glyph, ..
                    },
                    UiNode::Box { children: text, .. },
                ] = children.as_slice()
                && matches!(glyph.as_slice(), [UiNode::Icon { name, .. }] if name == "clock")
            {
                return Some(text);
            }
            children.iter().find_map(clock_row_text_cell)
        }
        UiNode::Scroll { children, .. } => children.iter().find_map(clock_row_text_cell),
        _ => None,
    }
}

#[tokio::test]
async fn a_deferred_session_shows_one_waiting_for_quota_row() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    let retry_at = host.now_ms() + 3_600_000;
    host.rooms_kv_put(
        "dyna_rooms_sess",
        &format!("sess:{}", lead.session.id),
        json!({
            "availability_wait": {
                "provider_id": "mock",
                "model": "default",
                "retry_at_ms": retry_at
            }
        }),
    )
    .await;

    let surface = page(&host).await;
    let rendered = serde_json::to_string(&surface).unwrap();

    assert_eq!(
        rendered.matches("Waiting for mock quota").count(),
        1,
        "one live status row names the provider: {rendered}"
    );
    let text = clock_row_text_cell(&surface.root).expect("expected a clock row");
    let [UiNode::Box { style, children }] = text else {
        panic!("expected one text column beside the clock: {text:?}");
    };
    assert_eq!(style.axis, Axis::Vertical);
    let [
        UiNode::RichText { value: heading, .. },
        UiNode::RichText { value: hint, .. },
    ] = children.as_slice()
    else {
        panic!("expected both the wait heading and hint in the clock row's text column");
    };
    assert_eq!(heading, "Waiting for mock quota · until 11:13 PM");
    assert_eq!(
        hint,
        "Clear the limit in Settings > Accounts to retry sooner."
    );
    assert!(
        rendered.contains("No messages yet"),
        "it still shows the empty log"
    );
    assert!(!rendered.contains("turn failed"));
}

#[tokio::test]
async fn a_multi_day_wait_shows_the_date_and_the_way_out() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    let retry_at = host.now_ms() + 2 * 86_400_000;
    host.rooms_kv_put(
        "dyna_rooms_sess",
        &format!("sess:{}", lead.session.id),
        json!({
            "availability_wait": {
                "provider_id": "claude",
                "model": "sonnet",
                "retry_at_ms": retry_at
            }
        }),
    )
    .await;

    let rendered = serde_json::to_string(&page(&host).await).unwrap();

    assert!(rendered.contains("Waiting for claude quota"), "{rendered}");
    assert!(
        rendered.contains("until Nov 16, 10:13 PM"),
        "a wait past today carries the date: {rendered}"
    );
    assert!(
        rendered.contains("to retry sooner"),
        "the row tells the owner how to clear it: {rendered}"
    );
}

#[tokio::test]
async fn a_session_without_a_wait_shows_no_quota_row() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));

    let rendered = serde_json::to_string(&page(&host).await).unwrap();

    assert!(!rendered.contains("Waiting for"), "{rendered}");
}
