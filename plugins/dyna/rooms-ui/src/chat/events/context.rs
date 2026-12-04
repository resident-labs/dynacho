use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::Value;

use crate::chat::nodes;

const PROMPT_DIFF_HEADER: &str = "[System context updated]";
const PROMPT_REPLACEMENT_HEADER: &str = "[Your current instructions. They replace the system prompt at the start of this conversation.]";

pub(super) fn context_message(event: &SessionEvent) -> Option<UiNode> {
    let text = event.payload.get("content").and_then(Value::as_str)?;
    if text.trim().is_empty() {
        return None;
    }
    if first_line(text) == PROMPT_REPLACEMENT_HEADER {
        return Some(plain_row("file-diff", "System prompt updated"));
    }
    let (title, icon) = match parse_prompt_diff(text) {
        Some((adds, dels)) => (
            format!("System prompt update · +{adds} \u{2212}{dels}"),
            "file-diff",
        ),
        None => ("Context update".to_owned(), "info"),
    };
    Some(disclosure(event.seq, title, icon, text))
}

pub(super) fn compacted() -> UiNode {
    plain_row("info", "Conversation compacted")
}

fn disclosure(seq: u64, title: String, icon: &str, text: &str) -> UiNode {
    let body = nodes::boxed(
        NodeStyle {
            padding_x: Some(10),
            padding_y: Some(8),
            radius: Some(8),
            bg: Some(SurfaceBg::Code),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        vec![UiNode::SelectableText {
            id: format!("context-message-body-{seq}"),
            value: text.to_owned(),
            size: TextSize::Xs,
            tone: UiTone::Default,
        }],
    );
    UiNode::Collapsible {
        id: format!("context-message-{seq}"),
        title,
        subtitle: None,
        trailing: None,
        icon: Some(icon.to_owned()),
        tone: UiTone::Default,
        default_open: false,
        live: false,
        children: vec![body],
    }
}

fn plain_row(icon: &str, label: &str) -> UiNode {
    let glyph = UiNode::Icon {
        name: icon.to_owned(),
        size: Some(14),
        tone: UiTone::Muted,
        color: None,
    };
    let text = nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![nodes::text(label, TextSize::Xs, UiTone::Muted)],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(8),
            padding_x: Some(8),
            padding_y: Some(2),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        vec![glyph, text],
    )
}

fn first_line(text: &str) -> &str {
    let line = text.split('\n').next().unwrap_or(text);
    line.strip_suffix('\r').unwrap_or(line)
}

fn parse_prompt_diff(text: &str) -> Option<(usize, usize)> {
    let mut lines = text.lines();
    if lines.next()? != PROMPT_DIFF_HEADER {
        return None;
    }
    let mut saw_hunk = false;
    let mut adds: usize = 0;
    let mut dels: usize = 0;
    for line in lines {
        if is_hunk_header(line) {
            saw_hunk = true;
            continue;
        }
        if !saw_hunk {
            continue;
        }
        if line.starts_with('+') {
            adds = adds.saturating_add(1);
        } else if line.starts_with('-') {
            dels = dels.saturating_add(1);
        }
    }
    (saw_hunk && (adds > 0 || dels > 0)).then_some((adds, dels))
}

fn is_hunk_header(line: &str) -> bool {
    line.starts_with("@@ ") && line.ends_with(" @@") && line.len() >= 6
}
