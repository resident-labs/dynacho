use std::collections::{BTreeMap, BTreeSet};

use nacho_contracts::session::SessionMeta;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, DropdownItem, Justify, MenuDivider, NodeStyle,
    SurfaceBg, TextSize, UiNode, UiTone, WindowRegion,
};
use serde_json::json;

use super::nodes::{self, Action};
use super::stubs::{ProjectView, RuntimeView, StudioState, runtime};
use crate::manifest::{ID, SERVICE};

struct ThreadMeta<'a> {
    studio: &'a StudioState,
    runtimes: &'a RuntimeView,
    project_name: &'a str,
    provider_icon: Option<&'a str>,
    child_counts: &'a BTreeMap<String, usize>,
    running_ids: &'a BTreeSet<String>,
    active_root_id: Option<&'a str>,
}

struct ThreadListInput<'a> {
    studio: &'a StudioState,
    sessions: &'a [SessionMeta],
    runtimes: &'a RuntimeView,
    projects: &'a ProjectView,
    provider_icon: Option<&'a str>,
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
    let new_btn = Action::new("rail-new-thread", SERVICE, "new_thread")
        .icon("square-pen")
        .tooltip("New thread")
        .variant(ButtonVariant::Icon)
        .build();
    let toggle = Action::new("rail-toggle", "service.ui.shell", "toggle_sidebar")
        .icon("panel-left")
        .tooltip("Collapse sidebar")
        .variant(ButtonVariant::Icon)
        .build();
    let mut style = nodes::bar_style(46);
    style.padding_x = Some(12);
    style.border = Some(BorderSide::Bottom);
    style.window_region = WindowRegion::Drag;
    nodes::boxed(style, vec![brand, nodes::row(2, vec![new_btn, toggle])])
}

fn search(studio: &StudioState) -> UiNode {
    let input = UiNode::TextInput {
        field_id: "sidebar_search".to_owned(),
        placeholder: "Search threads".to_owned(),
        value: studio.search_query.clone(),
        icon: Some("search".to_owned()),
        shortcut_hint: Some("Ctrl+K".to_owned()),
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: Some("set_search".to_owned()),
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

fn project_shelf(projects: &ProjectView) -> UiNode {
    let Some(project) = &projects.active else {
        return nodes::boxed(
            NodeStyle {
                padding_x: Some(12),
                padding_y: Some(6),
                ..NodeStyle::default()
            },
            vec![nodes::label(
                "No workspace yet",
                TextSize::Xs,
                UiTone::Muted,
                false,
            )],
        );
    };
    let items = vec![
        nodes::icon("folder", 13, UiTone::Muted),
        nodes::label(project.name.as_str(), TextSize::Sm, UiTone::Default, true),
    ];
    let right = match &project.git_branch {
        Some(branch) => vec![UiNode::Badge {
            label: branch.clone(),
            tone: UiTone::Muted,
        }],
        None => Vec::new(),
    };
    let row = UiNode::Clickable {
        id: "rail-project-switch".to_owned(),
        style: NodeStyle {
            axis: Axis::Horizontal,
            padding_x: Some(8),
            padding_y: Some(5),
            radius: Some(7),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(6),
            ..NodeStyle::default()
        },
        active: false,
        service: "service.ui.conversation".to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "set_settings_tab".to_owned(),
        payload: json!({ "tab": "workspaces" }),
        children: vec![nodes::row(6, items), nodes::row(4, right)],
        context_menu: Vec::new(),
    };
    nodes::boxed(
        NodeStyle {
            padding_x: Some(8),
            padding_y: Some(2),
            ..NodeStyle::default()
        },
        vec![row],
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
    let query = input.studio.search_query.to_lowercase();
    let matched: Vec<&SessionMeta> = input
        .sessions
        .iter()
        .filter(|session| !session.is_subagent() && matches(session, &query))
        .collect();
    let child_counts = count_running_subagents(input.sessions, input.running_ids);
    let effective_running = expand_running_to_roots(input.sessions, input.running_ids);
    let active_root = input
        .studio
        .selected_session_id
        .as_deref()
        .map(|id| root_ancestor(id, input.sessions));
    let project_name = input
        .projects
        .active
        .as_ref()
        .map_or("No project", |project| project.name.as_str());
    let meta = ThreadMeta {
        studio: input.studio,
        runtimes: input.runtimes,
        project_name,
        provider_icon: input.provider_icon,
        child_counts: &child_counts,
        running_ids: &effective_running,
        active_root_id: active_root,
    };
    let children = if matched.is_empty() {
        empty_threads(&query)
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

fn empty_threads(query: &str) -> Vec<UiNode> {
    let copy = if query.is_empty() {
        "No threads yet"
    } else {
        "No matching threads"
    };
    vec![nodes::boxed(
        NodeStyle {
            padding_x: Some(10),
            padding_y: Some(8),
            ..NodeStyle::default()
        },
        vec![nodes::label(copy, TextSize::Xs, UiTone::Muted, false)],
    )]
}

fn matches(session: &SessionMeta, query: &str) -> bool {
    query.is_empty()
        || session.title.to_lowercase().contains(query)
        || session.id.to_lowercase().contains(query)
}

fn project_monogram(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    if words.len() >= 2 {
        let a = words[0].chars().next().unwrap_or('N');
        let b = words[1].chars().next().unwrap_or('O');
        return format!("{a}{b}").to_uppercase();
    }
    let chars: Vec<char> = words
        .first()
        .copied()
        .unwrap_or("NO")
        .chars()
        .collect();
    match chars.as_slice() {
        [] => "NO".to_owned(),
        [only] => only.to_uppercase().to_string(),
        [first, .., last] => format!("{first}{last}").to_uppercase(),
    }
}

fn project_badge(project_name: &str, highlighted: bool) -> UiNode {
    if project_name == "No project" {
        return nodes::icon("folder", 13, UiTone::Muted);
    }
    let (bg, tone) = if highlighted {
        (SurfaceBg::AccentSoft, UiTone::Accent)
    } else {
        (SurfaceBg::Hover, UiTone::Muted)
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(18),
            padding_x: Some(4),
            radius: Some(5),
            bg: Some(bg),
            align: Some(Align::Center),
            justify: Some(Justify::Center),
            ..NodeStyle::default()
        },
        vec![nodes::label(
            project_monogram(project_name),
            TextSize::Xs,
            tone,
            true,
        )],
    )
}

fn thread_card(meta: &ThreadMeta<'_>, session: &SessionMeta) -> UiNode {
    let selected = meta.studio.active_view == "chat"
        && (meta.studio.selected_session_id.as_deref() == Some(session.id.as_str())
            || meta.active_root_id == Some(session.id.as_str()));
    let group_id = format!("thread-row-{}", session.id);
    let top_row = thread_card_top(meta, session, &group_id, selected);
    let title = nodes::label(
        truncate_label(&session.title, 32),
        TextSize::Sm,
        UiTone::Default,
        selected,
    );
    let bottom_row = thread_card_bottom(meta, session);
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
        children: vec![top_row, title, bottom_row],
        context_menu: thread_context_menu(session),
    }
}

fn thread_context_menu(session: &SessionMeta) -> Vec<DropdownItem> {
    vec![
        DropdownItem {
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
        },
        DropdownItem {
            id: format!("ctx-del-thread-{}", session.id),
            label: "Delete thread".to_owned(),
            subtitle: None,
            icon: Some("x".to_owned()),
            badge: None,
            group: None,
            group_icon: None,
            divider: MenuDivider::Before,
            active: false,
            disabled: false,
            tone: UiTone::Danger,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            action_id: "delete_session".to_owned(),
            payload: json!({ "session_id": &session.id }),
            pin: None,
        },
    ]
}

fn thread_card_top(
    meta: &ThreadMeta<'_>,
    session: &SessionMeta,
    group_id: &str,
    selected: bool,
) -> UiNode {
    let running = meta.running_ids.contains(&session.id);
    let left = nodes::row(
        6,
        vec![
            project_badge(meta.project_name, selected || running),
            nodes::label(
                truncate_label(meta.project_name, 16),
                TextSize::Xs,
                UiTone::Muted,
                false,
            ),
        ],
    );
    let mut right_items = Vec::new();
    if running {
        right_items.push(UiNode::Spinner {
            label: None,
            size: Some(12),
        });
        right_items.push(nodes::label("Working", TextSize::Xs, UiTone::Accent, true));
    } else if session.parent_session_id.is_some() {
        let (icon_name, kind_label) = child_badge(&session.title);
        right_items.push(nodes::icon(icon_name, 11, UiTone::Muted));
        right_items.push(nodes::label(kind_label, TextSize::Xs, UiTone::Muted, false));
    }
    right_items.push(delete_trigger(session, group_id));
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

fn child_badge(title: &str) -> (&'static str, &'static str) {
    if title.starts_with('@') {
        ("users", "Swarm")
    } else if title.starts_with('[') {
        ("bot", "Subagent")
    } else {
        ("git-branch", "Fork")
    }
}

fn delete_trigger(session: &SessionMeta, group_id: &str) -> UiNode {
    let button = Action::new(
        &format!("thread-del-{}", session.id),
        SERVICE,
        "delete_session",
    )
    .icon("x")
    .tooltip("Delete thread")
    .variant(ButtonVariant::CompactIcon)
    .payload(json!({ "session_id": &session.id }))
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

fn thread_card_bottom(meta: &ThreadMeta<'_>, session: &SessionMeta) -> UiNode {
    let target = meta.runtimes.target_for(&session.id);
    let left = nodes::row(
        6,
        vec![
            nodes::icon(runtime::icon(&target), 13, UiTone::Muted),
            nodes::label(
                truncate_label(&target.label, 16),
                TextSize::Xs,
                UiTone::Muted,
                false,
            ),
        ],
    );
    let mut right_items = Vec::new();
    let child_count = meta.child_counts.get(&session.id).copied().unwrap_or(0);
    if child_count > 0 {
        right_items.push(nodes::icon("bot", 12, UiTone::Warning));
        right_items.push(nodes::label(
            format!("+{child_count}"),
            TextSize::Xs,
            UiTone::Warning,
            true,
        ));
    }
    if let Some(icon) = meta.provider_icon {
        right_items.push(nodes::icon(icon, 15, UiTone::Default));
    }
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

fn truncate_label(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}
