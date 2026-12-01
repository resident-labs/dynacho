use nacho_contracts::ui::{Align, Axis, Justify, NodeStyle, TextSize, UiNode, UiTone};

pub(crate) fn boxed(style: NodeStyle, children: Vec<UiNode>) -> UiNode {
    UiNode::Box { style, children }
}

pub(crate) fn row(gap: u16, children: Vec<UiNode>) -> UiNode {
    UiNode::Row { gap, children }
}

pub(crate) fn label(value: impl Into<String>, size: TextSize, tone: UiTone, bold: bool) -> UiNode {
    UiNode::RichText {
        value: value.into(),
        size,
        tone,
        bold,
        mono: false,
        color: None,
        size_px: None,
        weight: None,
    }
}

pub(crate) fn icon(name: &str, size: u16, tone: UiTone) -> UiNode {
    UiNode::Icon {
        name: name.to_owned(),
        size: Some(size),
        tone,
        color: None,
    }
}

pub(crate) fn bar_style(height: u16) -> NodeStyle {
    NodeStyle {
        axis: Axis::Horizontal,
        height: Some(height),
        align: Some(Align::Center),
        justify: Some(Justify::Between),
        ..NodeStyle::default()
    }
}
