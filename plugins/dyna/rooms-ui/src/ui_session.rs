use std::collections::BTreeMap;

use dyna_room::api::{OwnerDmReq, RoomTree};
use dyna_room::types::{AttachmentRef, SessionState};
use nacho_contracts::services;
use nacho_contracts::tools::CancelTurnReq;
use nacho_contracts::ui::{NodeStyle, UiNode, UiSurface, UiTone};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::UiState;
use crate::chat::{events, header, nodes, stage};
use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::panel;
use crate::rooms;
use crate::ui::{self, UI_SHELL};

pub(crate) const SLOT: &str = "dyna_rooms_session";
pub(crate) const PROVIDER_ID: &str = "dyna.rooms.session-view";
const VIEW_ID: &str = "dyna.session";

#[derive(Deserialize)]
pub(crate) struct ComposerPayload {
    #[serde(default)]
    text: String,
    #[serde(default)]
    fields: BTreeMap<String, String>,
    #[serde(default)]
    attachments: Vec<AttachmentRef>,
}

impl ComposerPayload {
    pub(crate) fn into_parts(self) -> (String, Vec<AttachmentRef>) {
        let text = if self.text.is_empty() {
            self.fields.into_values().next().unwrap_or_default()
        } else {
            self.text
        };
        (text, self.attachments)
    }
}

pub(crate) async fn register<H: Host + ?Sized>(host: &H) {
    let view = json!({
        "id": VIEW_ID,
        "plugin_id": ID,
        "title": "Session",
        "icon": "users",
        "slot": SLOT,
        "order": 11,
    });
    let _ = call_void(host, UI_SHELL, "register_view", &view).await;
    let provider = json!({
        "id": PROVIDER_ID,
        "plugin_id": ID,
        "service": SERVICE,
        "slot": SLOT,
        "priority": 10,
    });
    let _ = call_void(host, UI_SHELL, "register_slot_provider", &provider).await;
}

pub(crate) async fn render<H: Host + ?Sized>(
    state: &UiState,
    host: &H,
) -> Result<UiSurface, HostError> {
    let rooms = rooms::list_rooms(host).await?.rooms;
    let selection = ui::fetch_selection(host).await;
    let active = ui::select_active_room(&rooms, selection.active_room_id.as_deref());
    let Some(active) = active else {
        return Ok(ui::surface(PROVIDER_ID, muted("No session selected")));
    };
    let sessions = rooms::list_sessions(host, &active.id).await?.sessions;
    let selected = sessions
        .iter()
        .find(|s| selection.active_session_id.as_deref() == Some(s.session.id.as_str()));
    let Some(selected) = selected else {
        return Ok(ui::surface(PROVIDER_ID, muted("No session selected")));
    };
    let session_id = selected.session.id.as_str();
    let panel_open = panel::toggle::is_open(host).await;
    let (held, side) = if panel_open {
        let held = panel::github::load(host, &active.id, session_id).await;
        let side = panel::render::render(session_id, &sessions, &held);
        (held, Some(side))
    } else {
        (panel::github::Held::default(), None)
    };
    let place = events::PostPlace {
        session_id,
        room: &active.name,
        tree: RoomTree {
            sessions: sessions
                .iter()
                .map(|s| (s.session.id.clone(), s.session.clone()))
                .collect(),
        },
    };
    let clock = crate::ui::clock(host).await;
    let stage = stage::stage(
        state.session_events(),
        host,
        stage::StageInput {
            place: &place,
            selected,
            room_runtime: active.runtime.as_deref(),
            panel: side,
            clock,
        },
    )
    .await;
    let mut children = vec![header::header(active, selected, panel_open), stage];
    children.extend(panel::holds::modal(host, &active.id, session_id, &sessions, &held).await);
    Ok(ui::surface(PROVIDER_ID, nodes::stage(children)))
}

fn muted(text: &str) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            padding_x: Some(24),
            padding_y: Some(20),
            ..NodeStyle::default()
        },
        children: vec![UiNode::Text {
            value: text.to_owned(),
            tone: UiTone::Muted,
            bold: false,
        }],
    }
}

pub(crate) async fn post_dm<H: Host + ?Sized>(
    host: &H,
    payload: Value,
) -> Result<Value, HostError> {
    let (text, attachments) = decode::<ComposerPayload>(payload)?.into_parts();
    if text.trim().is_empty() && attachments.is_empty() {
        return Ok(Value::Null);
    }
    let rooms = rooms::list_rooms(host).await?.rooms;
    let selection = ui::fetch_selection(host).await;
    let Some(active) = ui::select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Err(HostError::new("no_session", "no session is selected"));
    };
    let sessions = rooms::list_sessions(host, &active.id).await?.sessions;
    let target = sessions
        .iter()
        .find(|s| selection.active_session_id.as_deref() == Some(s.session.id.as_str()))
        .filter(|s| s.session.state != SessionState::Closed)
        .ok_or_else(|| HostError::new("no_session", "no open session is selected"))?;
    let req = OwnerDmReq {
        room_id: active.id.clone(),
        session_id: target.session.id.clone(),
        text,
        attachments,
    };
    encode(&rooms::owner_dm(host, &req).await?)
}

#[derive(Deserialize)]
struct SetProfilePayload {
    room_id: String,
    session_id: String,
    profile: String,
}

pub(crate) async fn set_profile<H: Host + ?Sized>(
    host: &H,
    payload: Value,
) -> Result<Value, HostError> {
    let req: SetProfilePayload = decode(payload)?;
    let room_id = req.room_id.trim();
    let session_id = req.session_id.trim();
    let profile = req.profile.trim();
    if room_id.is_empty() || session_id.is_empty() || profile.is_empty() {
        return Err(HostError::new(
            "invalid_args",
            "room_id, session_id, and profile are required",
        ));
    }
    rooms::owner_set_profile(host, room_id, session_id, profile).await
}

#[derive(Deserialize)]
struct SetRuntimePayload {
    room_id: String,
    session_id: String,
    #[serde(default)]
    runtime: Option<String>,
}

pub(crate) async fn set_runtime<H: Host + ?Sized>(
    host: &H,
    payload: Value,
) -> Result<Value, HostError> {
    let req: SetRuntimePayload = decode(payload)?;
    let room_id = req.room_id.trim();
    let session_id = req.session_id.trim();
    if room_id.is_empty() || session_id.is_empty() {
        return Err(HostError::new(
            "invalid_args",
            "room_id and session_id are required",
        ));
    }
    let runtime = req
        .runtime
        .as_deref()
        .map(str::trim)
        .filter(|rt| !rt.is_empty());
    rooms::owner_set_session_runtime(host, room_id, session_id, runtime).await
}

pub(crate) async fn stop_turn<H: Host + ?Sized>(host: &H) -> Result<Value, HostError> {
    let selection = ui::fetch_selection(host).await;
    let Some(session_id) = selection.active_session_id else {
        return Err(HostError::new("no_session", "no session is selected"));
    };
    let req = CancelTurnReq { session_id };
    match call_json::<_, _, Value>(host, services::RUNTIMES, "cancel_turn", &req).await {
        Ok(_) => {}
        Err(err) if err.code == "service_not_found" => {
            call_json::<_, _, Value>(host, services::LOOP, "cancel_turn", &req).await?;
        }
        Err(err) => return Err(err),
    }
    ui::emit_ui_updated(host, "turn_stopped").await;
    Ok(Value::Null)
}
