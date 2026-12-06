use nacho_contracts::ui::{
    Align, AnimationEasing, AnimationKind, AnimationSpec, Axis, ButtonVariant, Justify, NodeStyle,
    SurfaceBg, TextSize, UiNode, UiTone,
};

use crate::manifest::ID;

pub(crate) const FORWARD_ICON: &str = "svg:<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><path d=\"M15 6l6 6-6 6M20 12h-9a6 6 0 0 0-6 6v1\"/></svg>";

const ACTIVITY_CHEVRON_WIDTH: u16 = 14;
const ACTIVITY_ICON_SIZE: u16 = 14;
const ACTIVITY_LINE_HEIGHT: u16 = 16;
const ACTIVITY_ROW_GAP: u16 = 8;
const ACTIVITY_ROW_PAD_X: u16 = 8;
const ACTIVITY_ROW_PAD_Y: u16 = 4;

pub(crate) fn post_body(id: String, text: &str) -> UiNode {
    UiNode::Markdown {
        id,
        content: hard_breaks(text),
        stream_smooth: false,
    }
}

pub(crate) fn hard_breaks(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = String::with_capacity(text.len() + 2 * lines.len());
    let mut fenced = false;
    for (index, line) in lines.iter().enumerate() {
        let fence = is_fence(line);
        fenced ^= fence;
        out.push_str(line);
        let Some(next) = lines.get(index + 1) else {
            break;
        };
        let joins_next = !next.trim().is_empty() && !is_fence(next);
        if !fenced && !fence && !line.trim().is_empty() && joins_next {
            out.push_str("  ");
        }
        out.push('\n');
    }
    out
}

fn is_fence(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("```") || line.starts_with("~~~")
}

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

pub(crate) fn plain_activity_row(
    icon: &str,
    label: UiNode,
    trailing: Option<UiNode>,
    animation: Option<AnimationSpec>,
) -> UiNode {
    activity_row(ACTIVITY_CHEVRON_WIDTH, icon, label, trailing, animation)
}

pub(crate) fn indented_activity_row(
    indent_px: u16,
    icon: &str,
    label: UiNode,
    trailing: Option<UiNode>,
    animation: Option<AnimationSpec>,
) -> UiNode {
    activity_row(
        ACTIVITY_CHEVRON_WIDTH.saturating_add(indent_px),
        icon,
        label,
        trailing,
        animation,
    )
}

fn activity_row(
    spacer_width: u16,
    icon: &str,
    label: UiNode,
    trailing: Option<UiNode>,
    animation: Option<AnimationSpec>,
) -> UiNode {
    let cells = plain_activity_cells(spacer_width, icon, label);
    let mut style = NodeStyle {
        axis: Axis::Horizontal,
        align: Some(Align::Start),
        gap: Some(ACTIVITY_ROW_GAP),
        padding_x: Some(ACTIVITY_ROW_PAD_X),
        padding_y: Some(ACTIVITY_ROW_PAD_Y),
        animation,
        ..NodeStyle::default()
    };
    let Some(right) = trailing else {
        return boxed(style, cells);
    };
    let left = boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            flex_grow: Some(1),
            align: Some(Align::Start),
            gap: Some(ACTIVITY_ROW_GAP),
            ..NodeStyle::default()
        },
        cells,
    );
    let right_box = boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(ACTIVITY_LINE_HEIGHT),
            align: Some(Align::Center),
            ..NodeStyle::default()
        },
        vec![right],
    );
    style.justify = Some(Justify::Between);
    boxed(style, vec![left, right_box])
}

fn plain_activity_cells(spacer_width: u16, icon: &str, label: UiNode) -> Vec<UiNode> {
    let chevron_spacer = boxed(
        NodeStyle {
            width: Some(spacer_width),
            ..NodeStyle::default()
        },
        Vec::new(),
    );
    let glyph = boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(ACTIVITY_LINE_HEIGHT),
            align: Some(Align::Center),
            ..NodeStyle::default()
        },
        vec![UiNode::Icon {
            name: icon.to_owned(),
            size: Some(ACTIVITY_ICON_SIZE),
            tone: UiTone::Muted,
            color: None,
        }],
    );
    let text = boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![label],
    );
    vec![chevron_spacer, glyph, text]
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
