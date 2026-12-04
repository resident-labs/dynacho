pub(crate) use dyna_ui_nodes::{
    Action, Dropdown, MenuItem, bold, boxed, column, field_group, group, group_heading, grow,
    justify_row, row, section_title, text,
};
use dyna_ui_nodes::{badge, icon, icon_tile, slide_up};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, Justify, NodeStyle, OverflowMode, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::Value;

use crate::manifest::{ID, SERVICE};

pub(crate) fn text_input(field_id: &str, placeholder: &str, value: &str) -> UiNode {
    grow(UiNode::TextInput {
        field_id: field_id.to_owned(),
        placeholder: placeholder.to_owned(),
        value: value.to_owned(),
        icon: None,
        shortcut_hint: None,
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: None,
    })
}

pub(crate) struct Row {
    pub id: String,
    pub icon: String,
    pub title: String,
    pub badge: Option<(String, UiTone)>,
    pub subtitle: String,
    pub detail: Option<String>,
    pub muted_icon: bool,
    pub expanded: bool,
    pub action: Option<(&'static str, Value)>,
    pub trailing: Option<UiNode>,
    pub panel: Option<UiNode>,
}

pub(crate) fn list_row(mut item: Row) -> UiNode {
    let panel = item.panel.take();
    let mut blocks = vec![row_header(item)];
    blocks.extend(panel);
    column(0, blocks)
}

fn hbox(gap: u16, grow: bool, children: Vec<UiNode>) -> UiNode {
    boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(gap),
            align: Some(Align::Center),
            flex_grow: grow.then_some(1),
            ..NodeStyle::default()
        },
        children,
    )
}

fn title_line(children: Vec<UiNode>) -> UiNode {
    boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(8),
            height: Some(20),
            align: Some(Align::Center),
            overflow: Some(OverflowMode::Visible),
            ..NodeStyle::default()
        },
        children,
    )
}

fn row_right(item: &mut Row) -> UiNode {
    let mut right = Vec::new();
    right.extend(item.trailing.take());
    if item.action.is_some() {
        let chevron = if item.expanded {
            "chevron-down"
        } else {
            "chevron-right"
        };
        right.push(icon(chevron, 14, UiTone::Muted));
    }
    hbox(8, false, right)
}

fn row_header(mut item: Row) -> UiNode {
    let tile = icon_tile(&item.icon, item.muted_icon);
    let right = row_right(&mut item);
    let mut title_row = vec![bold(item.title.as_str(), TextSize::Sm, UiTone::Default)];
    if let Some((label, tone)) = item.badge {
        title_row.push(badge(label, tone));
    }
    let mut lines = vec![
        title_line(title_row),
        text(item.subtitle, TextSize::Xs, UiTone::Muted),
    ];
    if let Some(detail) = item.detail {
        lines.push(text(detail, TextSize::Xs, UiTone::Muted));
    }
    let info = boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        lines,
    );
    let style = NodeStyle {
        axis: Axis::Horizontal,
        align: Some(Align::Center),
        justify: Some(Justify::Between),
        gap: Some(12),
        padding_x: Some(16),
        padding_y: Some(13),
        ..NodeStyle::default()
    };
    let children = vec![hbox(12, true, vec![tile, info]), right];
    let Some((action_id, payload)) = item.action else {
        return boxed(style, children);
    };
    UiNode::Clickable {
        id: item.id,
        style,
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: action_id.to_owned(),
        payload,
        children,
        context_menu: Vec::new(),
    }
}

pub(crate) fn panel(children: Vec<UiNode>) -> UiNode {
    boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(14),
            padding_x: Some(16),
            padding_y: Some(16),
            bg: Some(SurfaceBg::Code),
            border: Some(BorderSide::Top),
            animation: Some(slide_up()),
            ..NodeStyle::default()
        },
        children,
    )
}
