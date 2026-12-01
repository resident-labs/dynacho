use dyna_ui_nodes::{self as nodes, icon_tile, section_title};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, NodeStyle, ScrollMode, SurfaceBg, TextSize, UiNode, UiSurface, UiTone,
};

use crate::host::{Host, HostError};
use crate::shell::{self, SLOT_HOME_CARDS, SLOT_HOME_NOTICES};

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let mut sections = vec![section_title("Home", "Overview of your workspace.")];
    sections.extend(shell::slot_nodes(host, SLOT_HOME_NOTICES).await);
    let cards = shell::slot_nodes(host, SLOT_HOME_CARDS).await;
    if cards.is_empty() {
        sections.push(empty_card());
    } else {
        sections.extend(cards);
    }
    let root = UiNode::Scroll {
        id: "dyna.home.scroll".to_owned(),
        style: NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            padding_x: Some(32),
            padding_y: Some(28),
            ..NodeStyle::default()
        },
        mode: ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children: vec![nodes::centered(660, 18, sections)],
    };
    Ok(shell::surface(root))
}

fn empty_card() -> UiNode {
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("Nothing on Home yet", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Cards from installed plugins will appear here.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    let row = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(12),
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        },
        vec![icon_tile("house", true), info],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            radius: Some(12),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        vec![row],
    )
}
