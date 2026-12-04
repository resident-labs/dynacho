use nacho_contracts::ui::{
    Align, Axis, FontWeightSpec, Justify, NodeStyle, OverflowMode, TextSize, UiNode, UiTone,
};

use crate::chat::header::clean_title;
use crate::chat::nodes;

const DEFAULT_TITLE: &str = "Engine notice";
const RECIPIENT_CHARS: usize = 24;
const SCROLL_LINE_THRESHOLD: usize = 16;
const MAX_BODY_HEIGHT: u16 = 320;

pub(crate) fn engine_notice(id: String, recipient: Option<String>, text: &str) -> UiNode {
    let title = first_raw_line(text);
    let trailing = recipient
        .map(|label| clean_title(&label, RECIPIENT_CHARS))
        .filter(|label| !label.is_empty());
    if !has_body_beyond_title(text, &title) {
        return plain_notice_row(title, trailing);
    }
    UiNode::Collapsible {
        id,
        title,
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

fn has_body_beyond_title(text: &str, title: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty() && trimmed != title
}

fn plain_notice_row(title: String, trailing: Option<String>) -> UiNode {
    let left = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            flex_grow: Some(1),
            align: Some(Align::Start),
            gap: Some(8),
            ..NodeStyle::default()
        },
        vec![
            plain_notice_spacer(),
            plain_notice_icon(),
            plain_notice_label(title),
        ],
    );
    let mut children = vec![left];
    if let Some(recipient) = trailing {
        children.push(plain_notice_recipient(recipient));
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Start),
            justify: Some(Justify::Between),
            gap: Some(8),
            padding_x: Some(8),
            padding_y: Some(4),
            ..NodeStyle::default()
        },
        children,
    )
}

fn plain_notice_spacer() -> UiNode {
    nodes::boxed(
        NodeStyle {
            width: Some(14),
            ..NodeStyle::default()
        },
        Vec::new(),
    )
}

fn plain_notice_icon() -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(16),
            align: Some(Align::Center),
            ..NodeStyle::default()
        },
        vec![UiNode::Icon {
            name: "info".to_owned(),
            size: Some(14),
            tone: UiTone::Muted,
            color: None,
        }],
    )
}

fn plain_notice_label(title: String) -> UiNode {
    nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![UiNode::RichText {
            value: title,
            size: TextSize::Xs,
            tone: UiTone::Default,
            bold: false,
            mono: false,
            color: None,
            size_px: None,
            weight: Some(FontWeightSpec::Medium),
        }],
    )
}

fn plain_notice_recipient(recipient: String) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(16),
            align: Some(Align::Center),
            ..NodeStyle::default()
        },
        vec![UiNode::RichText {
            value: recipient,
            size: TextSize::Xs,
            tone: UiTone::Muted,
            bold: false,
            mono: true,
            color: None,
            size_px: None,
            weight: None,
        }],
    )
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
