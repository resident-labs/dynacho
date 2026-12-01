use nacho_contracts::ui::{
    Align, AnimationEasing, AnimationKind, AnimationSpec, Axis, BorderSide, Justify, NodeStyle,
    SurfaceBg, TextSize, UiNode, UiTone,
};

pub(crate) use crate::chat::nodes::{bold, boxed, row, text};

pub(crate) fn frame(children: Vec<UiNode>) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            width: Some(312),
            full_height: true,
            justify: Some(Justify::Start),
            padding_x: Some(12),
            padding_y: Some(12),
            ..NodeStyle::default()
        },
        children: vec![card(children)],
    }
}

pub(crate) fn card(children: Vec<UiNode>) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            max_height_pct: Some(100),
            bg: Some(SurfaceBg::Panel),
            border: Some(BorderSide::All),
            radius: Some(12),
            animation: Some(AnimationSpec {
                kind: AnimationKind::SlideLeft,
                duration_ms: 160,
                easing: AnimationEasing::EaseOut,
                repeat: false,
                live: false,
            }),
            ..NodeStyle::default()
        },
        children,
    }
}

pub(crate) fn figure(label: &str, value: &str) -> UiNode {
    boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![
            text(label, TextSize::Xs, UiTone::Muted),
            mono(value, TextSize::Xs, UiTone::Muted),
        ],
    )
}

pub(crate) fn mono(value: impl Into<String>, size: TextSize, tone: UiTone) -> UiNode {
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

pub(crate) fn icon(name: &str, size: u16, tone: UiTone) -> UiNode {
    UiNode::Icon {
        name: name.to_owned(),
        size: Some(size),
        tone,
        color: None,
    }
}

pub(crate) fn header_style() -> NodeStyle {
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
