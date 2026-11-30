use dyna_room::types::Principal;
use nacho_contracts::ui::{Axis, NodeStyle, ScrollMode, UiNode, UiTone};

use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::models::FeedEntry;
use crate::ops::SessionSummary;
use crate::store::{self, NS_INDEX};

const FEED_TAIL: u64 = 50;
const FEED_TEXT_CHARS: usize = 300;

pub(crate) async fn window<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Vec<FeedEntry>, HostError> {
    let head: Option<u64> = store::get_kv(host, NS_INDEX, &store::feed_head_key(room_id)).await?;
    let Some(head) = head else {
        return Ok(Vec::new());
    };
    let tail = head.saturating_sub(FEED_TAIL) / FEED_TAIL * FEED_TAIL;
    store::read_feed(host, room_id, tail, Some(2 * FEED_TAIL as usize)).await
}

pub(crate) fn tail_scroll(id: String, children: Vec<UiNode>) -> UiNode {
    UiNode::Scroll {
        id,
        style: NodeStyle {
            axis: Axis::Vertical,
            gap: Some(6),
            padding_x: Some(24),
            padding_y: Some(20),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        mode: ScrollMode::VirtualizedTail,
        on_near_start: None,
        on_near_end: None,
        children,
    }
}

pub(crate) fn composer(field_id: String, placeholder: String, action_id: &str) -> UiNode {
    let composer = UiNode::Composer {
        field_id,
        placeholder,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: action_id.to_owned(),
        supports_attachments: false,
        attachment_hint: None,
        bottom_left: Vec::new(),
        bottom_right: Vec::new(),
    };
    let style = NodeStyle {
        padding_x: Some(24),
        padding_y: Some(12),
        ..NodeStyle::default()
    };
    UiNode::Box {
        style,
        children: vec![composer],
    }
}

pub(crate) fn row(entry: &FeedEntry, sessions: &[SessionSummary]) -> UiNode {
    UiNode::Row {
        gap: 6,
        children: vec![
            UiNode::Text {
                value: sender_label(&entry.from, sessions),
                tone: UiTone::Muted,
                bold: true,
            },
            UiNode::Box {
                style: NodeStyle {
                    flex_grow: Some(1),
                    ..NodeStyle::default()
                },
                children: vec![UiNode::Text {
                    value: shorten(&entry.post.text),
                    tone: UiTone::Default,
                    bold: false,
                }],
            },
        ],
    }
}

fn shorten(text: &str) -> String {
    match text.char_indices().nth(FEED_TEXT_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn sender_label(from: &Principal, sessions: &[SessionSummary]) -> String {
    match from {
        Principal::Owner => "owner".to_owned(),
        Principal::Engine => "engine".to_owned(),
        Principal::Service { name } => name.clone(),
        Principal::Session { session } => sessions
            .iter()
            .find(|s| &s.session.id == session)
            .map_or_else(|| session.clone(), |s| s.session.name.clone()),
    }
}
