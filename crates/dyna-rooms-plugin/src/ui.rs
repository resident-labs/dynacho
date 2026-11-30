use dyna_room::types::{SessionState, Surface};
use nacho_contracts::topics;
use nacho_contracts::ui::{
    ButtonVariant, NodeStyle, UiActionReq, UiActionRes, UiNode, UiSurface, UiTone,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{self, RoomsState};
use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::ops::{self, RoomSummary, SessionSummary};
use crate::ui_panel;
use crate::ui_session;
use crate::ui_view;

pub(crate) const UI_PLUGIN_ID: &str = "dyna.ui";
pub(crate) const UI_SERVICE: &str = "service.dyna_ui";
const HEADER_PROVIDER_ID: &str = "dyna.rooms.header-controls";
const SLOT_HEADER_EXTRA: &str = "header_extra";
pub(crate) const UI_SHELL: &str = "service.ui.shell";

#[derive(Debug, Deserialize)]
pub(crate) struct RenderSlotReq {
    slot: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct UiSelectionView {
    #[serde(default)]
    pub(crate) active_room_id: Option<String>,
    #[serde(default)]
    pub(crate) active_session_id: Option<String>,
}

pub(crate) async fn register_providers<H: Host + ?Sized>(host: &H) {
    let view = json!({
        "id": ID,
        "plugin_id": ID,
        "title": "Rooms",
        "icon": "users",
        "slot": ui_view::SLOT,
        "order": 10,
    });
    let _ = call_void(host, UI_SHELL, "register_view", &view).await;
    for (id, slot) in [
        (HEADER_PROVIDER_ID, SLOT_HEADER_EXTRA),
        (ui_view::PROVIDER_ID, ui_view::SLOT),
    ] {
        let provider = json!({
            "id": id,
            "plugin_id": ID,
            "service": SERVICE,
            "slot": slot,
            "priority": 10,
        });
        let _ = call_void(host, UI_SHELL, "register_slot_provider", &provider).await;
    }
    ui_session::register(host).await;
}

pub(crate) async fn unregister_providers<H: Host + ?Sized>(host: &H) {
    let _ = call_void(host, UI_SHELL, "unregister_plugin", &json!({ "plugin_id": ID })).await;
}

pub(crate) async fn emit_ui_updated<H: Host + ?Sized>(host: &H, kind: &str) {
    let _ = host
        .emit(topics::UI_UPDATED, json!({ "kind": kind, "plugin_id": ID }))
        .await;
}

pub(crate) async fn render_ui<H: Host + ?Sized>(
    host: &H,
    req: RenderSlotReq,
) -> Result<UiSurface, HostError> {
    match req.slot.as_str() {
        SLOT_HEADER_EXTRA => render_header_controls(host).await,
        ui_view::SLOT => ui_view::render(host).await,
        ui_session::SLOT => ui_session::render(host).await,
        _ => Err(HostError::new(
            "unknown_slot",
            "unsupported UI slot for dyna.rooms",
        )),
    }
}

pub(crate) async fn fetch_selection<H: Host + ?Sized>(host: &H) -> UiSelectionView {
    call_json::<_, _, UiSelectionView>(host, UI_SERVICE, "get_selection", &Value::Null)
        .await
        .unwrap_or_default()
}

pub(crate) fn select_active_room<'a>(
    rooms: &'a [RoomSummary],
    active: Option<&str>,
) -> Option<&'a RoomSummary> {
    rooms.iter().find(|r| Some(r.id.as_str()) == active)
}

pub(crate) fn surface(id: &str, root: UiNode) -> UiSurface {
    UiSurface {
        id: id.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: 10,
        root,
    }
}

pub(crate) fn empty_box() -> UiNode {
    UiNode::Box {
        style: NodeStyle::default(),
        children: Vec::new(),
    }
}

fn session_row_items(summary: &SessionSummary) -> Vec<UiNode> {
    let sess = &summary.session;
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
    if summary.busy {
        row_items.push(UiNode::Badge {
            label: "busy".to_owned(),
            tone: UiTone::Success,
        });
    }
    row_items
}

pub(crate) fn render_session_tree(
    room_id: &str,
    sessions: &[&SessionSummary],
    active_session_id: Option<&str>,
) -> UiNode {
    let children = sessions
        .iter()
        .map(|summary| {
            let sess = &summary.session;
            let is_active = active_session_id == Some(sess.id.as_str());
            let row_items = session_row_items(summary);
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

pub(crate) fn order_open_tree(sessions: &[SessionSummary]) -> Vec<&SessionSummary> {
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
        return Ok(surface(HEADER_PROVIDER_ID, empty_box()));
    };
    Ok(surface(HEADER_PROVIDER_ID, header_row(active)))
}

pub(crate) fn header_row(active: &RoomSummary) -> UiNode {
    let (status_label, status_tone, toggle_label) = if active.paused {
        ("Paused", UiTone::Warning, "Resume")
    } else {
        ("Active", UiTone::Success, "Pause")
    };
    UiNode::Row {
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
    }
}

#[derive(Deserialize)]
struct PostTextPayload {
    text: String,
}

async fn post_text<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    payload: Value,
) -> Result<Value, HostError> {
    let PostTextPayload { text } = decode(payload)?;
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = fetch_selection(host).await;
    let Some(active) = select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Err(HostError::new("no_room", "no room is selected"));
    };
    let req = api::OwnerPostReq {
        room_id: active.id.clone(),
        text,
        mentions: Vec::new(),
        reply_to: String::new(),
    };
    encode(&api::owner_post(state, host, Surface::Feed, req).await?)
}

pub(crate) async fn handle_action<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: UiActionReq,
) -> UiActionRes {
    let outcome = match req.action_id.as_str() {
        "rooms.set_paused" => match decode(req.payload) {
            Ok(paused) => ops::set_paused(state, host, paused)
                .await
                .and_then(|res| encode(&res)),
            Err(err) => Err(err),
        },
        "rooms.post_text" => post_text(state, host, req.payload).await,
        "rooms.new_session" => ui_panel::new_session(state, host, req.payload).await,
        "rooms.post_dm" => ui_session::post_dm(state, host, req.payload).await,
        action_id => {
            return UiActionRes {
                ok: false,
                message: Some(format!("unknown action '{action_id}'")),
                data: Value::Null,
            };
        }
    };
    match outcome {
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
