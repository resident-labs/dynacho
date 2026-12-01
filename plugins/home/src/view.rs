use dyna_ui_nodes::{self as nodes, Action, icon_tile, section_title};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, ScrollMode, SurfaceBg, TextSize,
    UiNode, UiSurface, UiTone,
};
use serde_json::Value;

use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::shell::{self, SLOT_HOME_CARDS};
use crate::store;

pub(crate) const ACTION_DISMISS_NOTICE: &str = "home.dismiss_notice";

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let mut sections = vec![section_title("Home", "Overview of your workspace.")];
    let notice = store::notice(host).await?;
    if !notice.is_empty() {
        sections.push(notice_row(notice));
    }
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

fn notice_row(message: String) -> UiNode {
    let dismiss = Action::new(ID, "dyna.home.notice-dismiss", SERVICE, ACTION_DISMISS_NOTICE)
        .icon("x")
        .tooltip("Dismiss")
        .variant(ButtonVariant::Icon)
        .payload(Value::Null)
        .build();
    let left = nodes::row(
        8,
        vec![
            nodes::icon("info", 14, UiTone::Muted),
            nodes::text(message, TextSize::Xs, UiTone::Default),
        ],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(10),
            padding_x: Some(14),
            padding_y: Some(6),
            radius: Some(10),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        vec![left, dismiss],
    )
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
