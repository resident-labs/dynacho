use dyna_room::api::SessionSummary;
use nacho_contracts::ui::{Axis, NodeStyle, TextSize, UiNode, UiTone};

use super::github::Held;
use super::usage::{self, Usage};
use super::{holds, nodes};
use crate::host::Host;

pub(crate) async fn render<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    sessions: &[SessionSummary],
    held: &Held,
) -> UiNode {
    let usage = usage::load(host, session_id).await;
    let child_count = holds::children(sessions, session_id).len();
    nodes::frame(vec![header(), body(&usage, held, child_count)])
}

fn header() -> UiNode {
    let title = nodes::row(
        6,
        vec![
            nodes::icon("info", 13, UiTone::Muted),
            nodes::bold("Details", TextSize::Sm, UiTone::Default),
        ],
    );
    let inset = nodes::boxed(
        NodeStyle {
            padding_x: Some(12),
            ..NodeStyle::default()
        },
        vec![title],
    );
    nodes::boxed(nodes::header_style(), vec![inset])
}

fn body(usage: &Usage, held: &Held, child_count: usize) -> UiNode {
    UiNode::Scroll {
        id: "dyna.rooms.panel-scroll".to_owned(),
        style: NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(12),
            padding_y: Some(10),
            gap: Some(6),
            ..NodeStyle::default()
        },
        mode: nacho_contracts::ui::ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children: vec![
            usage::section(usage),
            UiNode::Divider,
            holds::section(held, child_count),
        ],
    }
}
