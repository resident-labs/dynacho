use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{Align, Axis, NodeStyle, TextSize, UiNode, UiTone};
use serde_json::Value;

use crate::chat::nodes;

pub(super) fn row(event: &SessionEvent) -> Option<UiNode> {
    let text = event.payload.get("text").and_then(Value::as_str)?;
    if text.trim().is_empty() {
        return None;
    }
    Some(plain_row("info", text))
}

pub(super) fn plain_row(icon: &str, label: &str) -> UiNode {
    let chevron_spacer = nodes::boxed(
        NodeStyle {
            width: Some(14),
            ..NodeStyle::default()
        },
        Vec::new(),
    );
    let glyph = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(16),
            align: Some(Align::Center),
            ..NodeStyle::default()
        },
        vec![UiNode::Icon {
            name: icon.to_owned(),
            size: Some(14),
            tone: UiTone::Muted,
            color: None,
        }],
    );
    let text = nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![nodes::text(label, TextSize::Xs, UiTone::Muted)],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Start),
            gap: Some(8),
            padding_x: Some(8),
            padding_y: Some(4),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        vec![chevron_spacer, glyph, text],
    )
}
