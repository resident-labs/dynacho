use std::borrow::Cow;

use dyna_room::input_provenance::{InputOrigin, InputSpan};
use dyna_room::types::Surface;
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, FontWeightSpec, Justify, NodeStyle, TextSize, UiNode, UiTone,
};
use serde_json::json;

use crate::chat::header::clean_title;
use crate::chat::nodes::{self, Action};
use crate::ui_identity::{self, Face};

use super::{PostPlace, format_user_display_text, user_bubble};

const TILE_SIZE: u16 = 22;
const LONG_SESSION_LINES: usize = 3;
const LONG_SESSION_CHARS: usize = 240;
const SESSION_PREVIEW_CHARS: usize = 72;

struct SenderMeta<'a> {
    name: &'a str,
    face: Face,
    surface: Surface,
}

pub(super) fn render_span(
    place: &PostPlace<'_>,
    key: &str,
    span: &InputSpan,
    raw_text: &str,
    images: Vec<ImageAttachment>,
) -> UiNode {
    let (display_name, face) = match &span.origin {
        InputOrigin::Owner | InputOrigin::Unmarked | InputOrigin::Engine => {
            return user_bubble(key, raw_text, images, None);
        }
        InputOrigin::Session { session_id, name } => {
            let live = place.tree.sessions.get(session_id);
            let label = live.map_or(name.as_str(), |session| session.name.as_str());
            let display = if label.trim().is_empty() {
                "Former session".to_owned()
            } else {
                label.to_owned()
            };
            let face = if live.is_some_and(|session| session.parent.is_none()) {
                Face::Root
            } else {
                Face::Hue
            };
            (display, face)
        }
        InputOrigin::Sibling { room, session_name } => {
            (format!("{room}:{session_name}"), Face::Hue)
        }
        InputOrigin::Service { name } => (format!("service {name}"), Face::Hue),
        InputOrigin::Subscription { name } => (format!("subscription {name}"), Face::Hue),
    };
    let sender = SenderMeta {
        name: &display_name,
        face,
        surface: span.surface,
    };
    render_incoming(place.session_id, key, &sender, raw_text, images)
}

pub(super) fn append_suffix<'a>(body: &'a str, suffix: &str) -> Cow<'a, str> {
    if suffix.is_empty() {
        Cow::Borrowed(body)
    } else if body.trim().is_empty() {
        Cow::Owned(suffix.to_owned())
    } else {
        Cow::Owned(format!("{body}\n\n{suffix}"))
    }
}

fn render_incoming(
    session_id: &str,
    key: &str,
    sender: &SenderMeta<'_>,
    raw_text: &str,
    images: Vec<ImageAttachment>,
) -> UiNode {
    let group_id = format!("msg-{key}");
    let display_text = format_user_display_text(raw_text);
    let header = sender_header(sender);
    let mut body_children = Vec::new();
    if !images.is_empty() {
        body_children.push(UiNode::ImageGallery {
            id: format!("incoming-imgs-{key}"),
            images,
            thumb_size: Some(72),
        });
    }
    if !display_text.trim().is_empty() {
        body_children.push(nodes::post_body(format!("incoming-{key}"), &display_text));
    }
    let mut children = vec![header];
    if is_long_session_input(sender.surface, &display_text) {
        children.push(long_session_disclosure(
            session_id,
            key,
            &display_text,
            body_children,
        ));
    } else {
        children.extend(body_children);
    }
    children.push(incoming_hover_actions(key, &display_text, &group_id));
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(4),
            hover_group: Some(group_id),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        children,
    )
}

fn long_session_disclosure(
    session_id: &str,
    key: &str,
    display_text: &str,
    body_children: Vec<UiNode>,
) -> UiNode {
    UiNode::Collapsible {
        id: format!("session-input-{session_id}-{key}"),
        title: session_preview(display_text),
        subtitle: None,
        trailing: Some(length_cue(display_text)),
        icon: None,
        tone: UiTone::Default,
        default_open: false,
        live: false,
        children: vec![nodes::boxed(
            NodeStyle {
                axis: Axis::Vertical,
                gap: Some(4),
                padding_y: Some(2),
                ..NodeStyle::default()
            },
            body_children,
        )],
    }
}

fn sender_header(sender: &SenderMeta<'_>) -> UiNode {
    let name_node = UiNode::RichText {
        value: sender.name.to_owned(),
        size: TextSize::Sm,
        tone: UiTone::Default,
        bold: true,
        mono: false,
        color: None,
        size_px: None,
        weight: Some(FontWeightSpec::Bold),
    };
    let mut name_children = vec![name_node];
    if sender.surface == Surface::Session {
        name_children.push(nodes::text("Session message", TextSize::Xs, UiTone::Muted));
    }
    let name_stack = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            gap: Some(0),
            ..NodeStyle::default()
        },
        name_children,
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(8),
            ..NodeStyle::default()
        },
        vec![
            ui_identity::tile(sender.name, sender.face, TILE_SIZE),
            name_stack,
        ],
    )
}

fn is_long_session_input(surface: Surface, display_text: &str) -> bool {
    surface == Surface::Session
        && !display_text.trim().is_empty()
        && (display_text.lines().count() > LONG_SESSION_LINES
            || display_text.chars().count() > LONG_SESSION_CHARS)
}

fn session_preview(display_text: &str) -> String {
    let first_line = display_text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(display_text);
    clean_title(first_line, SESSION_PREVIEW_CHARS)
}

fn length_cue(display_text: &str) -> String {
    let lines = display_text.lines().count();
    if lines > 1 {
        format!("{lines} lines")
    } else {
        let words = display_text.split_whitespace().count();
        if words == 1 {
            "1 word".to_owned()
        } else {
            format!("{words} words")
        }
    }
}

fn incoming_hover_actions(key: &str, text: &str, group_id: &str) -> UiNode {
    let copy = Action::new(&format!("msg-copy-{key}"), "client.clipboard", "copy")
        .icon("copy")
        .tooltip("Copy message")
        .variant(ButtonVariant::CompactIcon)
        .payload(json!({ "text": text }))
        .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            justify: Some(Justify::Start),
            align: Some(Align::Center),
            gap: Some(4),
            reveal_on_hover_group: Some(group_id.to_owned()),
            ..NodeStyle::default()
        },
        vec![copy],
    )
}
