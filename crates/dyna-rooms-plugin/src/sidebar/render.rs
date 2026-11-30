use std::collections::{BTreeMap, BTreeSet};

use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, DropdownItem, Justify, MenuDivider, NodeStyle,
    TextSize, UiNode, UiTone, WindowRegion,
};
use serde_json::json;

use super::nodes::{self, Action};
use crate::manifest::{ID, SERVICE};
use crate::models::SessionRecord;
use crate::ops::{RoomSummary, SessionSummary};
use crate::ui::{UI_PLUGIN_ID, UI_SERVICE};

struct ThreadMeta<'a> {
    room_id: &'a str,
    selected_session_id: Option<&'a str>,
    sessions: &'a [&'a SessionSummary],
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

fn root_ancestor<'a>(session_id: &'a str, sessions: &'a [&'a SessionSummary]) -> &'a str {
    let mut current = session_id;
    for _ in 0..8 {
        let Some(meta) = sessions.iter().find(|item| item.session.id == current) else {
            break;
        };
        let Some(parent) = meta.session.parent.as_deref() else {
            return &meta.session.id;
        };
        current = parent;
    }
    current
}

fn count_running_subagents(
    sessions: &[&SessionSummary],
    running_ids: &BTreeSet<String>,
) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for session in sessions {
        if session.session.parent.is_none() || !running_ids.contains(&session.session.id) {
            continue;
        }
        let target = root_ancestor(&session.session.id, sessions);
        if target != session.session.id {
            *counts.entry(target.to_owned()).or_insert(0) += 1;
        }
    }
    counts
}

fn expand_running_to_roots(
    sessions: &[&SessionSummary],
    running_ids: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut active = running_ids.clone();
    for id in running_ids {
        let root = root_ancestor(id, sessions);
        active.insert(root.to_owned());
    }
    active
}

fn threads(input: &ThreadListInput<'_>) -> UiNode {
    let running_ids: BTreeSet<String> = input
        .sessions
        .iter()
        .filter(|summary| summary.busy)
        .map(|summary| summary.session.id.clone())
        .collect();
    let child_counts = count_running_subagents(input.sessions, &running_ids);
    let effective_running = expand_running_to_roots(input.sessions, &running_ids);
    let meta = ThreadMeta {
        room_id: input.room_id,
        selected_session_id: input.selected_session_id,
        sessions: input.sessions,
        child_counts: &child_counts,
        running_ids: &effective_running,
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
    let group_id = format!("dyna.rooms.session-row.{}", session.id);
    let top_row = thread_card_top(meta, summary, &group_id);
    let title = nodes::label(
        truncate_label(&session.name, 32),
        TextSize::Sm,
        UiTone::Default,
        selected,
    );
    let mut children = vec![top_row, title];
    children.extend(thread_card_bottom(meta, session));
    UiNode::Clickable {
        id: format!("dyna.rooms.select_session.{}", session.id),
        style: NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(10),
            padding_y: Some(9),
            gap: Some(5),
            radius: Some(9),
            flex_grow: Some(1),
            hover_group: Some(group_id),
            ..NodeStyle::default()
        },
        active: selected,
        service: UI_SERVICE.to_owned(),
        plugin_id: UI_PLUGIN_ID.to_owned(),
        action_id: "ui.select_session".to_owned(),
        payload: json!({ "room_id": meta.room_id, "session_id": &session.id }),
        children,
        context_menu: thread_context_menu(session),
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

fn thread_card_top(meta: &ThreadMeta<'_>, summary: &SessionSummary, group_id: &str) -> UiNode {
    let session = &summary.session;
    let running = meta.running_ids.contains(&session.id);
    let state = session.parent.as_deref().map_or_else(
        || "root".to_owned(),
        |parent| {
            meta.sessions
                .iter()
                .find(|item| item.session.id == parent)
                .map_or_else(|| "session".to_owned(), |item| item.session.name.clone())
        },
    );
    let left = nodes::label(
        truncate_label(&state, 16),
        TextSize::Xs,
        UiTone::Muted,
        false,
    );
    let mut right_items = Vec::new();
    if running {
        right_items.push(UiNode::Spinner {
            label: None,
            size: Some(12),
        });
        right_items.push(nodes::label("Working", TextSize::Xs, UiTone::Accent, true));
    }
    right_items.push(copy_trigger(session, group_id));
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(18),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![left, nodes::row(5, right_items)],
    )
}

fn copy_trigger(session: &SessionRecord, group_id: &str) -> UiNode {
    let button = Action::new(
        &format!("thread-copy-{}", session.id),
        "client.clipboard",
        "copy",
    )
    .icon("copy")
    .tooltip("Copy session id")
    .variant(ButtonVariant::CompactIcon)
    .payload(json!({ "text": &session.id }))
    .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            reveal_on_hover_group: Some(group_id.to_owned()),
            ..NodeStyle::default()
        },
        vec![button],
    )
}

fn thread_card_bottom(meta: &ThreadMeta<'_>, session: &SessionRecord) -> Option<UiNode> {
    let child_count = meta.child_counts.get(&session.id).copied().unwrap_or(0);
    if child_count == 0 {
        return None;
    }
    let right_items = vec![
        nodes::icon("bot", 12, UiTone::Warning),
        nodes::label(
            format!("+{child_count}"),
            TextSize::Xs,
            UiTone::Warning,
            true,
        ),
    ];
    Some(nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(18),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![UiNode::Spacer, nodes::row(5, right_items)],
    ))
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}
