use nacho_contracts::ui::{
    Align, AnimationEasing, AnimationKind, AnimationSpec, Axis, BorderSide, ButtonVariant,
    DropdownItem, DropdownTriggerStyle, Justify, MenuDivider, MenuPlacement, NodeStyle,
    OverflowMode, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::Value;

use crate::manifest::{ID, SERVICE};

pub(crate) fn boxed(style: NodeStyle, children: Vec<UiNode>) -> UiNode {
    UiNode::Box { style, children }
}

pub(crate) fn column(gap: u16, children: Vec<UiNode>) -> UiNode {
    boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(gap),
            ..NodeStyle::default()
        },
        children,
    )
}

pub(crate) fn row(gap: u16, children: Vec<UiNode>) -> UiNode {
    UiNode::Row { gap, children }
}

pub(crate) fn grow(child: UiNode) -> UiNode {
    boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![child],
    )
}

pub(crate) fn text(value: impl Into<String>, size: TextSize, tone: UiTone) -> UiNode {
    rich(value.into(), size, tone, false)
}

pub(crate) fn bold(value: impl Into<String>, size: TextSize, tone: UiTone) -> UiNode {
    rich(value.into(), size, tone, true)
}

fn rich(value: String, size: TextSize, tone: UiTone, bold: bool) -> UiNode {
    UiNode::RichText {
        value,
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

pub(crate) fn badge(label: impl Into<String>, tone: UiTone) -> UiNode {
    UiNode::Badge {
        label: label.into(),
        tone,
    }
}

pub(crate) fn justify_row(gap: u16, justify: Justify, children: Vec<UiNode>) -> UiNode {
    boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(gap),
            align: Some(Align::Center),
            justify: Some(justify),
            ..NodeStyle::default()
        },
        children,
    )
}

fn animation(kind: AnimationKind, duration_ms: u32) -> AnimationSpec {
    AnimationSpec {
        kind,
        duration_ms,
        easing: AnimationEasing::EaseOut,
        repeat: false,
        live: false,
    }
}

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

pub(crate) struct Action {
    id: String,
    action_id: String,
    variant: ButtonVariant,
    icon: Option<String>,
    label: Option<String>,
    payload: Value,
    field_ids: Vec<String>,
}

impl Action {
    pub(crate) fn new(id: &str, action_id: &str) -> Self {
        Self {
            id: id.to_owned(),
            action_id: action_id.to_owned(),
            variant: ButtonVariant::Secondary,
            icon: None,
            label: None,
            payload: Value::Null,
            field_ids: Vec::new(),
        }
    }

    pub(crate) fn icon(mut self, name: &str) -> Self {
        self.icon = Some(name.to_owned());
        self
    }

    pub(crate) fn label(mut self, text: &str) -> Self {
        self.label = Some(text.to_owned());
        self
    }

    pub(crate) fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    pub(crate) fn payload(mut self, payload: Value) -> Self {
        self.payload = payload;
        self
    }

    pub(crate) fn fields(mut self, ids: Vec<String>) -> Self {
        self.field_ids = ids;
        self
    }

    pub(crate) fn build(self) -> UiNode {
        UiNode::ActionButton {
            id: self.id,
            label: self.label,
            icon: self.icon,
            tooltip: None,
            variant: self.variant,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            action_id: self.action_id,
            payload: self.payload,
            field_ids: self.field_ids,
            disabled: false,
        }
    }
}

pub(crate) fn dropdown(id: &str, label: &str, items: Vec<DropdownItem>) -> UiNode {
    UiNode::Dropdown {
        id: id.to_owned(),
        label: label.to_owned(),
        subtitle: None,
        icon: None,
        avatar: None,
        status_tone: None,
        variant: ButtonVariant::Secondary,
        trigger_style: DropdownTriggerStyle::Default,
        placement: MenuPlacement::Bottom,
        menu_animation: Some(animation(AnimationKind::SlideDown, 130)),
        items,
        side_panel: None,
    }
}

pub(crate) fn dropdown_item(
    id: String,
    label: String,
    action_id: &str,
    payload: Value,
) -> DropdownItem {
    DropdownItem {
        id,
        label,
        subtitle: None,
        icon: None,
        badge: None,
        group: None,
        group_icon: None,
        divider: MenuDivider::None,
        active: false,
        disabled: false,
        tone: UiTone::Default,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: action_id.to_owned(),
        payload,
        pin: None,
    }
}

pub(crate) fn section_title(title: &str, subtitle: &str) -> UiNode {
    column(
        4,
        vec![
            bold(title, TextSize::Lg, UiTone::Default),
            text(subtitle, TextSize::Xs, UiTone::Muted),
        ],
    )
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

pub(crate) fn group(label: &str, items: Vec<UiNode>) -> UiNode {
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
    column(8, vec![bold(label, TextSize::Xs, UiTone::Muted), card])
}

pub(crate) fn list_row(mut item: Row) -> UiNode {
    let panel = item.panel.take();
    let mut blocks = vec![row_header(item)];
    blocks.extend(panel);
    column(0, blocks)
}

pub(crate) fn icon_tile(icon_name: &str, muted: bool) -> UiNode {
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
        vec![icon(icon_name, 15, tone)],
    )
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
            animation: Some(animation(AnimationKind::SlideUp, 160)),
            ..NodeStyle::default()
        },
        children,
    )
}

pub(crate) fn field_group(
    label: &str,
    hint: Option<&str>,
    control: UiNode,
    error: Option<&str>,
) -> UiNode {
    let mut top = vec![bold(label, TextSize::Xs, UiTone::Default)];
    if let Some(hint) = hint {
        top.push(text(hint, TextSize::Xs, UiTone::Muted));
    }
    let mut children = vec![justify_row(8, Justify::Between, top), control];
    if let Some(error) = error {
        children.push(text(error, TextSize::Xs, UiTone::Danger));
    }
    column(6, children)
}
