use nacho_contracts::ui::{
    Axis, FontWeightSpec, NodeStyle, OverflowMode, TextSize, UiNode, UiTone,
};

use crate::chat::header::clean_title;
use crate::chat::nodes;

const DEFAULT_TITLE: &str = "Engine notice";
const ENGINE_PREFIX: &str = "Engine · ";
const RECIPIENT_CHARS: usize = 24;
const SCROLL_LINE_THRESHOLD: usize = 16;
const MAX_BODY_HEIGHT: u16 = 320;

pub(crate) fn engine_notice(id: String, recipient: Option<String>, text: &str) -> UiNode {
    render_engine_notice(id, recipient, text, false)
}

pub(crate) fn session_engine_notice(id: String, text: &str) -> UiNode {
    render_engine_notice(id, None, text, true)
}

fn render_engine_notice(
    id: String,
    recipient: Option<String>,
    text: &str,
    label_engine: bool,
) -> UiNode {
    let raw_heading = title(text);
    let heading = if label_engine {
        format!("{ENGINE_PREFIX}{raw_heading}")
    } else {
        raw_heading.clone()
    };
    let trailing = recipient
        .map(|label| clean_title(&label, RECIPIENT_CHARS))
        .filter(|label| !label.is_empty());
    if !has_body_beyond_title(text, &raw_heading) {
        return plain_notice_row(heading, trailing);
    }
    UiNode::Collapsible {
        id,
        title: heading,
        subtitle: None,
        trailing,
        icon: Some("info".to_owned()),
        tone: UiTone::Muted,
        default_open: false,
        live: false,
        children: vec![notice_body(text)],
    }
}

pub(crate) fn title(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(DEFAULT_TITLE)
        .to_owned()
}

fn has_body_beyond_title(text: &str, title: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty() && trimmed != title
}

fn plain_notice_row(title: String, trailing: Option<String>) -> UiNode {
    let label = UiNode::RichText {
        value: title,
        size: TextSize::Xs,
        tone: UiTone::Muted,
        bold: false,
        mono: false,
        color: None,
        size_px: None,
        weight: Some(FontWeightSpec::Medium),
    };
    let right = trailing.map(|recipient| UiNode::RichText {
        value: recipient,
        size: TextSize::Xs,
        tone: UiTone::Muted,
        bold: false,
        mono: true,
        color: None,
        size_px: None,
        weight: None,
    });
    nodes::plain_activity_row("info", label, right, None)
}

fn notice_body(text: &str) -> UiNode {
    let code = UiNode::Code {
        value: text.to_owned(),
        language: None,
    };
    if text.lines().count() <= SCROLL_LINE_THRESHOLD {
        return code;
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            height: Some(MAX_BODY_HEIGHT),
            overflow: Some(OverflowMode::ScrollY),
            ..NodeStyle::default()
        },
        vec![code],
    )
}
