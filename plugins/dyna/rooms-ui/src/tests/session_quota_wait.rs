use nacho_contracts::ui::{Axis, ButtonVariant, UiNode, UiSurface, UiTone};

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
async fn quota_status_shows_the_known_reset_or_explains_that_none_is_known() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let session_id = &created.root_session.id;
    host.set_selection(Some(room_id), Some(session_id));
    assert!(clock_row_text_cell(&page(&host).await.root).is_none());

    for (retry_at_ms, expected_reset) in [
        (Some(host.now_ms() + 3_600_000), "Resets 11:13 PM"),
        (
            Some(host.now_ms() + 2 * 86_400_000),
            "Resets Nov 16, 10:13 PM",
        ),
        (None, "Reset time unknown"),
    ] {
        host.rooms_kv_put(
            &format!("dyna_rooms_work_{room_id}"),
            &format!("quota_wait/{session_id}"),
            json!({
                "provider_id": "mock",
                "provider_name": "Mock Provider",
                "retry_at_ms": retry_at_ms,
            }),
        )
        .await;
        let surface = page(&host).await;
        let rendered = serde_json::to_string(&surface).unwrap();
        assert_eq!(
            rendered.matches("Waiting for Mock Provider quota").count(),
            1
        );
        let badge = UiNode::Badge {
            label: "waiting".to_owned(),
            tone: UiTone::Warning,
        };
        assert!(rendered.contains(&serde_json::to_string(&badge).unwrap()));
        assert_quota_row(&surface.root, expected_reset);
    }
}

fn assert_quota_row(root: &UiNode, expected_reset: &str) {
    let text = clock_row_text_cell(root).expect("expected a clock row");
    let [UiNode::Box { style, children }] = text else {
        panic!("expected a single text column beside the clock: {text:?}");
    };
    assert_eq!(style.axis, Axis::Vertical);
    assert_eq!(style.gap, Some(8));
    let [
        UiNode::Box {
            style: lines_style,
            children: lines,
        },
        UiNode::ActionButton {
            label: Some(label),
            variant: ButtonVariant::Secondary,
            service,
            plugin_id,
            action_id,
            payload,
            disabled: false,
            ..
        },
    ] = children.as_slice()
    else {
        panic!("expected the wait lines above the accounts button");
    };
    assert_eq!(lines_style.axis, Axis::Vertical);
    assert_eq!(lines_style.gap, Some(2));
    let [
        UiNode::RichText { value: heading, .. },
        UiNode::RichText { value: reset, .. },
    ] = lines.as_slice()
    else {
        panic!("expected heading and reset lines: {lines:?}");
    };
    assert_eq!(heading, "Waiting for Mock Provider quota");
    assert_eq!(reset, expected_reset);
    assert_eq!(label, "Open Accounts");
    assert_eq!(service, crate::ui::UI_SERVICE);
    assert_eq!(plugin_id, ID);
    assert_eq!(action_id, "ui.set_settings_tab");
    assert_eq!(payload, &json!({ "tab": "accounts" }));
}
