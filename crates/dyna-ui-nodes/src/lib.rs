#![forbid(unsafe_code)]

mod action;
mod menu;
mod settings;
#[cfg(test)]
mod tests;

use nacho_contracts::ui::{
    Align, AnimationEasing, AnimationKind, AnimationSpec, Axis, Justify, NodeStyle, SurfaceBg,
    TextSize, UiNode, UiTone,
};

pub use action::Action;
pub use menu::{Dropdown, MenuItem};
pub use settings::{field_group, group, group_heading, icon_tile, section_title};

pub fn boxed(style: NodeStyle, children: Vec<UiNode>) -> UiNode {
    UiNode::Box { style, children }
}

pub fn row(gap: u16, children: Vec<UiNode>) -> UiNode {
    UiNode::Row { gap, children }
}

pub fn column(gap: u16, children: Vec<UiNode>) -> UiNode {
    boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(gap),
            ..NodeStyle::default()
        },
        children,
    )
}

pub fn grow(child: UiNode) -> UiNode {
    boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![child],
    )
}

pub fn justify_row(gap: u16, justify: Justify, children: Vec<UiNode>) -> UiNode {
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

pub fn stage(children: Vec<UiNode>) -> UiNode {
    boxed(
        NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            full_height: true,
            bg: Some(SurfaceBg::Canvas),
            ..NodeStyle::default()
        },
        children,
    )
}

pub fn centered(max_width: u16, gap: u16, children: Vec<UiNode>) -> UiNode {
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

pub fn text(value: impl Into<String>, size: TextSize, tone: UiTone) -> UiNode {
    rich(value.into(), size, tone, false)
}

pub fn bold(value: impl Into<String>, size: TextSize, tone: UiTone) -> UiNode {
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

pub fn icon(name: &str, size: u16, tone: UiTone) -> UiNode {
    UiNode::Icon {
        name: name.to_owned(),
        size: Some(size),
        tone,
        color: None,
    }
}

pub fn badge(label: impl Into<String>, tone: UiTone) -> UiNode {
    UiNode::Badge {
        label: label.into(),
        tone,
    }
}

pub fn ease_out(kind: AnimationKind, duration_ms: u32) -> AnimationSpec {
    AnimationSpec {
        kind,
        duration_ms,
        easing: AnimationEasing::EaseOut,
        repeat: false,
        live: false,
    }
}

pub fn fade_in() -> AnimationSpec {
    ease_out(AnimationKind::FadeIn, 150)
}

pub fn slide_up() -> AnimationSpec {
    ease_out(AnimationKind::SlideUp, 160)
}

pub fn menu_slide_down() -> AnimationSpec {
    ease_out(AnimationKind::SlideDown, 130)
}
