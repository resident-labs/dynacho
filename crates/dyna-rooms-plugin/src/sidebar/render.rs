use std::collections::{BTreeMap, BTreeSet};

use nacho_contracts::session::SessionMeta;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, DropdownItem, Justify, MenuDivider, NodeStyle,
    TextSize, UiNode, UiTone, WindowRegion,
};
use serde_json::json;

use super::nodes::{self, Action};
use super::stubs::StudioState;
use crate::manifest::{ID, SERVICE};

struct ThreadMeta<'a> {
    studio: &'a StudioState,
    child_counts: &'a BTreeMap<String, usize>,
    running_ids: &'a BTreeSet<String>,
    active_root_id: Option<&'a str>,
}

struct ThreadListInput<'a> {
    studio: &'a StudioState,
    sessions: &'a [SessionMeta],
    running_ids: &'a BTreeSet<String>,
}

fn top_bar() -> UiNode {
    let brand = nodes::row(
        8,
        vec![
            UiNode::WindowControls,
            UiNode::Avatar {
                asset: "nacho-logo".to_owned(),
                size: Some(18),
                rounded: Some(5),
            },
            nodes::label("Nacho", TextSize::Sm, UiTone::Default, true),
        ],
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

fn root_ancestor<'a>(session_id: &'a str, sessions: &'a [SessionMeta]) -> &'a str {
    let mut current = session_id;
    for _ in 0..8 {
        let Some(meta) = sessions.iter().find(|item| item.id == current) else {
            break;
        };
        if !meta.is_subagent() {
            return &meta.id;
        }
        let Some(parent) = meta.parent_session_id.as_deref() else {
            break;
        };
        current = parent;
    }
    current
}

fn count_running_subagents(
    sessions: &[SessionMeta],
    running_ids: &BTreeSet<String>,
) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for session in sessions {
        if !session.is_subagent() || !running_ids.contains(&session.id) {
            continue;
        }
        let target = root_ancestor(&session.id, sessions);
        if target != session.id {
            *counts.entry(target.to_owned()).or_insert(0) += 1;
        }
    }
    counts
}

fn expand_running_to_roots(
    sessions: &[SessionMeta],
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
    let matched: Vec<&SessionMeta> = input
        .sessions
        .iter()
        .filter(|session| !session.is_subagent())
        .collect();
    let child_counts = count_running_subagents(input.sessions, input.running_ids);
    let effective_running = expand_running_to_roots(input.sessions, input.running_ids);
    let active_root = input
        .studio
        .selected_session_id
        .as_deref()
        .map(|id| root_ancestor(id, input.sessions));
    let meta = ThreadMeta {
        studio: input.studio,
        child_counts: &child_counts,
        running_ids: &effective_running,
        active_root_id: active_root,
    };
    let children = if matched.is_empty() {
        empty_threads()
    } else {
        matched
            .into_iter()
            .map(|session| thread_card(&meta, session))
            .collect()
    };
    UiNode::Scroll {
        id: "sidebar-threads".to_owned(),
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

fn empty_threads() -> Vec<UiNode> {
    vec![nodes::boxed(
        NodeStyle {
            padding_x: Some(10),
            padding_y: Some(8),
            ..NodeStyle::default()
        },
        vec![nodes::label(
            "No threads yet",
            TextSize::Xs,
            UiTone::Muted,
            false,
        )],
    )]
}

fn thread_card(meta: &ThreadMeta<'_>, session: &SessionMeta) -> UiNode {
    let selected = meta.studio.active_view == "chat"
        && (meta.studio.selected_session_id.as_deref() == Some(session.id.as_str())
            || meta.active_root_id == Some(session.id.as_str()));
    let group_id = format!("thread-row-{}", session.id);
    let top_row = thread_card_top(meta, session, &group_id);
    let title = nodes::label(
        truncate_label(&session.title, 32),
        TextSize::Sm,
        UiTone::Default,
        selected,
    );
    let mut children = vec![top_row, title];
    children.extend(thread_card_bottom(meta, session));
    UiNode::Clickable {
        id: format!("thread-{}", session.id),
        style: NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(10),
            padding_y: Some(9),
            gap: Some(5),
            radius: Some(9),
            hover_group: Some(group_id),
            ..NodeStyle::default()
        },
        active: selected,
        service: "service.ui.shell".to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "select_session".to_owned(),
        payload: json!({ "session_id": &session.id }),
        children,
        context_menu: thread_context_menu(session),
    }
}

fn thread_context_menu(session: &SessionMeta) -> Vec<DropdownItem> {
    vec![DropdownItem {
        id: format!("ctx-copy-id-{}", session.id),
        label: "Copy thread ID".to_owned(),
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

fn thread_card_top(meta: &ThreadMeta<'_>, session: &SessionMeta, group_id: &str) -> UiNode {
    let running = meta.running_ids.contains(&session.id);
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
        vec![UiNode::Spacer, nodes::row(5, right_items)],
    )
}

fn copy_trigger(session: &SessionMeta, group_id: &str) -> UiNode {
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

fn thread_card_bottom(meta: &ThreadMeta<'_>, session: &SessionMeta) -> Option<UiNode> {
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
