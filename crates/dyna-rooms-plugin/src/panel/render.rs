use nacho_contracts::runtime::ComputeStatus;
use nacho_contracts::ui::{Axis, NodeStyle, TextSize, UiNode, UiTone};

use super::usage::{self, Usage};
use super::{compute, holds, nodes};
use crate::host::Host;
use crate::ops::SessionSummary;

pub(crate) async fn render<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    sessions: &[SessionSummary],
) -> UiNode {
    let status = compute::load_status(host, session_id).await;
    let usage = usage::load(host, &status).await;
    let child_count = holds::children(sessions, session_id).len();
    nodes::frame(vec![header(), body(&status, &usage, child_count)])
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

fn body(status: &ComputeStatus, usage: &Usage, child_count: usize) -> UiNode {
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
            compute::section(status, usage),
            UiNode::Divider,
            holds::section(child_count),
        ],
    }
}
