pub(super) use dyna_ui_nodes::{bold, boxed, column, grow, icon, row, text};
use nacho_contracts::ui::{Align, Axis, BorderSide, Justify, NodeStyle, TextSize, UiNode, UiTone};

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

pub(super) fn header_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Horizontal,
        height: Some(40),
        padding_x: Some(8),
        border: Some(BorderSide::Bottom),
        align: Some(Align::Center),
        justify: Some(Justify::Start),
        ..NodeStyle::default()
    }
}
