use dyna_room::render::{InputPart, InputSender, ParsedInputFrame, SessionRelation, frame_field};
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

pub(super) fn user_boundary(
    place: &PostPlace<'_>,
    key: &str,
    part: InputPart<'_>,
    images: Vec<ImageAttachment>,
) -> UiNode {
    let Some(ParsedInputFrame { sender, surface }) = part.frame else {
        return user_bubble(key, part.body, images, None);
    };
    let (display_name, face) = match sender {
        InputSender::Owner | InputSender::Engine => {
            return user_bubble(key, part.body, images, None);
        }
        InputSender::Session { name, relation } => {
            if name.trim().is_empty() {
                ("Former session".to_owned(), Face::Hue)
            } else {
                let face = if is_unambiguous_root(place, name, relation) {
                    Face::Root
                } else {
                    Face::Hue
                };
                (name.to_owned(), face)
            }
        }
        InputSender::Sibling(source) => (source.to_owned(), Face::Hue),
        InputSender::Service(name) => (format!("service {name}"), Face::Hue),
        InputSender::Subscription(name) => (format!("subscription {name}"), Face::Hue),
    };
    render_incoming(
        place.session_id,
        key,
        &display_name,
        face,
        surface,
        part.body,
        images,
    )
}

fn is_unambiguous_root(place: &PostPlace<'_>, name: &str, relation: SessionRelation) -> bool {
    match relation {
        SessionRelation::Child => false,
        SessionRelation::Parent => place
            .tree
            .sessions
            .get(place.session_id)
            .and_then(|viewer| viewer.parent.as_deref())
            .and_then(|parent_id| place.tree.sessions.get(parent_id))
            .is_some_and(|parent| parent.parent.is_none() && frame_field(&parent.name) == name),
        SessionRelation::Other => {
            let mut matches = place
                .tree
                .sessions
                .values()
                .filter(|session| frame_field(&session.name) == name);
            match (matches.next(), matches.next()) {
                (Some(only), None) => only.parent.is_none(),
                _ => false,
            }
        }
    }
}

fn render_incoming(
    session_id: &str,
    key: &str,
    display_name: &str,
    face: Face,
    surface: Surface,
    raw_text: &str,
    images: Vec<ImageAttachment>,
) -> UiNode {
    let group_id = format!("msg-{key}");
    let display_text = format_user_display_text(raw_text);
    let header = sender_header(display_name, face, surface);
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
    if is_long_session_input(surface, &display_text) {
        children.push(UiNode::Collapsible {
            id: format!("session-input-{session_id}-{key}"),
            title: session_preview(&display_text),
            subtitle: None,
            trailing: Some("Show more".to_owned()),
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
        });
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

fn sender_header(display_name: &str, face: Face, surface: Surface) -> UiNode {
    let name_node = UiNode::RichText {
        value: display_name.to_owned(),
        size: TextSize::Sm,
        tone: UiTone::Default,
        bold: true,
        mono: false,
        color: None,
        size_px: None,
        weight: Some(FontWeightSpec::Bold),
    };
    let mut name_children = vec![name_node];
    if surface == Surface::Session {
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
        vec![ui_identity::tile(display_name, face, TILE_SIZE), name_stack],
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
