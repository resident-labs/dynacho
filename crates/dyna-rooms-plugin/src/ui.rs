use dyna_room::types::{SessionState, Surface};
use nacho_contracts::topics;
use nacho_contracts::ui::{
    Align, AnimationEasing, AnimationKind, AnimationSpec, Axis, ButtonVariant, NodeStyle, TextSize,
    UiActionReq, UiActionRes, UiNode, UiSurface, UiTone,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{self, RoomsState};
use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::ops::{self, RoomSummary, SessionSummary};
use crate::panel;
use crate::store;
use crate::ui_session;
use crate::ui_sessions;
use crate::ui_view;

pub(crate) const UI_PLUGIN_ID: &str = "dyna.ui";
const UI_STATE_NAMESPACE: &str = "dyna_ui_state";
const UI_SELECTION_KEY: &str = "selection";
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
        (ui_sessions::PROVIDER_ID, ui_sessions::SLOT),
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
        ui_sessions::SLOT => ui_sessions::render(host).await,
        _ => Err(HostError::new(
            "unknown_slot",
            "unsupported UI slot for dyna.rooms",
        )),
    }
}

pub(crate) async fn fetch_selection<H: Host + ?Sized>(host: &H) -> UiSelectionView {
    store::get_kv::<_, UiSelectionView>(host, UI_STATE_NAMESPACE, UI_SELECTION_KEY)
        .await
        .ok()
        .flatten()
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
        "rooms.new_session" => ui_sessions::new_session(state, host, req.payload).await,
        "rooms.post_dm" => ui_session::post_dm(state, host, req.payload).await,
        "rooms.stop_turn" => ui_session::stop_turn(host).await,
        "rooms.toggle_panel" => panel::toggle::toggle(host).await,
        "rooms.open_hold_modal" => panel::holds::open(host, req.payload).await,
        "rooms.close_hold_modal" => panel::holds::close(host).await,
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

const BUSY_DOT: &str = "svg:<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\"><circle cx=\"12\" cy=\"12\" r=\"12\" fill=\"currentColor\"/></svg>";

pub(crate) fn busy_marker(label: Option<&str>) -> UiNode {
    let dot = UiNode::Icon {
        name: BUSY_DOT.to_owned(),
        size: Some(8),
        tone: UiTone::Accent,
        color: None,
    };
    let Some(text) = label else {
        return dot;
    };
    let mut children = vec![dot];
    children.push(UiNode::RichText {
        value: text.to_owned(),
        size: TextSize::Xs,
        tone: UiTone::Muted,
        bold: false,
        mono: false,
        color: None,
        size_px: None,
        weight: None,
    });
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(8),
            animation: Some(AnimationSpec {
                kind: AnimationKind::Pulse,
                duration_ms: 1400,
                easing: AnimationEasing::EaseInOut,
                repeat: true,
                live: true,
            }),
            ..NodeStyle::default()
        },
        children,
    }
}
