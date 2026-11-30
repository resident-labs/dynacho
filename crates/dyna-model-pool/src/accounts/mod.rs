mod nodes;
mod providers;
mod stubs;

use nacho_contracts::ui::{Axis, BorderSide, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone};

pub(super) fn section_title(title: &str, subtitle: &str) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(4),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold(title, TextSize::Lg, UiTone::Default),
            nodes::text(subtitle, TextSize::Xs, UiTone::Muted),
        ],
    )
}

pub(super) fn settings_group_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Vertical,
        radius: Some(12),
        bg: Some(SurfaceBg::Card),
        border: Some(BorderSide::All),
        ..NodeStyle::default()
    }
}
