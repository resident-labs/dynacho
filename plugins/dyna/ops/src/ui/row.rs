use nacho_contracts::ui::{Align, Axis, Justify, NodeStyle, TextSize, UiNode, UiSurface, UiTone};
use serde_json::Value;

use super::{ACTION_OPEN_MODAL, DETAILS_PROVIDER_ID, collect_pending, nodes, surface};
use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};

const ROW_HEIGHT: u16 = 31;

pub(super) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let (ops, questions, _) = collect_pending(host).await?;
    let total = ops.len() + questions.len();
    Ok(surface(DETAILS_PROVIDER_ID, section(total)))
}

fn section(total: usize) -> UiNode {
    let heading = nodes::boxed(
        NodeStyle {
            padding_x: Some(8),
            padding_y: Some(2),
            ..NodeStyle::default()
        },
        vec![nodes::bold("Requests", TextSize::Xs, UiTone::Default)],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            padding_y: Some(2),
            gap: Some(2),
            ..NodeStyle::default()
        },
        vec![heading, pending_row(total)],
    )
}

fn pending_row(total: usize) -> UiNode {
    let count_tone = if total > 0 {
        UiTone::Warning
    } else {
        UiTone::Muted
    };
    let mut left = vec![
        nodes::icon("shield-check", 13, count_tone),
        nodes::text("Pending", TextSize::Xs, UiTone::Default),
        nodes::mono(total.to_string(), TextSize::Xs, count_tone),
    ];
    if total > 0 {
        left.push(UiNode::StatusDot {
            tone: UiTone::Warning,
            size: Some(6),
        });
    }
    let right = vec![nodes::icon("chevron-right", 12, UiTone::Muted)];
    UiNode::Clickable {
        id: "dyna.ops.requests.pending".to_owned(),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            padding_x: Some(8),
            height: Some(ROW_HEIGHT),
            radius: Some(7),
            gap: Some(8),
            ..NodeStyle::default()
        },
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_OPEN_MODAL.to_owned(),
        payload: Value::Null,
        children: vec![nodes::row(6, left), nodes::row(6, right)],
        context_menu: Vec::new(),
    }
}
