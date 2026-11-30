use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use nacho_contracts::ui::{
    Align, AnimationEasing, AnimationKind, AnimationSpec, Axis, ButtonVariant, DropdownItem,
    DropdownSidePanel, DropdownTriggerStyle, Justify, MenuPlacement, NodeStyle, SurfaceBg,
    TextSize, UiNode, UiTone,
};

use crate::PLUGIN_ID as ID;

pub(crate) fn boxed(style: NodeStyle, children: Vec<UiNode>) -> UiNode {
    UiNode::Box { style, children }
}

pub(crate) fn row(gap: u16, children: Vec<UiNode>) -> UiNode {
    UiNode::Row { gap, children }
}

pub(crate) fn stage(children: Vec<UiNode>) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            full_height: true,
            bg: Some(SurfaceBg::Canvas),
            ..NodeStyle::default()
        },
        children,
    }
}

pub(crate) fn text(value: impl Into<String>, size: TextSize, tone: UiTone) -> UiNode {
    UiNode::RichText {
        value: value.into(),
        size,
        tone,
        bold: false,
        mono: false,
        color: None,
        size_px: None,
        weight: None,
    }
}

pub(crate) fn bold(value: impl Into<String>, size: TextSize, tone: UiTone) -> UiNode {
    UiNode::RichText {
        value: value.into(),
        size,
        tone,
        bold: true,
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

pub(crate) fn avatar(size: u16) -> UiNode {
    UiNode::Avatar {
        asset: "nacho-logo".to_owned(),
        size: Some(size),
        rounded: None,
    }
}

pub(crate) fn badge(label: impl Into<String>, tone: UiTone) -> UiNode {
    UiNode::Badge {
        label: label.into(),
        tone,
    }
}

pub(crate) fn centered(max_width: u16, gap: u16, children: Vec<UiNode>) -> UiNode {
    boxed(
        NodeStyle {
            axis: Axis::Vertical,
            max_width: Some(max_width),
            center_x: true,
            gap: Some(gap),
            ..NodeStyle::default()
        },
        children,
    )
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

pub(crate) fn fade_in() -> AnimationSpec {
    AnimationSpec {
        kind: AnimationKind::FadeIn,
        duration_ms: 150,
        easing: AnimationEasing::EaseOut,
        repeat: false,
        live: false,
    }
}

pub(crate) fn slide_up() -> AnimationSpec {
    AnimationSpec {
        kind: AnimationKind::SlideUp,
        duration_ms: 160,
        easing: AnimationEasing::EaseOut,
        repeat: false,
        live: false,
    }
}

pub(crate) fn menu_slide_down() -> AnimationSpec {
    AnimationSpec {
        kind: AnimationKind::SlideDown,
        duration_ms: 130,
        easing: AnimationEasing::EaseOut,
        repeat: false,
        live: false,
    }
}

pub(crate) struct Action {
    id: String,
    service: String,
    action_id: String,
    variant: ButtonVariant,
    icon: Option<String>,
    label: Option<String>,
    tooltip: Option<String>,
    payload: serde_json::Value,
    field_ids: Vec<String>,
    plugin_id: String,
    disabled: bool,
}

impl Action {
    pub(crate) fn new(id: &str, service: &str, action_id: &str) -> Self {
        Self {
            id: id.to_owned(),
            service: service.to_owned(),
            action_id: action_id.to_owned(),
            variant: ButtonVariant::Secondary,
            icon: None,
            label: None,
            tooltip: None,
            payload: serde_json::Value::Null,
            field_ids: Vec::new(),
            plugin_id: ID.to_owned(),
            disabled: false,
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

    pub(crate) fn tooltip(mut self, text: &str) -> Self {
        self.tooltip = Some(text.to_owned());
        self
    }

    pub(crate) fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    pub(crate) fn payload(mut self, payload: serde_json::Value) -> Self {
        self.payload = payload;
        self
    }

    pub(crate) fn fields(mut self, ids: &[&str]) -> Self {
        self.field_ids = ids.iter().map(|id| (*id).to_owned()).collect();
        self
    }

    pub(crate) fn plugin_id(mut self, plugin_id: &str) -> Self {
        self.plugin_id = plugin_id.to_owned();
        self
    }

    pub(crate) fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub(crate) fn build(self) -> UiNode {
        UiNode::ActionButton {
            id: self.id,
            label: self.label,
            icon: self.icon,
            tooltip: self.tooltip,
            variant: self.variant,
            service: self.service,
            plugin_id: self.plugin_id,
            action_id: self.action_id,
            payload: self.payload,
            field_ids: self.field_ids,
            disabled: self.disabled,
        }
    }
}

pub(crate) struct Dropdown {
    id: String,
    label: String,
    icon: Option<String>,
    variant: ButtonVariant,
    placement: MenuPlacement,
    items: Vec<DropdownItem>,
    side_panel: Option<DropdownSidePanel>,
}

impl Dropdown {
    pub(crate) fn new(id: &str, label: &str) -> Self {
        Self {
            id: id.to_owned(),
            label: label.to_owned(),
            icon: None,
            variant: ButtonVariant::Ghost,
            placement: MenuPlacement::Bottom,
            items: Vec::new(),
            side_panel: None,
        }
    }

    pub(crate) fn icon(mut self, name: &str) -> Self {
        self.icon = Some(name.to_owned());
        self
    }

    pub(crate) fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    pub(crate) fn placement(mut self, placement: MenuPlacement) -> Self {
        self.placement = placement;
        self
    }

    pub(crate) fn items(mut self, items: Vec<DropdownItem>) -> Self {
        self.items = items;
        self
    }

    pub(crate) fn side_panel(mut self, panel: Option<DropdownSidePanel>) -> Self {
        self.side_panel = panel;
        self
    }

    pub(crate) fn build(self) -> UiNode {
        UiNode::Dropdown {
            id: self.id,
            label: self.label,
            subtitle: None,
            icon: self.icon,
            avatar: None,
            status_tone: None,
            variant: self.variant,
            trigger_style: DropdownTriggerStyle::Default,
            placement: self.placement,
            menu_animation: Some(menu_slide_down()),
            items: self.items,
            side_panel: self.side_panel,
        }
    }
}

pub(crate) fn hash_id(prefix: &str, seed: &str) -> String {
    let mut hasher = DefaultHasher::new();
    seed.hash(&mut hasher);
    format!("{prefix}-{:016x}", hasher.finish())
}