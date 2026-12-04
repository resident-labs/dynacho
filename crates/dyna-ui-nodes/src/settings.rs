use nacho_contracts::ui::{
    Align, Axis, BorderSide, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};

use crate::{bold, boxed, column, icon, text};

pub fn section_title(title: &str, subtitle: &str) -> UiNode {
    column(
        4,
        vec![
            bold(title, TextSize::Lg, UiTone::Default),
            text(subtitle, TextSize::Xs, UiTone::Muted),
        ],
    )
}

pub fn group_heading(label: &str) -> UiNode {
    bold(label, TextSize::Xs, UiTone::Muted)
}

pub fn group(heading: UiNode, items: Vec<UiNode>) -> UiNode {
    let mut rows = Vec::new();
    for (idx, item) in items.into_iter().enumerate() {
        if idx > 0 {
            rows.push(UiNode::Divider);
        }
        rows.push(item);
    }
    let card = boxed(
        NodeStyle {
            axis: Axis::Vertical,
            radius: Some(12),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        rows,
    );
    column(8, vec![heading, card])
}

pub fn icon_tile(name: &str, muted: bool) -> UiNode {
    let tone = if muted {
        UiTone::Muted
    } else {
        UiTone::Default
    };
    boxed(
        NodeStyle {
            width: Some(32),
            height: Some(32),
            radius: Some(8),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            align: Some(Align::Center),
            justify: Some(Justify::Center),
            ..NodeStyle::default()
        },
        vec![icon(name, 15, tone)],
    )
}

pub fn field_group(
    label: &str,
    hint: Option<&str>,
    control: UiNode,
    error: Option<&str>,
) -> UiNode {
    let mut header = vec![bold(label, TextSize::Xs, UiTone::Default)];
    if let Some(hint) = hint {
        header.push(text(hint, TextSize::Xs, UiTone::Muted));
    }
    let mut children = vec![column(2, header), control];
    if let Some(error) = error {
        children.push(text(error, TextSize::Xs, UiTone::Danger));
    }
    column(6, children)
}
