use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, DiffLine, DiffLineKind, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::Value;

use crate::chat::nodes;

const PROMPT_DIFF_HEADER: &str = "[System context updated]";
const PROMPT_REPLACEMENT_HEADER: &str = "[Your current instructions. They replace the system prompt at the start of this conversation.]";
const MAX_PREVIEW_CHARS: usize = 26;

struct DisclosureHeader {
    title: String,
    subtitle: Option<String>,
    icon: &'static str,
}

struct PromptDiff {
    additions: u32,
    deletions: u32,
    lines: Vec<DiffLine>,
}

pub(super) fn context_message(session_id: &str, event: &SessionEvent) -> Option<UiNode> {
    let text = event.payload.get("content").and_then(Value::as_str)?;
    if text.trim().is_empty() {
        return None;
    }
    if text.lines().next() == Some(PROMPT_REPLACEMENT_HEADER) {
        return Some(plain_row("file-diff", "System prompt updated"));
    }
    let (header, body) = match parse_prompt_diff(text) {
        Some(diff) => {
            let header = DisclosureHeader {
                title: format!(
                    "System prompt update · +{} \u{2212}{}",
                    diff.additions, diff.deletions
                ),
                subtitle: None,
                icon: "file-diff",
            };
            (header, diff_body(diff))
        }
        None => {
            let header = DisclosureHeader {
                title: "Context update".to_owned(),
                subtitle: context_preview(text),
                icon: "info",
            };
            (header, context_body(session_id, event.seq, text))
        }
    };
    Some(disclosure(session_id, event.seq, header, body))
}

pub(super) fn compacted() -> UiNode {
    plain_row("info", "Conversation compacted")
}

fn disclosure(session_id: &str, seq: u64, header: DisclosureHeader, body: UiNode) -> UiNode {
    UiNode::Collapsible {
        id: format!("context-message-{session_id}-{seq}"),
        title: header.title,
        subtitle: header.subtitle,
        trailing: None,
        icon: Some(header.icon.to_owned()),
        tone: UiTone::Default,
        default_open: false,
        live: false,
        children: vec![body],
    }
}

fn diff_body(diff: PromptDiff) -> UiNode {
    UiNode::DiffView {
        path: "System prompt".to_owned(),
        additions: diff.additions,
        deletions: diff.deletions,
        lines: diff.lines,
    }
}

fn context_body(session_id: &str, seq: u64, text: &str) -> UiNode {
    nodes::boxed(
        NodeStyle {
            padding_x: Some(10),
            padding_y: Some(8),
            radius: Some(8),
            bg: Some(SurfaceBg::Code),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        vec![UiNode::SelectableText {
            id: format!("context-message-body-{session_id}-{seq}"),
            value: text.to_owned(),
            size: TextSize::Xs,
            tone: UiTone::Default,
        }],
    )
}

fn plain_row(icon: &str, label: &str) -> UiNode {
    let chevron_spacer = nodes::boxed(
        NodeStyle {
            width: Some(14),
            ..NodeStyle::default()
        },
        Vec::new(),
    );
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
            padding_y: Some(4),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        vec![chevron_spacer, glyph, text],
    )
}

fn context_preview(text: &str) -> Option<String> {
    let parts: Vec<String> = text
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let excerpt = turn_time_excerpt(&parts).unwrap_or_else(|| {
        if parts.len() > 1 && parts[0].starts_with("Contacts:") {
            parts[1..].join(" · ")
        } else {
            parts.join(" · ")
        }
    });
    let full = format!("· {excerpt}");
    if full.chars().count() <= MAX_PREVIEW_CHARS {
        return Some(full);
    }
    let prefix: String = full
        .chars()
        .take(MAX_PREVIEW_CHARS.saturating_sub(1))
        .collect();
    Some(format!("{}…", prefix.trim_end()))
}

fn turn_time_excerpt(lines: &[String]) -> Option<String> {
    let rest = lines
        .iter()
        .find_map(|line| line.strip_prefix("Turn started: "))?;
    if let Some((before, _)) = rest.split_once(" UTC") {
        return Some(format!("{before} UTC"));
    }
    Some(rest.trim_end_matches('.').to_owned())
}

fn parse_prompt_diff(text: &str) -> Option<PromptDiff> {
    let mut lines = text.lines();
    if lines.next()? != PROMPT_DIFF_HEADER {
        return None;
    }
    let mut saw_hunk = false;
    let mut additions = 0u32;
    let mut deletions = 0u32;
    let mut diff_lines = Vec::new();
    for line in lines {
        if is_hunk_header(line) {
            saw_hunk = true;
            diff_lines.push(diff_line(DiffLineKind::Context, line));
            continue;
        }
        if !saw_hunk {
            diff_lines.push(diff_line(DiffLineKind::Context, line));
            continue;
        }
        if let Some(rest) = line.strip_prefix('+') {
            additions = additions.saturating_add(1);
            diff_lines.push(diff_line(DiffLineKind::Add, rest));
        } else if let Some(rest) = line.strip_prefix('-') {
            deletions = deletions.saturating_add(1);
            diff_lines.push(diff_line(DiffLineKind::Remove, rest));
        } else {
            let rest = line.strip_prefix(' ').unwrap_or(line);
            diff_lines.push(diff_line(DiffLineKind::Context, rest));
        }
    }
    (saw_hunk && (additions > 0 || deletions > 0)).then_some(PromptDiff {
        additions,
        deletions,
        lines: diff_lines,
    })
}

fn diff_line(kind: DiffLineKind, text: &str) -> DiffLine {
    DiffLine {
        kind,
        line_no: None,
        text: text.to_owned(),
    }
}

fn is_hunk_header(line: &str) -> bool {
    line.starts_with("@@ ") && line.ends_with(" @@") && line.len() >= 6
}
