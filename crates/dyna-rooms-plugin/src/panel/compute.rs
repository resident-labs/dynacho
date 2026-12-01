use nacho_contracts::runtime::{ComputeSessionReq, ComputeState, ComputeStatus};
use nacho_contracts::services;
use nacho_contracts::ui::{Align, Axis, Justify, NodeStyle, TextSize, UiNode, UiTone};

use super::nodes;
use crate::host::{Host, call_json};

pub(crate) async fn load_status<H: Host + ?Sized>(host: &H, session_id: &str) -> ComputeStatus {
    let req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    call_json::<_, _, ComputeStatus>(host, services::RUNTIMES, "compute_status", &req)
        .await
        .unwrap_or_default()
}

pub(crate) fn is_visible(status: &ComputeStatus) -> bool {
    status.state != ComputeState::None
}

pub(crate) fn section(status: &ComputeStatus) -> UiNode {
    let (label, tone, icon) = state_meta(status);
    let mut items = vec![nodes::row(
        6,
        vec![
            nodes::icon(icon, 13, tone),
            nodes::text(label, TextSize::Xs, tone),
        ],
    )];
    if is_visible(status)
        && let Some(size) = &status.instance_size
    {
        items.push(nodes::boxed(
            NodeStyle {
                axis: Axis::Horizontal,
                align: Some(Align::Center),
                justify: Some(Justify::Between),
                gap: Some(6),
                ..NodeStyle::default()
            },
            vec![
                nodes::text("Reserved", TextSize::Xs, UiTone::Muted),
                nodes::mono(size, TextSize::Xs, UiTone::Muted),
            ],
        ));
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(8),
            padding_y: Some(4),
            gap: Some(6),
            ..NodeStyle::default()
        },
        items,
    )
}

fn state_meta(status: &ComputeStatus) -> (&'static str, UiTone, &'static str) {
    match status.state {
        ComputeState::Awake => ("Box · Awake", UiTone::Success, "cpu"),
        ComputeState::Waking => ("Box · Waking", UiTone::Accent, "cpu"),
        ComputeState::Sleeping => ("Box · Sleeping", UiTone::Muted, "cpu"),
        ComputeState::IsolateOnly => ("Isolate", UiTone::Muted, "zap"),
        ComputeState::None => ("No box", UiTone::Muted, "cpu"),
    }
}
