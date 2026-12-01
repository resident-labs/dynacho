use dyna_room::types::{SessionState, Surface};
use nacho_contracts::topics;
use nacho_contracts::ui::{
    Align, AnimationEasing, AnimationKind, AnimationSpec, Axis, NodeStyle, TextSize, UiActionReq,
    UiActionRes, UiNode, UiSurface, UiTone,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{self, RoomsState};
use crate::commands;
use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::mentions::parse_mentions;
use crate::ops::{self, RoomSummary, SessionSummary};
use crate::panel;
use crate::room_settings;
use crate::store;
use crate::ui_escape;
use crate::ui_forward;
use crate::ui_session;
use crate::ui_sessions;
use crate::ui_view;

pub(crate) const UI_PLUGIN_ID: &str = "dyna.ui";
const UI_STATE_NAMESPACE: &str = "dyna_ui_state";
const UI_SELECTION_KEY: &str = "selection";
pub(crate) const UI_SERVICE: &str = "service.dyna_ui";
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
    state: &RoomsState,
    host: &H,
    req: RenderSlotReq,
) -> Result<UiSurface, HostError> {
    match req.slot.as_str() {
        ui_view::SLOT => {
            let surface = ui_view::render(host, state.config.owner_utc_offset_minutes).await;
            ui_escape::sync(state, host, ui_forward::on_screen(host).await).await;
            surface
        }
        ui_session::SLOT => {
            let surface = ui_session::render(host).await;
            ui_escape::sync(state, host, panel::holds::shown(host).await).await;
            surface
        }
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

async fn post_text<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    payload: Value,
) -> Result<Value, HostError> {
    let text = decode::<ui_session::ComposerPayload>(payload)?.into_text();
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = fetch_selection(host).await;
    let Some(active) = select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Err(HostError::new("no_room", "no room is selected"));
    };
    let quote = ui_forward::load(host, &active.id).await;
    if text.trim().is_empty() && quote.is_none() {
        return Ok(Value::Null);
    }
    let Some(text) = commands::from_composer(host, &active.id, text).await? else {
        emit_ui_updated(host, "room_banner").await;
        return Ok(Value::Null);
    };
    let tree = store::get_tree(host, &active.id).await?.unwrap_or_default();
    let parsed = parse_mentions(&text, tree.sessions.values());
    let req = api::OwnerPostReq {
        room_id: active.id.clone(),
        text: parsed.text,
        mentions: parsed.mentions,
        reply_to: String::new(),
        forward: quote.as_ref().map(|q| q.post.clone()),
    };
    let posted = api::owner_post(state, host, Surface::Feed, req).await?;
    if quote.is_some() {
        ui_forward::clear(host, &active.id).await?;
    }
    encode(&posted)
}

pub(crate) async fn handle_action<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: UiActionReq,
) -> UiActionRes {
    match room_action(state, host, req).await {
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

async fn room_action<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: UiActionReq,
) -> Result<Value, HostError> {
    match req.action_id.as_str() {
        "rooms.set_paused" => {
            encode(&room_settings::set_paused(state, host, decode(req.payload)?).await?)
        }
        "rooms.post_text" => post_text(state, host, req.payload).await,
        "rooms.forward_post" => ui_forward::choose(host, req.payload).await,
        "rooms.remove_forward" => ui_forward::remove(host).await,
        "rooms.escape" => ui_escape::escape(host).await,
        commands::ACTION_DISMISS_BANNER => commands::dismiss(host).await,
        _ => session_action(state, host, req).await,
    }
}

async fn session_action<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: UiActionReq,
) -> Result<Value, HostError> {
    match req.action_id.as_str() {
        "rooms.new_session" => ui_sessions::new_session(state, host, req.payload).await,
        "rooms.post_dm" => ui_session::post_dm(state, host, req.payload).await,
        "rooms.stop_turn" => ui_session::stop_turn(host).await,
        "rooms.toggle_panel" => panel::toggle::toggle(host).await,
        "rooms.open_hold_modal" => panel::holds::open(host, req.payload).await,
        "rooms.close_hold_modal" => panel::holds::close(host).await,
        action_id => Err(HostError::new(
            "unknown_action",
            format!("unknown action '{action_id}'"),
        )),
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
