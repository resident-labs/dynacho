use nacho_contracts::ui::{Axis, NodeStyle, OverflowMode, UiNode, UiTone};

use crate::chat::header::clean_title;
use crate::chat::nodes;

const DEFAULT_TITLE: &str = "Engine notice";
const RECIPIENT_CHARS: usize = 24;
const SCROLL_LINE_THRESHOLD: usize = 16;
const MAX_BODY_HEIGHT: u16 = 320;

pub(crate) fn engine_notice(id: String, recipient: Option<String>, text: &str) -> UiNode {
    let trailing = recipient
        .map(|label| clean_title(&label, RECIPIENT_CHARS))
        .filter(|label| !label.is_empty());
    UiNode::Collapsible {
        id,
        title: first_raw_line(text),
        subtitle: None,
        trailing,
        icon: Some("info".to_owned()),
        tone: UiTone::Default,
        default_open: false,
        live: false,
        children: vec![notice_body(text)],
    }
}

fn first_raw_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(DEFAULT_TITLE)
        .to_owned()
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
