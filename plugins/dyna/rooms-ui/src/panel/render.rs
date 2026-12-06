use dyna_room::api::SessionSummary;
use nacho_contracts::ui::{Axis, NodeStyle, TextSize, UiNode, UiTone};
use serde::Deserialize;
use serde_json::json;

use super::{holds, nodes};
use crate::host::{Host, call_json};
use crate::ui::UI_SHELL;

pub(crate) const SLOT_DETAILS_PANEL: &str = "dyna_rooms_details_panel";
pub(crate) const SLOT_DETAILS_OVERLAY: &str = "dyna_rooms_details_overlay";

#[derive(Deserialize)]
struct RenderSlotRes {
    nodes: Vec<UiNode>,
}

async fn slot_nodes<H: Host + ?Sized>(host: &H, slot: &str) -> Vec<UiNode> {
    call_json::<_, _, RenderSlotRes>(host, UI_SHELL, "render_slot", &json!({ "slot": slot }))
        .await
        .map_or_else(|_| Vec::new(), |res| res.nodes)
}

pub(crate) async fn overlays<H: Host + ?Sized>(host: &H) -> Vec<UiNode> {
    slot_nodes(host, SLOT_DETAILS_OVERLAY).await
}

pub(crate) async fn render<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    sessions: &[SessionSummary],
) -> UiNode {
    let child_count = holds::children(sessions, session_id).len();
    let contributed = slot_nodes(host, SLOT_DETAILS_PANEL).await;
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
