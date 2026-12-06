use dyna_room::api::SessionSummary;
use nacho_contracts::ui::{Axis, NodeStyle, TextSize, UiNode, UiTone};

use super::{holds, nodes, providers};
use crate::host::Host;

pub(crate) async fn render<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    sessions: &[SessionSummary],
) -> UiNode {
    let child_count = holds::children(sessions, session_id).len();
    let contributed = providers::render_all(host, room_id, session_id).await;
    nodes::frame(vec![header(), body(child_count, contributed)])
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

fn body(child_count: usize, contributed: Vec<UiNode>) -> UiNode {
    let mut children = vec![holds::section(child_count)];
    children.extend(contributed);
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
        children,
    }
}
