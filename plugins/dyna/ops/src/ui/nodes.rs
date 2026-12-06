pub(super) use dyna_ui_nodes::{bold, boxed, grow, row, text};
use nacho_contracts::ui::{TextSize, UiNode, UiTone};

pub(super) fn mono(value: impl Into<String>, size: TextSize, tone: UiTone) -> UiNode {
    UiNode::RichText {
        value: value.into(),
        size,
        tone,
        bold: false,
        mono: true,
        color: None,
        size_px: None,
        weight: None,
    }
}
