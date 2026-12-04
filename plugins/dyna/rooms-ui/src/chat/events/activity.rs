use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{TextSize, UiNode, UiTone};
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
    nodes::plain_activity_row(
        icon,
        nodes::text(label, TextSize::Xs, UiTone::Muted),
        None,
        Some(nodes::slide_up()),
    )
}
