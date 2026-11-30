use dyna_caller::CallerPolicy;
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::models::UiSelection;
use crate::manifest::{ID, OPS_SERVICE, ROOMS_SERVICE, SERVICE, SIDEBAR_SERVICE};
use crate::store;

#[derive(Clone, Copy)]
pub(crate) struct CallMeta<'a> {
    pub caller: Option<&'a str>,
    pub service: &'a str,
    pub method: &'a str,
}

const SELECTION_READERS: &[&str] = &[
    "dyna.rooms",
    "dyna.ops",
    "dyna.goals",
    "dyna.responsibilities",
    "dyna.subscriptions",
    "dyna.owner",
    ID,
];

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow("ui_action", &["nacho.ui-registry"])
        .allow("get_selection", SELECTION_READERS)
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
    caller_policy()
        .check(meta.caller, meta.method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))?;
    match meta.method {
        "get_selection" => encode(&resolve_selection(host).await?),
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
        "ui.select_session" => handle_select_session(host, &req.payload).await,
        "ui.set_depth_filter" => handle_set_depth_filter(host, &req.payload).await,
        action_id => match route_for_action(action_id) {
            Some((service, method)) => {
                forward_action(host, action_id, service, method, req.payload).await
            }
            None => Ok(UiActionRes {
                ok: false,
                message: Some(format!("unknown action '{action_id}'")),
                data: Value::Null,
            }),
        },
    }
}

fn route_for_action(action_id: &str) -> Option<(&'static str, &'static str)> {
    match action_id {
        "rooms.set_paused" => Some((ROOMS_SERVICE, "owner_set_paused")),
        "rooms.create_room" => Some((ROOMS_SERVICE, "create_room")),
        "rooms.owner_post" => Some((ROOMS_SERVICE, "owner_post")),
        "rooms.session_start" => Some((ROOMS_SERVICE, "owner_start_session")),
        "rooms.session_close" => Some((ROOMS_SERVICE, "owner_close_session")),
        "rooms.session_move" => Some((ROOMS_SERVICE, "owner_move_session")),
        "ops.decide" => Some((OPS_SERVICE, "op_decide")),
        "ops.withdraw" => Some((OPS_SERVICE, "op_withdraw")),
        "ops.question_answer" => Some((OPS_SERVICE, "question_answer")),
        _ => None,
    }
}

async fn forward_action<H: Host + ?Sized>(
    host: &H,
    action_id: &str,
    service: &str,
    method: &str,
    payload: Value,
) -> Result<UiActionRes, HostError> {
    let forwarded = match action_id {
        "ops.question_answer" => normalize_question_answer_payload(payload),
        "ops.decide" | "ops.withdraw" => strip_actor_session(payload),
        _ => payload,
    };
    match host.call(service, method, forwarded).await {
        Ok(data) => Ok(UiActionRes {
            ok: true,
            message: None,
            data,
        }),
        Err(err) => Ok(UiActionRes {
            ok: false,
            message: Some(format!("{}: {}", err.code, err.message)),
            data: Value::Null,
        }),
    }
}

fn strip_actor_session(mut payload: Value) -> Value {
    if let Value::Object(map) = &mut payload {
        map.remove("actor_session");
    }
    payload
}

fn normalize_question_answer_payload(payload: Value) -> Value {
    let Value::Object(mut map) = payload else {
        return payload;
    };
    let fields = map.remove("fields");
    let answer_field = map.remove("answer_field");
    if answer_field_text(&map).is_none()
        && let Some(text) = field_text(&map, fields.as_ref(), answer_field.as_ref())
    {
        map.insert("text".to_owned(), Value::String(text));
    }
    Value::Object(map)
}

fn answer_field_text(map: &serde_json::Map<String, Value>) -> Option<&str> {
    map.get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

fn field_text(
    map: &serde_json::Map<String, Value>,
    fields: Option<&Value>,
    answer_field: Option<&Value>,
) -> Option<String> {
    let name = answer_field
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            map.get("id")
                .and_then(Value::as_str)
                .map(|id| format!("dyna_q_answer_{id}"))
        })?;
    fields?.get(name)?.as_str().map(str::to_owned)
}

async fn handle_select_room<H: Host + ?Sized>(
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
    emit_selection_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: encode(&updated)?,
    })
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
    open_in_conversation(host, &session_id).await;
    emit_selection_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: encode(&updated)?,
    })
}

async fn open_in_conversation<H: Host + ?Sized>(host: &H, session_id: &str) {
    let open = UiActionReq {
        surface_id: ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SIDEBAR_SERVICE.to_owned(),
        action_id: "select_session".to_owned(),
        payload: json!({ "session_id": session_id }),
    };
    if let Ok(input) = encode(&open) {
        let _ = host.call(SIDEBAR_SERVICE, "ui_action", input).await;
    }
}

async fn handle_set_depth_filter<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(depth) = required_str(payload, "depth") else {
        return Ok(invalid_action("depth is required"));
    };
    let updated = store::update_selection(host, |sel| {
        sel.feed_depth_filter = depth.clone();
    })
    .await?;
    emit_selection_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: encode(&updated)?,
    })
}

async fn list_room_ids<H: Host + ?Sized>(host: &H) -> Result<Vec<String>, HostError> {
    let listed = host.call(ROOMS_SERVICE, "list_rooms", Value::Null).await?;
    Ok(listed
        .get("rooms")
        .and_then(Value::as_array)
        .map(|rooms| {
            rooms
                .iter()
                .filter_map(|r| r["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default())
}

async fn resolve_selection<H: Host + ?Sized>(host: &H) -> Result<UiSelection, HostError> {
    let current = store::get_selection(host).await?.value;
    if current.active_room_id.is_some() {
        return Ok(current);
    }
    let Some(first) = list_room_ids(host).await?.into_iter().next() else {
        return Ok(current);
    };
    store::update_selection(host, |sel| {
        if sel.active_room_id.is_none() {
            sel.active_room_id = Some(first.clone());
        }
    })
    .await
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

fn required_str(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn invalid_action(message: &str) -> UiActionRes {
    UiActionRes {
        ok: false,
        message: Some(message.to_owned()),
        data: Value::Null,
    }
}

async fn emit_selection_updated<H: Host + ?Sized>(host: &H) {
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "selection", "plugin_id": ID }),
        )
        .await;
}
