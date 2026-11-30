use dyna_room::types::Principal;
use nacho_contracts::ui::{Axis, NodeStyle, ScrollMode, UiNode, UiSurface, UiTone};

use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::models::FeedEntry;
use crate::ops::{self, RoomSummary, SessionSummary};
use crate::store::{self, NS_INDEX};
use crate::ui;

pub(crate) const SLOT: &str = "dyna_rooms_main";
pub(crate) const PROVIDER_ID: &str = "dyna.rooms.main-view";
const SESSIONS_SCROLL_ID_PREFIX: &str = "dyna.rooms.sessions-scroll.";
const SCROLL_ID_PREFIX: &str = "dyna.rooms.main-scroll.";
const COMPOSER_FIELD_PREFIX: &str = "dyna.rooms.composer.";
const FEED_TAIL: u64 = 50;
const FEED_TEXT_CHARS: usize = 300;

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = ui::fetch_selection(host).await;
    let Some(active) = ui::select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Ok(ui::surface(PROVIDER_ID, ui::empty_box()));
    };
    let sessions = ops::list_sessions(host, &active.id).await?.sessions;
    let ordered = ui::order_open_tree(&sessions);
    let tree = ui::render_session_tree(
        &active.id,
        &ordered,
        selection.active_session_id.as_deref(),
    );
    let mut children = Vec::new();
    let head: Option<u64> = store::get_kv(host, NS_INDEX, &store::feed_head_key(&active.id)).await?;
    if let Some(head) = head {
        let tail = head.saturating_sub(FEED_TAIL) / FEED_TAIL * FEED_TAIL;
        let entries = store::read_feed(host, &active.id, tail, Some(2 * FEED_TAIL as usize)).await?;
        children.extend(feed_rows(&entries, &sessions));
    }
    let scroll = UiNode::Scroll {
        id: format!("{SCROLL_ID_PREFIX}{}", active.id),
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
    };
    let style = NodeStyle {
        axis: Axis::Vertical,
        flex_grow: Some(1),
        ..NodeStyle::default()
    };
    let children = vec![
        header(active),
        sessions_scroll(active, tree),
        scroll,
        composer(active),
    ];
    Ok(ui::surface(PROVIDER_ID, UiNode::Box { style, children }))
}

fn header(active: &RoomSummary) -> UiNode {
    let style = NodeStyle {
        padding_x: Some(24),
        padding_y: Some(12),
        ..NodeStyle::default()
    };
    UiNode::Box {
        style,
        children: vec![ui::header_row(active)],
    }
}

fn sessions_scroll(active: &RoomSummary, tree: UiNode) -> UiNode {
    UiNode::Scroll {
        id: format!("{SESSIONS_SCROLL_ID_PREFIX}{}", active.id),
        style: NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(24),
            max_height_pct: Some(30),
            ..NodeStyle::default()
        },
        mode: ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children: vec![section("Sessions", tree)],
    }
}

fn composer(active: &RoomSummary) -> UiNode {
    let composer = UiNode::Composer {
        field_id: format!("{COMPOSER_FIELD_PREFIX}{}", active.id),
        placeholder: format!("Message {}", active.name),
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "rooms.post_text".to_owned(),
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

fn section(label: &str, body: UiNode) -> UiNode {
    UiNode::Column {
        gap: 6,
        children: vec![
            UiNode::Text {
                value: label.to_owned(),
                tone: UiTone::Muted,
                bold: false,
            },
            body,
        ],
    }
}

fn feed_rows(entries: &[FeedEntry], sessions: &[SessionSummary]) -> Vec<UiNode> {
    entries
        .iter()
        .map(|entry| UiNode::Row {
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
        })
        .collect()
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
