use dyna_session_contracts::{BoxedSubcallOutcome, BoxedSubcallRecord};
use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{Align, Axis, NodeStyle, TextSize, UiNode, UiTone};

use crate::chat::nodes;

use super::{tools, work};

const MAX_TITLE_CHARS: usize = 120;

pub(super) fn row(event: &SessionEvent) -> Option<(String, UiNode)> {
    let record: BoxedSubcallRecord = serde_json::from_value(event.payload.clone()).ok()?;
    let run_id = record.run_id.trim();
    let subcall_id = record.subcall_id.trim();
    let tool = record.tool.trim();
    if run_id.is_empty() || subcall_id.is_empty() || tool.is_empty() {
        return None;
    }
    let summary = single_line(&record.summary);
    let show_summary = !summary.is_empty() && summary != tool;
    let title = if show_summary {
        compact_title(&format!("{tool} · {summary}"))
    } else {
        compact_title(tool)
    };
    let icon = tools::tool_icon(tool, None);
    let label = label_node(tool, show_summary.then_some(summary), record.outcome);
    let trailing = trailing_node(record.outcome, record.duration_ms);
    let node = nodes::plain_activity_row(icon, label, Some(trailing), Some(nodes::slide_up()));
    Some((title, node))
}

fn label_node(tool: &str, summary: Option<String>, outcome: BoxedSubcallOutcome) -> UiNode {
    let tool_tone = match outcome {
        BoxedSubcallOutcome::Ok => UiTone::Default,
        BoxedSubcallOutcome::Failed | BoxedSubcallOutcome::Denied => UiTone::Danger,
    };
    let tool_text = UiNode::RichText {
        value: tool.to_owned(),
        size: TextSize::Xs,
        tone: tool_tone,
        bold: false,
        mono: true,
        color: None,
        size_px: None,
        weight: None,
    };
    let Some(summary) = summary else {
        return tool_text;
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Start),
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![tool_text, nodes::text(summary, TextSize::Xs, UiTone::Muted)],
    )
}

fn trailing_node(outcome: BoxedSubcallOutcome, duration_ms: u64) -> UiNode {
    let (label, tone) = match outcome {
        BoxedSubcallOutcome::Ok => (
            format!("ok · {}", work::format_elapsed(duration_ms)),
            UiTone::Muted,
        ),
        BoxedSubcallOutcome::Failed => (
            format!("failed · {}", work::format_elapsed(duration_ms)),
            UiTone::Danger,
        ),
        BoxedSubcallOutcome::Denied => ("denied".to_owned(), UiTone::Danger),
    };
    nodes::text(label, TextSize::Xs, tone)
}

fn single_line(raw: &str) -> String {
    let mut out = String::new();
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn compact_title(text: &str) -> String {
    if text.chars().count() <= MAX_TITLE_CHARS {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(MAX_TITLE_CHARS - 1).collect();
    out.push('…');
    out
}
