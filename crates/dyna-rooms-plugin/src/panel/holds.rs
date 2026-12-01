use dyna_room::types::SessionState;
use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, Justify, NodeStyle, TextSize, UiActionTarget, UiNode, UiTone,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::github::{self, Held, Item};
use super::nodes;
use crate::chat::nodes::Action;
use crate::host::{Host, HostError, decode};
use crate::manifest::{ID, SERVICE};
use crate::ops::SessionSummary;
use crate::sidebar::render::session_cards;
use crate::store::{self, NS_META};
use crate::ui;

const MODAL_KEY: &str = "ui_hold_modal";

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HoldKind {
    Prs,
    Issues,
    ChildSessions,
}

impl HoldKind {
    fn icon(self) -> &'static str {
        match self {
            Self::Prs => "git-pull-request",
            Self::Issues => "circle-dot",
            Self::ChildSessions => "users",
        }
    }

    fn label(self, count: usize) -> &'static str {
        match (self, count) {
            (Self::Prs, 1) => "PR",
            (Self::Prs, _) => "PRs",
            (Self::Issues, 1) => "Issue",
            (Self::Issues, _) => "Issues",
            (Self::ChildSessions, _) => "Child sessions",
        }
    }

    fn empty(self) -> &'static str {
        match self {
            Self::Prs => "No open PRs",
            Self::Issues => "No open issues",
            Self::ChildSessions => "No child sessions",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Prs => "prs",
            Self::Issues => "issues",
            Self::ChildSessions => "child_sessions",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct HoldModal {
    kind: HoldKind,
    session_id: String,
}

#[derive(Deserialize)]
struct OpenHoldPayload {
    kind: HoldKind,
}

pub(crate) fn children<'a>(
    sessions: &'a [SessionSummary],
    session_id: &str,
) -> Vec<&'a SessionSummary> {
    let mut children: Vec<&SessionSummary> = sessions
        .iter()
        .filter(|s| s.session.parent.as_deref() == Some(session_id))
        .filter(|s| s.session.state != SessionState::Closed)
        .collect();
    children.sort_by(|a, b| {
        a.session
            .created_at_ms
            .cmp(&b.session.created_at_ms)
            .then_with(|| a.session.id.cmp(&b.session.id))
    });
    children
}

pub(crate) fn section(held: &Held, child_count: usize) -> UiNode {
    let heading = nodes::boxed(
        NodeStyle {
            padding_x: Some(8),
            padding_y: Some(2),
            ..NodeStyle::default()
        },
        vec![nodes::bold("Holds", TextSize::Xs, UiTone::Default)],
    );
    let mut rows = vec![heading];
    for (kind, count) in [
        (HoldKind::Prs, held.prs.len()),
        (HoldKind::Issues, held.issues.len()),
    ] {
        if count > 0 {
            rows.push(hold_row(kind, count, held.blocked));
        }
    }
    rows.push(hold_row(HoldKind::ChildSessions, child_count, false));
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            padding_y: Some(2),
            gap: Some(2),
            ..NodeStyle::default()
        },
        rows,
    )
}

fn hold_row(kind: HoldKind, count: usize, blocked: bool) -> UiNode {
    let left = vec![
        nodes::icon(kind.icon(), 13, UiTone::Muted),
        nodes::text(kind.label(count), TextSize::Xs, UiTone::Default),
        nodes::mono(count.to_string(), TextSize::Xs, UiTone::Muted),
    ];
    let mut right = Vec::new();
    if blocked {
        right.push(blocked_pill());
    }
    right.push(nodes::icon("chevron-right", 12, UiTone::Muted));
    UiNode::Clickable {
        id: format!("dyna.rooms.holds.{}", kind.key().replace('_', "-")),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            padding_x: Some(8),
            padding_y: Some(5),
            radius: Some(7),
            gap: Some(8),
            ..NodeStyle::default()
        },
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "rooms.open_hold_modal".to_owned(),
        payload: json!({ "kind": kind.key() }),
        children: vec![nodes::row(6, left), nodes::row(6, right)],
        context_menu: Vec::new(),
    }
}

fn blocked_pill() -> UiNode {
    UiNode::Badge {
        label: "Blocked".to_owned(),
        tone: UiTone::Danger,
    }
}

fn item_line(item: &Item, icon: &str, blocked: bool) -> UiNode {
    let mut children = vec![
        nodes::icon(icon, 13, UiTone::Muted),
        nodes::text(item.label(), TextSize::Sm, UiTone::Accent),
    ];
    if blocked {
        children.push(blocked_pill());
    }
    UiNode::Clickable {
        id: format!("dyna.rooms.hold-item.{}", item.label()),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            padding_x: Some(8),
            padding_y: Some(5),
            radius: Some(7),
            gap: Some(8),
            ..NodeStyle::default()
        },
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "rooms.open_url".to_owned(),
        payload: json!({ "url": item.url() }),
        children,
        context_menu: Vec::new(),
    }
}

pub(crate) async fn open<H: Host + ?Sized>(host: &H, payload: Value) -> Result<Value, HostError> {
    let OpenHoldPayload { kind } = decode(payload)?;
    let Some(session_id) = ui::fetch_selection(host).await.active_session_id else {
        return Err(HostError::new("no_session", "no session is selected"));
    };
    let modal = HoldModal { kind, session_id };
    store::put_kv(host, NS_META, MODAL_KEY, &modal).await?;
    ui::emit_ui_updated(host, "hold_modal").await;
    Ok(Value::Null)
}

pub(crate) async fn close<H: Host + ?Sized>(host: &H) -> Result<Value, HostError> {
    store::del_kv(host, NS_META, MODAL_KEY).await?;
    ui::emit_ui_updated(host, "hold_modal").await;
    Ok(Value::Null)
}

pub(crate) async fn shown<H: Host + ?Sized>(host: &H) -> bool {
    let Ok(Some(stored)) = store::get_kv::<_, HoldModal>(host, NS_META, MODAL_KEY).await else {
        return false;
    };
    ui::fetch_selection(host).await.active_session_id == Some(stored.session_id)
}

pub(crate) async fn modal<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    sessions: &[SessionSummary],
) -> Option<UiNode> {
    let stored: HoldModal = store::get_kv(host, NS_META, MODAL_KEY)
        .await
        .ok()
        .flatten()?;
    if stored.session_id != session_id {
        let _ = store::del_kv(host, NS_META, MODAL_KEY).await;
        return None;
    }
    let kind = stored.kind;
    let rows = match kind {
        HoldKind::ChildSessions => {
            let all: Vec<&SessionSummary> = sessions.iter().collect();
            session_cards(room_id, &all, &children(sessions, session_id))
        }
        HoldKind::Prs | HoldKind::Issues => {
            let held = github::load(host, room_id, session_id).await;
            let items = if matches!(kind, HoldKind::Prs) {
                &held.prs
            } else {
                &held.issues
            };
            let line = |item: &Item| item_line(item, kind.icon(), held.blocked);
            items.iter().map(line).collect()
        }
    };
    Some(overlay(kind.label(rows.len()), kind.empty(), rows))
}

fn overlay(title: &str, empty: &str, rows: Vec<UiNode>) -> UiNode {
    let count = rows.len();
    let body = if rows.is_empty() {
        vec![nodes::boxed(
            NodeStyle {
                padding_x: Some(8),
                ..NodeStyle::default()
            },
            vec![nodes::text(empty, TextSize::Sm, UiTone::Muted)],
        )]
    } else {
        rows
    };
    let scroll = UiNode::Scroll {
        id: "dyna.rooms.hold-modal-scroll".to_owned(),
        style: NodeStyle {
            axis: Axis::Vertical,
            height: (count > 9).then_some(420),
            padding_x: Some(12),
            padding_y: Some(10),
            gap: Some(6),
            ..NodeStyle::default()
        },
        mode: nacho_contracts::ui::ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children: body,
    };
    let modal = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            width: Some(520),
            ..NodeStyle::default()
        },
        vec![nodes::card(vec![modal_header(title, count), scroll])],
    );
    UiNode::Overlay {
        id: "dyna.rooms.hold-modal".to_owned(),
        dim_backdrop: true,
        dismiss: Some(UiActionTarget {
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            action_id: "rooms.close_hold_modal".to_owned(),
            payload: Value::Null,
        }),
        children: vec![modal],
    }
}

fn modal_header(title: &str, count: usize) -> UiNode {
    let title = nodes::row(
        6,
        vec![
            nodes::bold(title, TextSize::Sm, UiTone::Default),
            nodes::text(count.to_string(), TextSize::Sm, UiTone::Muted),
        ],
    );
    let inset = nodes::boxed(
        NodeStyle {
            padding_x: Some(12),
            ..NodeStyle::default()
        },
        vec![title],
    );
    let close = Action::new(
        "dyna.rooms.hold-modal.close",
        SERVICE,
        "rooms.close_hold_modal",
    )
    .icon("x")
    .tooltip("Close")
    .variant(ButtonVariant::Icon)
    .build();
    let mut style = nodes::header_style();
    style.justify = Some(Justify::Between);
    nodes::boxed(style, vec![inset, close])
}
