use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::models::UiSelection;
use crate::new_room;
use crate::paused;
use crate::rail;
use crate::rooms;
use crate::settings;
use crate::shell::{
    self, SLOT_HOME_NOTICES, SLOT_LEFT_RAIL, SLOT_SETTINGS, VIEW_HOME, VIEW_ROOMS, VIEW_SESSION,
    VIEW_SETTINGS,
};
use crate::store;

#[derive(Debug, serde::Deserialize)]
struct RenderSlotReq {
    slot: String,
}

#[derive(Clone, Copy)]
pub(crate) struct CallMeta<'a> {
    pub service: &'a str,
    pub method: &'a str,
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    if meta.service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {}.{}", meta.service, meta.method),
        ));
    }
    match meta.method {
        "get_selection" => encode(&resolve_selection(host).await?),
        "render_ui" => render_ui(host, decode(input)?).await,
        "ui_action" => encode(&handle_ui_action(host, decode(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {SERVICE}.{}", meta.method),
        )),
    }
}

async fn handle_ui_action<H: Host + ?Sized>(
    host: &H,
    req: UiActionReq,
) -> Result<UiActionRes, HostError> {
    match req.action_id.as_str() {
        "ui.select_room" => handle_select_room(host, &req.payload).await,
        "ui.select_home" => handle_select_home(host).await,
        "ui.select_session" => handle_select_session(host, &req.payload).await,
        "ui.set_depth_filter" => handle_set_depth_filter(host, &req.payload).await,
        paused::ACTION_DISMISS_NOTICE => handle_dismiss_notice(host).await,
        settings::ACTION_SET_TAB => handle_set_settings_tab(host, &req.payload).await,
        settings::runtimes::ACTION_SET_DEFAULT => {
            settings::runtimes::set_default(host, &req.payload).await
        }
        settings::rooms::ACTION_OPEN_ROOM => settings::rooms::open(host, &req.payload).await,
        settings::rooms::ACTION_RENAME => settings::rooms::rename(host, &req.payload).await,
        settings::rooms::ACTION_APPROVAL => settings::rooms::set_approval(host, &req.payload).await,
        settings::rooms::ACTION_RUNTIME => settings::rooms::set_runtime(host, &req.payload).await,
        settings::room_repos::ACTION_ADD => settings::room_repos::add(host, &req.payload).await,
        settings::room_repos::ACTION_SET_PR_EVENTS => {
            settings::room_repos::set_pr_events(host, &req.payload).await
        }
        settings::room_repos::ACTION_REMOVE => {
            settings::room_repos::remove(host, &req.payload).await
        }
        action_id => new_room::handle(host, action_id, &req.payload).await,
    }
}

pub(crate) async fn handle_select_room<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(room_id) = required_str(payload, "room_id") else {
        return Ok(invalid_action("room_id is required"));
    };
    if let Some(rejected) = reject_unknown_room(host, &room_id).await {
        return Ok(rejected);
    }
    let updated = store::update_selection(host, |sel| {
        sel.active_room_id = Some(room_id.clone());
        sel.active_session_id = None;
    })
    .await?;
    store::set_notice(host, "").await?;
    shell::set_view(host, VIEW_ROOMS).await?;
    emit_selection_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: encode(&updated)?,
    })
}

async fn handle_select_home<H: Host + ?Sized>(host: &H) -> Result<UiActionRes, HostError> {
    let updated = select_home(host).await?;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: encode(&updated)?,
    })
}

pub(crate) async fn select_home<H: Host + ?Sized>(host: &H) -> Result<UiSelection, HostError> {
    let updated = store::update_selection(host, |sel| sel.active_session_id = None).await?;
    shell::set_view(host, VIEW_HOME).await?;
    emit_selection_updated(host).await;
    Ok(updated)
}

async fn handle_select_session<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(session_id) = required_str(payload, "session_id") else {
        return Ok(invalid_action("session_id is required"));
    };
    let room_id = required_str(payload, "room_id");
    if let Some(ref rid) = room_id
        && let Some(rejected) = reject_unknown_room(host, rid).await
    {
        return Ok(rejected);
    }
    let updated = store::update_selection(host, |sel| {
        if let Some(ref rid) = room_id {
            sel.active_room_id = Some(rid.clone());
        }
        sel.active_session_id = Some(session_id.clone());
    })
    .await?;
    store::set_notice(host, "").await?;
    shell::set_view(host, VIEW_SESSION).await?;
    emit_selection_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: encode(&updated)?,
    })
}

async fn handle_set_depth_filter<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(depth) = required_str(payload, "depth") else {
        return Ok(invalid_action("depth is required"));
    };
    let updated = store::set_depth_filter(host, &depth).await?;
    emit_selection_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: encode(&updated)?,
    })
}

async fn handle_set_settings_tab<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(tab) = required_str(payload, "tab") else {
        return Ok(invalid_action("tab is required"));
    };
    store::set_settings_tab(host, &tab).await?;
    shell::set_view(host, VIEW_SETTINGS).await?;
    emit_selection_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: json!({ "tab": tab }),
    })
}

async fn handle_dismiss_notice<H: Host + ?Sized>(host: &H) -> Result<UiActionRes, HostError> {
    store::set_notice(host, "").await?;
    emit_selection_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: Value::Null,
    })
}

async fn render_ui<H: Host + ?Sized>(host: &H, req: RenderSlotReq) -> Result<Value, HostError> {
    match req.slot.as_str() {
        SLOT_LEFT_RAIL => encode(&rail::render(host).await?),
        SLOT_SETTINGS => encode(&settings::render(host).await?),
        SLOT_HOME_NOTICES => encode(&paused::render_notice(host).await?),
        _ => Err(HostError::new(
            "unknown_slot",
            "unsupported UI slot for dyna.ui",
        )),
    }
}

async fn list_room_ids<H: Host + ?Sized>(host: &H) -> Result<Vec<String>, HostError> {
    Ok(rooms::list_rooms(host)
        .await?
        .into_iter()
        .map(|room| room.id)
        .collect())
}

pub(crate) async fn resolve_selection<H: Host + ?Sized>(
    host: &H,
) -> Result<UiSelection, HostError> {
    let current = store::get_selection(host).await?;
    if current.active_room_id.is_some() {
        return Ok(current);
    }
    let rooms = rooms::list_rooms(host).await?;
    let Some(first) = rooms
        .into_iter()
        .find(|room| !room.paused)
        .map(|room| room.id)
    else {
        return Ok(current);
    };
    let updated = store::update_selection(host, |sel| {
        if sel.active_room_id.is_none() {
            sel.active_room_id = Some(first.clone());
        }
    })
    .await?;
    emit_selection_updated(host).await;
    Ok(updated)
}

async fn reject_unknown_room<H: Host + ?Sized>(host: &H, room_id: &str) -> Option<UiActionRes> {
    match list_room_ids(host).await {
        Ok(ids) => (!ids.iter().any(|id| id == room_id))
            .then(|| invalid_action(&format!("unknown room '{room_id}'"))),
        Err(err) => Some(invalid_action(&format!(
            "cannot verify room: {}: {}",
            err.code, err.message
        ))),
    }
}

pub(crate) fn required_str(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn invalid_action(message: &str) -> UiActionRes {
    UiActionRes {
        ok: false,
        message: Some(message.to_owned()),
        data: Value::Null,
    }
}

pub(crate) async fn emit_selection_updated<H: Host + ?Sized>(host: &H) {
    let selection = store::get_selection(host).await.unwrap_or_default();
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({
                "kind": "selection",
                "plugin_id": ID,
                "active_room_id": selection.active_room_id,
                "active_session_id": selection.active_session_id,
            }),
        )
        .await;
}
