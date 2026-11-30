use dyna_room::types::SessionState;
use nacho_contracts::services;
use nacho_contracts::topics;
use nacho_contracts::ui::{
    ButtonVariant, NodeStyle, RegisterUiProviderReq, UiActionReq, UiActionRes, UiNode, UiRenderReq, UiSlot, UiSurface,
    UiTone, UnregisterPluginUiReq,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::ops::{self, RoomSummary, SessionSummary};

const UI_PLUGIN_ID: &str = "dyna.ui";
const UI_SERVICE: &str = "service.dyna_ui";
const SIDEBAR_PROVIDER_ID: &str = "dyna.rooms.sidebar-tree";
const HEADER_PROVIDER_ID: &str = "dyna.rooms.header-controls";
const SLOT_SIDEBAR_TOP: &str = "sidebar_top";
const SLOT_HEADER_EXTRA: &str = "header_extra";

#[derive(Debug, Default, Deserialize)]
struct UiSelectionView {
    #[serde(default)]
    active_room_id: Option<String>,
    #[serde(default)]
    active_session_id: Option<String>,
}

pub(crate) async fn register_providers<H: Host + ?Sized>(host: &H) {
    let providers = [
        RegisterUiProviderReq {
            id: SIDEBAR_PROVIDER_ID.to_owned(),
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            slot: UiSlot::Named {
                name: SLOT_SIDEBAR_TOP.to_owned(),
            },
            priority: 10,
        },
        RegisterUiProviderReq {
            id: HEADER_PROVIDER_ID.to_owned(),
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            slot: UiSlot::Named {
                name: SLOT_HEADER_EXTRA.to_owned(),
            },
            priority: 10,
        },
    ];
    for provider in providers {
        if let Ok(payload) = encode(&provider) {
            let _ = host.call(services::UI, "register_provider", payload).await;
        }
    }
}

pub(crate) async fn unregister_providers<H: Host + ?Sized>(host: &H) {
    let req = UnregisterPluginUiReq {
        plugin_id: ID.to_owned(),
    };
    if let Ok(payload) = encode(&req) {
        let _ = host.call(services::UI, "unregister_plugin", payload).await;
    }
}

pub(crate) async fn emit_ui_updated<H: Host + ?Sized>(host: &H, kind: &str) {
    let _ = host
        .emit(topics::UI_UPDATED, json!({ "kind": kind, "plugin_id": ID }))
        .await;
}

pub(crate) async fn render_ui<H: Host + ?Sized>(
    host: &H,
    req: UiRenderReq,
) -> Result<UiSurface, HostError> {
    match req.slot {
        Some(UiSlot::Named { ref name }) if name == SLOT_SIDEBAR_TOP => {
            render_sidebar_tree(host).await
        }
        Some(UiSlot::Named { ref name }) if name == SLOT_HEADER_EXTRA => {
            render_header_controls(host).await
        }
        _ => Err(HostError::new(
            "unknown_slot",
            "unsupported UI slot for dyna.rooms",
        )),
    }
}

async fn fetch_selection<H: Host + ?Sized>(host: &H) -> UiSelectionView {
    call_json::<_, _, UiSelectionView>(host, UI_SERVICE, "get_selection", &Value::Null)
        .await
        .unwrap_or_default()
}

fn select_active_room<'a>(
    rooms: &'a [RoomSummary],
    active: Option<&str>,
) -> Option<&'a RoomSummary> {
    rooms.iter().find(|r| Some(r.id.as_str()) == active)
}

fn surface(id: &str, slot: &str, root: UiNode) -> UiSurface {
    UiSurface {
        id: id.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        slot: UiSlot::Named {
            name: slot.to_owned(),
        },
        priority: 10,
        root,
    }
}

fn empty_box() -> UiNode {
    UiNode::Box {
        style: NodeStyle::default(),
        children: Vec::new(),
    }
}

async fn render_sidebar_tree<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = fetch_selection(host).await;
    let Some(active) = select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Ok(surface(SIDEBAR_PROVIDER_ID, SLOT_SIDEBAR_TOP, empty_box()));
    };
    let sessions = ops::list_sessions(host, &active.id).await?.sessions;
    let ordered = order_open_tree(&sessions);
    let root = UiNode::Column {
        gap: 8,
        children: vec![
            render_room_switcher(&rooms, &active.id),
            render_session_tree(&active.id, &ordered, selection.active_session_id.as_deref()),
        ],
    };
    Ok(surface(SIDEBAR_PROVIDER_ID, SLOT_SIDEBAR_TOP, root))
}

fn render_room_switcher(rooms: &[RoomSummary], active_room_id: &str) -> UiNode {
    let children = rooms
        .iter()
        .map(|room| {
            let is_active = room.id == active_room_id;
            UiNode::ActionButton {
                id: format!("dyna.rooms.select_room.{}", room.id),
                label: Some(room.name.clone()),
                icon: None,
                tooltip: None,
                variant: if is_active {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Secondary
                },
                service: UI_SERVICE.to_owned(),
                plugin_id: UI_PLUGIN_ID.to_owned(),
                action_id: "ui.select_room".to_owned(),
                payload: json!({ "room_id": room.id }),
                field_ids: Vec::new(),
                disabled: false,
            }
        })
        .collect();
    UiNode::Row { gap: 4, children }
}

fn render_session_tree(
    room_id: &str,
    sessions: &[&SessionSummary],
    active_session_id: Option<&str>,
) -> UiNode {
    let children = sessions
        .iter()
        .map(|summary| {
            let sess = &summary.session;
            let is_active = active_session_id == Some(sess.id.as_str());
            let mut row_items = vec![
                UiNode::StatusDot {
                    tone: if summary.busy {
                        UiTone::Success
                    } else {
                        UiTone::Muted
                    },
                    size: Some(8),
                },
                UiNode::Text {
                    value: sess.name.clone(),
                    tone: UiTone::Default,
                    bold: summary.depth == 0,
                },
            ];
            if summary.depth == 0 {
                row_items.push(UiNode::Badge {
                    label: "root".to_owned(),
                    tone: UiTone::Accent,
                });
            }
            let indent = u16::try_from(summary.depth)
                .unwrap_or(u16::MAX)
                .saturating_mul(12)
                .saturating_add(4);
            UiNode::Clickable {
                id: format!("dyna.rooms.select_session.{}", sess.id),
                style: NodeStyle {
                    padding_x: Some(indent),
                    ..Default::default()
                },
                active: is_active,
                service: UI_SERVICE.to_owned(),
                plugin_id: UI_PLUGIN_ID.to_owned(),
                action_id: "ui.select_session".to_owned(),
                payload: json!({ "room_id": room_id, "session_id": sess.id }),
                children: vec![UiNode::Row {
                    gap: 6,
                    children: row_items,
                }],
                context_menu: Vec::new(),
            }
        })
        .collect();
    UiNode::Column { gap: 4, children }
}

fn order_open_tree(sessions: &[SessionSummary]) -> Vec<&SessionSummary> {
    let mut open: Vec<&SessionSummary> = sessions
        .iter()
        .filter(|s| s.session.state != SessionState::Closed)
        .collect();
    open.sort_by(|a, b| {
        a.session
            .created_at_ms
            .cmp(&b.session.created_at_ms)
            .then_with(|| a.session.id.cmp(&b.session.id))
    });
    let mut out = Vec::with_capacity(open.len());
    append_children(&open, None, &mut out);
    for item in open {
        if !out.iter().any(|s| s.session.id == item.session.id) {
            out.push(item);
        }
    }
    out
}

fn append_children<'a>(
    open: &[&'a SessionSummary],
    parent: Option<&str>,
    out: &mut Vec<&'a SessionSummary>,
) {
    for item in open {
        if item.session.parent.as_deref() == parent {
            out.push(item);
            append_children(open, Some(item.session.id.as_str()), out);
        }
    }
}

async fn render_header_controls<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = fetch_selection(host).await;
    let Some(active) = select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Ok(surface(HEADER_PROVIDER_ID, SLOT_HEADER_EXTRA, empty_box()));
    };
    let (status_label, status_tone, toggle_label) = if active.paused {
        ("Paused", UiTone::Warning, "Resume")
    } else {
        ("Active", UiTone::Success, "Pause")
    };
    let root = UiNode::Row {
        gap: 8,
        children: vec![
            UiNode::Text {
                value: active.name.clone(),
                tone: UiTone::Default,
                bold: true,
            },
            UiNode::Badge {
                label: status_label.to_owned(),
                tone: status_tone,
            },
            UiNode::ActionButton {
                id: format!("dyna.rooms.toggle_pause.{}", active.id),
                label: Some(toggle_label.to_owned()),
                icon: None,
                tooltip: None,
                variant: ButtonVariant::Secondary,
                service: SERVICE.to_owned(),
                plugin_id: ID.to_owned(),
                action_id: "rooms.set_paused".to_owned(),
                payload: json!({ "room_id": active.id, "paused": !active.paused }),
                field_ids: Vec::new(),
                disabled: false,
            },
        ],
    };
    Ok(surface(HEADER_PROVIDER_ID, SLOT_HEADER_EXTRA, root))
}

pub(crate) async fn handle_action<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: UiActionReq,
) -> UiActionRes {
    let outcome = match req.action_id.as_str() {
        "rooms.set_paused" => match decode(req.payload) {
            Ok(paused) => ops::set_paused(state, host, paused).await.map(|res| encode(&res)),
            Err(err) => Err(err),
        },
        action_id => {
            return UiActionRes {
                ok: false,
                message: Some(format!("unknown action '{action_id}'")),
                data: Value::Null,
            };
        }
    };
    match outcome.and_then(|data| data) {
        Ok(data) => UiActionRes {
            ok: true,
            message: None,
            data,
        },
        Err(err) => UiActionRes {
            ok: false,
            message: Some(format!("{}: {}", err.code, err.message)),
            data: Value::Null,
        },
    }
}
