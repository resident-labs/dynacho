use nacho_contracts::ui::{Axis, NodeStyle, UiNode, UiTone};

use crate::chat::nodes;

const FOLD_THRESHOLD: usize = 3;
const RUN_GAP: u16 = 2;

pub(crate) fn render(group_id: String, latest_title: &str, rows: Vec<UiNode>) -> Option<UiNode> {
    if rows.is_empty() {
        return None;
    }
    let count = rows.len();
    let children = if count >= FOLD_THRESHOLD {
        vec![UiNode::Collapsible {
            id: group_id,
            title: group_title(count, latest_title),
            subtitle: None,
            trailing: None,
            icon: Some("info".to_owned()),
            tone: UiTone::Muted,
            default_open: false,
            live: false,
            children: rows,
        }]
    } else {
        rows
    };
    Some(wrap(children))
}

pub(crate) fn wrap(children: Vec<UiNode>) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(RUN_GAP),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        children,
    )
}

fn group_title(count: usize, latest_title: &str) -> String {
    let trimmed = latest_title.trim();
    if trimmed.is_empty() {
        format!("{count} events")
    } else {
        format!("{count} events · {trimmed}")
    }
}
