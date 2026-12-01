use std::collections::{BTreeMap, BTreeSet};

use nacho_contracts::ui::{
    Align, Axis, BorderSide, DropdownItem, MenuDivider, NodeStyle, OverflowMode, PositionSpec,
    TextSize, UiNode, UiTone, WindowRegion,
};
use serde_json::json;

use super::nodes;
use crate::manifest::{ID, SERVICE};
use crate::models::SessionRecord;
use crate::ops::{RoomSummary, SessionSummary};
use crate::ui::{UI_PLUGIN_ID, UI_SERVICE};
use crate::ui_identity::{Face, color, tile};

const TILE: u16 = 28;
const TILE_GAP: u16 = 10;
const DOT: u16 = 8;

struct ThreadMeta<'a> {
    room_id: &'a str,
    selected_session_id: Option<&'a str>,
    child_counts: &'a BTreeMap<String, usize>,
    running_ids: &'a BTreeSet<String>,
}

struct ThreadListInput<'a> {
    room_id: &'a str,
    selected_session_id: Option<&'a str>,
    sessions: &'a [&'a SessionSummary],
}

pub(crate) fn sidebar(
    room: &RoomSummary,
    selected_session_id: Option<&str>,
    sessions: &[&SessionSummary],
) -> UiNode {
    let list_input = ThreadListInput {
        room_id: &room.id,
        selected_session_id,
        sessions,
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            full_height: true,
            ..NodeStyle::default()
        },
        vec![
            top_bar(&room.name),
            new_session_input(&room.id),
            threads(&list_input),
        ],
    )
}

fn top_bar(room_name: &str) -> UiNode {
    let brand = nodes::row(
        8,
        vec![nodes::label(room_name, TextSize::Sm, UiTone::Default, true)],
    );
    let mut style = nodes::bar_style(46);
    style.padding_x = Some(12);
    style.border = Some(BorderSide::Bottom);
    style.window_region = WindowRegion::Drag;
    nodes::boxed(style, vec![brand])
}

fn new_session_input(room_id: &str) -> UiNode {
    let input = UiNode::TextInput {
        field_id: format!("dyna.rooms.new-session.{room_id}"),
        placeholder: "New session".to_owned(),
        value: String::new(),
        icon: Some("plus".to_owned()),
        shortcut_hint: None,
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: Some("rooms.new_session".to_owned()),
    };
    nodes::boxed(
        NodeStyle {
            padding_x: Some(10),
            padding_y: Some(8),
            ..NodeStyle::default()
        },
        vec![input],
    )
}

fn activity(sessions: &[&SessionSummary]) -> (BTreeSet<String>, BTreeMap<String, usize>) {
    let running_ids: BTreeSet<String> = sessions
        .iter()
        .filter(|summary| summary.busy)
        .map(|summary| summary.session.id.clone())
        .collect();
    let mut child_counts: BTreeMap<String, usize> = BTreeMap::new();
    for summary in sessions.iter().filter(|summary| summary.busy) {
        if let Some(parent) = summary.session.parent.as_deref() {
            *child_counts.entry(parent.to_owned()).or_insert(0) += 1;
        }
    }
    (running_ids, child_counts)
}

pub(crate) fn session_cards(
    room_id: &str,
    sessions: &[&SessionSummary],
    shown: &[&SessionSummary],
) -> Vec<UiNode> {
    let (running_ids, child_counts) = activity(sessions);
    let meta = ThreadMeta {
        room_id,
        selected_session_id: None,
        child_counts: &child_counts,
        running_ids: &running_ids,
    };
    shown
        .iter()
        .map(|summary| nodes::row(0, vec![thread_card(&meta, summary)]))
        .collect()
}

fn threads(input: &ThreadListInput<'_>) -> UiNode {
    let (running_ids, child_counts) = activity(input.sessions);
    let meta = ThreadMeta {
        room_id: input.room_id,
        selected_session_id: input.selected_session_id,
        child_counts: &child_counts,
        running_ids: &running_ids,
    };
    let children = if input.sessions.is_empty() {
        empty_threads()
    } else {
        input
            .sessions
            .iter()
            .map(|summary| indented(summary.depth, thread_card(&meta, summary)))
            .collect()
    };
    UiNode::Scroll {
        id: format!("dyna.rooms.sessions-scroll.{}", input.room_id),
        style: NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            padding_x: Some(8),
            padding_y: Some(6),
            gap: Some(6),
            ..NodeStyle::default()
        },
        mode: nacho_contracts::ui::ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children,
    }
}

fn indented(depth: usize, card: UiNode) -> UiNode {
    let indent = u16::try_from(depth).unwrap_or(u16::MAX).saturating_mul(12);
    if indent == 0 {
        return card;
    }
    let spacer = nodes::boxed(
        NodeStyle {
            width: Some(indent),
            ..NodeStyle::default()
        },
        Vec::new(),
    );
    nodes::row(0, vec![spacer, card])
}

fn empty_threads() -> Vec<UiNode> {
    vec![nodes::boxed(
        NodeStyle {
            padding_x: Some(10),
            padding_y: Some(8),
            ..NodeStyle::default()
        },
        vec![nodes::label(
            "No sessions yet",
            TextSize::Xs,
            UiTone::Muted,
            false,
        )],
    )]
}

fn thread_card(meta: &ThreadMeta<'_>, summary: &SessionSummary) -> UiNode {
    let session = &summary.session;
    let selected = meta.selected_session_id == Some(session.id.as_str());
    let running = meta.running_ids.contains(&session.id);
    let working_children = meta.child_counts.get(&session.id).copied().unwrap_or(0);
    let text = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(1),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            name_line(summary),
            nodes::label(
                state_line(running, working_children),
                TextSize::Xs,
                UiTone::Muted,
                false,
            ),
        ],
    );
    UiNode::Clickable {
        id: format!("dyna.rooms.select_session.{}", session.id),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            padding_x: Some(8),
            padding_y: Some(6),
            gap: Some(TILE_GAP),
            radius: Some(9),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        active: selected,
        service: UI_SERVICE.to_owned(),
        plugin_id: UI_PLUGIN_ID.to_owned(),
        action_id: "ui.select_session".to_owned(),
        payload: json!({ "room_id": meta.room_id, "session_id": &session.id }),
        children: vec![tile_with_dot(session, running), text],
        context_menu: thread_context_menu(session),
    }
}

fn tile_with_dot(session: &SessionRecord, running: bool) -> UiNode {
    let face = if session.parent.is_none() {
        Face::Root
    } else {
        Face::Hue
    };
    let tone = if running {
        UiTone::Accent
    } else {
        UiTone::Muted
    };
    let dot = nodes::boxed(
        NodeStyle {
            position: Some(PositionSpec::Absolute {
                top: None,
                right: Some(-1),
                bottom: Some(-1),
                left: None,
            }),
            ..NodeStyle::default()
        },
        vec![UiNode::StatusDot {
            tone,
            size: Some(DOT),
        }],
    );
    nodes::boxed(
        NodeStyle {
            width: Some(TILE),
            height: Some(TILE),
            position: Some(PositionSpec::Relative),
            ..NodeStyle::default()
        },
        vec![tile(&session.name, face, TILE), dot],
    )
}

fn name_line(summary: &SessionSummary) -> UiNode {
    let name = &summary.session.name;
    let label = UiNode::RichText {
        value: truncate_label(name, name_budget(summary.depth)),
        size: TextSize::Sm,
        tone: UiTone::Default,
        bold: true,
        mono: false,
        color: Some(color(name)),
        size_px: None,
        weight: None,
    };
    nodes::boxed(
        NodeStyle {
            height: Some(18),
            overflow: Some(OverflowMode::Hidden),
            ..NodeStyle::default()
        },
        vec![label],
    )
}

fn state_line(running: bool, working_children: usize) -> String {
    match (running, working_children) {
        (true, _) => "Working".to_owned(),
        (false, 0) => "Idle".to_owned(),
        (false, 1) => "Waiting on 1 child".to_owned(),
        (false, n) => format!("Waiting on {n} children"),
    }
}

fn thread_context_menu(session: &SessionRecord) -> Vec<DropdownItem> {
    vec![DropdownItem {
        id: format!("ctx-copy-id-{}", session.id),
        label: "Copy session ID".to_owned(),
        subtitle: Some(session.id.clone()),
        icon: Some("copy".to_owned()),
        badge: None,
        group: None,
        group_icon: None,
        divider: MenuDivider::None,
        active: false,
        disabled: false,
        tone: UiTone::Default,
        service: "client.clipboard".to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "copy".to_owned(),
        payload: json!({ "text": &session.id }),
        pin: None,
    }]
}

fn name_budget(depth: usize) -> usize {
    let taken = 12 * depth + usize::from(TILE + TILE_GAP);
    (202usize.saturating_sub(taken) * 10 / 70).max(8)
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}
