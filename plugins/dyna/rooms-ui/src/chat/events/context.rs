use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, DiffLine, DiffLineKind, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::Value;

use crate::chat::attachments::format_bytes;
use crate::chat::nodes;

const DEFAULT_TITLE: &str = "Context update";
const MAX_INLINE_BYTES: usize = 16 * 1024;
const MAX_HEADER_BYTES: usize = 200;
const MAX_TITLE_CHARS: usize = 120;
const MAX_PREVIEW_CHARS: usize = 96;

struct ParsedDiff {
    additions: u32,
    deletions: u32,
    lines: Vec<DiffLine>,
}

pub(super) fn context_message(session_id: &str, event: &SessionEvent) -> Option<UiNode> {
    let text = event.payload.get("content").and_then(Value::as_str)?;
    if text.trim().is_empty() {
        return None;
    }
    let (bracket_title, body) = split_header(text);
    if body.len() > MAX_INLINE_BYTES {
        let label = bracket_title.as_deref().unwrap_or(DEFAULT_TITLE);
        let size = format_bytes(u64::try_from(body.len()).unwrap_or(u64::MAX));
        return Some(plain_row("info", &format!("{label} · {size}")));
    }
    if let Some(diff) = parse_unified_diff(body) {
        let base = bracket_title.as_deref().unwrap_or(DEFAULT_TITLE);
        let title = format!("{base} · +{} \u{2212}{}", diff.additions, diff.deletions);
        let node = diff_body(base, diff);
        return Some(disclosure(session_id, event.seq, title, "file-diff", node));
    }
    if let Some(title) = bracket_title {
        if body.trim().is_empty() {
            return Some(plain_row("info", &title));
        }
        let node = context_body(session_id, event.seq, text);
        return Some(disclosure(session_id, event.seq, title, "info", node));
    }
    let title = match context_preview(text) {
        Some(preview) => format!("{DEFAULT_TITLE} · {preview}"),
        None => DEFAULT_TITLE.to_owned(),
    };
    let node = context_body(session_id, event.seq, text);
    Some(disclosure(session_id, event.seq, title, "info", node))
}

pub(super) fn compacted() -> UiNode {
    plain_row("info", "Conversation compacted")
}

fn split_header(text: &str) -> (Option<String>, &str) {
    let (first, rest) = match text.split_once('\n') {
        Some((first, rest)) => (first.strip_suffix('\r').unwrap_or(first), rest),
        None => (text.strip_suffix('\r').unwrap_or(text), ""),
    };
    match parse_bracket_header(first) {
        Some(title) => (Some(title), rest),
        None => (None, text),
    }
}

fn parse_bracket_header(line: &str) -> Option<String> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?;
    if inner.len() > MAX_HEADER_BYTES || inner.contains('[') || inner.contains(']') {
        return None;
    }
    let compact = inner.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return None;
    }
    Some(truncate_chars(&compact, MAX_TITLE_CHARS))
}

fn disclosure(session_id: &str, seq: u64, title: String, icon: &str, body: UiNode) -> UiNode {
    UiNode::Collapsible {
        id: format!("context-message-{session_id}-{seq}"),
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

fn diff_body(path: &str, diff: ParsedDiff) -> UiNode {
    UiNode::DiffView {
        path: path.to_owned(),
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
    Some(truncate_chars(&parts.join(" · "), MAX_PREVIEW_CHARS))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", prefix.trim_end())
}

fn parse_unified_diff(body: &str) -> Option<ParsedDiff> {
    let mut saw_hunk = false;
    let mut additions = 0u32;
    let mut deletions = 0u32;
    let mut diff_lines = Vec::new();
    for line in body.lines() {
        if is_hunk_header(line) {
            saw_hunk = true;
            diff_lines.push(diff_line(DiffLineKind::Context, line));
            continue;
        }
        if !saw_hunk {
            return None;
        }
        if let Some(rest) = line.strip_prefix('+') {
            additions = additions.saturating_add(1);
            diff_lines.push(diff_line(DiffLineKind::Add, rest));
        } else if let Some(rest) = line.strip_prefix('-') {
            deletions = deletions.saturating_add(1);
            diff_lines.push(diff_line(DiffLineKind::Remove, rest));
        } else if let Some(rest) = line.strip_prefix(' ') {
            diff_lines.push(diff_line(DiffLineKind::Context, rest));
        } else {
            return None;
        }
    }
    (saw_hunk && (additions > 0 || deletions > 0)).then_some(ParsedDiff {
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
    let Some(rest) = line.strip_prefix("@@ -") else {
        return false;
    };
    let Some((old_range, rest)) = rest.split_once(" +") else {
        return false;
    };
    let Some((new_range, tail)) = rest.split_once(" @@") else {
        return false;
    };
    is_range(old_range) && is_range(new_range) && (tail.is_empty() || tail.starts_with(' '))
}

fn is_range(text: &str) -> bool {
    match text.split_once(',') {
        Some((start, len)) => is_digits(start) && is_digits(len),
        None => is_digits(text),
    }
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}
