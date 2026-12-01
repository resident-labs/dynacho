use std::collections::HashMap;
use std::sync::Mutex;

use dyna_room::types::{Principal, SessionState, Surface};
use nacho_contracts::agent::PreModelPayload;
use nacho_contracts::tools::InvokeToolReq;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::commands;
use crate::forward::{self, ForwardRef};
use crate::host::{Gate, Host, HostError, decode, encode};
use crate::link::LinkEnvelope;
use crate::manifest::{ID, OPS_SERVICE, SERVICE};
use crate::models::RoomsConfig;
use crate::ops::{
    self, CloseSessionReq, ExecuteApprovedReq, MoveSessionReq, PostInput, PostReq, ReadFeedReq,
    StartSessionReq,
};
use crate::pre_model;
use crate::profile;
use crate::room_settings;
use crate::store;
use crate::tools::{self, ToolTarget};
use crate::ui;

pub(crate) struct RoomsState {
    pub config: RoomsConfig,
    gates: Mutex<HashMap<String, Gate>>,
    escape: Mutex<Option<bool>>,
}

impl RoomsState {
    pub(crate) fn new(config: RoomsConfig) -> Self {
        Self {
            config,
            gates: Mutex::new(HashMap::new()),
            escape: Mutex::new(None),
        }
    }

    pub(crate) fn escape_bound(&self, wanted: bool) -> bool {
        let mut bound = self.escape.lock().unwrap_or_else(|err| err.into_inner());
        bound.replace(wanted) != Some(wanted)
    }

    pub(crate) fn gate(&self, key: &str) -> Gate {
        let mut gates = self.gates.lock().unwrap_or_else(|err| err.into_inner());
        gates.entry(key.to_owned()).or_default().clone()
    }

    pub(crate) fn drop_gate(&self, key: &str) {
        self.gates
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(key);
    }
}

#[derive(Deserialize)]
struct RoomIdReq {
    room_id: String,
}

#[derive(Deserialize)]
struct SessionIdReq {
    session_id: String,
}

#[derive(Serialize)]
struct SessionRoomRes {
    room_id: Option<String>,
}

pub(crate) struct CallMeta<'a> {
    pub service: &'a str,
    pub method: &'a str,
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    state: &RoomsState,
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
        "create_room"
        | "owner_post"
        | "owner_start_session"
        | "owner_close_session"
        | "owner_move_session"
        | "owner_dm"
        | "owner_set_paused"
        | "update_room"
        | "read_feed"
        | "mint_bridge_token"
        | "revoke_bridge_token" => dispatch_owner(state, host, meta.method, input).await,
        "start_session" | "close_session" | "steer_session" | "set_session_paused" => {
            dispatch_session_lifecycle(state, host, meta.method, input).await
        }
        "invoke_tool" => dispatch_tool(state, host, input).await,
        "link_tool" | "link_pre_model" | "link_tool_defs" => {
            dispatch_link(state, host, meta.method, input).await
        }
        "post_notice" => dispatch_notice(state, host, input).await,
        "execute_approved" => dispatch_execute_approved(state, host, input).await,
        "get_room" | "list_rooms" | "list_sessions" | "get_session_room" | "get_session" => {
            dispatch_satellite(host, meta.method, input).await
        }
        "customize_box" => encode(&ops::customize_box(host, decode(input)?).await?),
        "run_command" => encode(&commands::run_command(state, host, decode(input)?).await?),
        "ui_action" => encode(&ui::handle_action(state, host, decode(input)?).await),
        "render_ui" => encode(&ui::render_ui(state, host, decode(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {}.{}", meta.service, meta.method),
        )),
    }
}

#[derive(Deserialize)]
pub(crate) struct OwnerPostReq {
    pub(crate) room_id: String,
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) mentions: Vec<String>,
    #[serde(default)]
    pub(crate) reply_to: String,
    #[serde(default)]
    pub(crate) forward: Option<ForwardRef>,
}

pub(crate) async fn owner_post<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    surface: Surface,
    req: OwnerPostReq,
) -> Result<ops::PostRes, HostError> {
    let text = match req.forward.as_ref() {
        Some(post) => forward::quote(host, &req.room_id, post, &req.text).await?,
        None => req.text,
    };
    let post_input = PostInput {
        room_id: req.room_id,
        from: Principal::Owner,
        surface,
        req: PostReq {
            text,
            mentions: req.mentions,
            reply_to: req.reply_to,
            end_turn: false,
        },
    };
    ops::post_message(state, host, post_input).await
}

#[derive(Deserialize)]
pub(crate) struct OwnerDmReq {
    pub(crate) room_id: String,
    pub(crate) session_id: String,
    pub(crate) text: String,
}

pub(crate) async fn owner_dm<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: OwnerDmReq,
) -> Result<ops::PostRes, HostError> {
    if req.text.trim().is_empty() {
        return Err(HostError::new("invalid_input", "a message needs text"));
    }
    let room_tree = ops::load_tree(host, &req.room_id).await?;
    let target = room_tree
        .sessions
        .get(&req.session_id)
        .filter(|s| s.state != SessionState::Closed)
        .ok_or_else(|| HostError::new("no_session", "no open session with that id in this room"))?;
    let post = OwnerPostReq {
        room_id: req.room_id,
        text: req.text,
        mentions: vec![target.name.clone()],
        reply_to: String::new(),
        forward: None,
    };
    owner_post(state, host, Surface::Dm, post).await
}

async fn dispatch_owner<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "create_room" => {
            let req: ops::CreateRoomReq = decode(input)?;
            if req.name.trim().is_empty() || req.root_profile.trim().is_empty() {
                return Err(HostError::new(
                    "invalid_args",
                    "room name and root profile are required",
                ));
            }
            profile::require_known(host, &req.root_profile).await?;
            encode(&ops::create_room(state, host, req).await?)
        }
        "owner_post" => encode(&owner_post(state, host, Surface::Feed, decode(input)?).await?),
        "owner_start_session" => {
            let req: StartSessionReq = decode(input)?;
            encode(&ops::start_session(state, host, Principal::Owner, req).await?)
        }
        "owner_close_session" => {
            let req: CloseSessionReq = decode(input)?;
            encode(&ops::close_session(state, host, Principal::Owner, req).await?)
        }
        "owner_move_session" => {
            let req: MoveSessionReq = decode(input)?;
            encode(&ops::move_session(state, host, Principal::Owner, req).await?)
        }
        "owner_set_paused" => {
            encode(&room_settings::set_paused(state, host, decode(input)?).await?)
        }
        "update_room" => encode(&room_settings::update_room(state, host, decode(input)?).await?),
        "owner_dm" => encode(&owner_dm(state, host, decode(input)?).await?),
        "read_feed" => {
            let req: ReadFeedReq = decode(input)?;
            encode(&store::read_feed(host, &req.room_id, req.after_seq, req.limit).await?)
        }
        "mint_bridge_token" => encode(&ops::mint_bridge_token(state, host, decode(input)?).await?),
        "revoke_bridge_token" => {
            encode(&ops::revoke_bridge_token(state, host, decode(input)?).await?)
        }
        _ => Err(HostError::new("unknown_method", format!("unknown method {method}"))),
    }
}

async fn dispatch_tool<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let req: InvokeToolReq = decode(input)?;
    let room_id = store::get_session_room(host, &req.session_id)
        .await?
        .ok_or_else(|| {
            HostError::new(
                "session_not_found",
                format!("session '{}' is not registered in any room", req.session_id),
            )
        })?;
    let target = ToolTarget {
        room_id: &room_id,
        session_id: &req.session_id,
        tool_name: &req.tool_name,
    };
    encode(&tools::invoke_tool_for_session(state, host, target, req.arguments).await?)
}

#[derive(Deserialize)]
struct LinkToolPayload {
    tool_name: String,
    #[serde(default)]
    arguments: Value,
}

async fn dispatch_session_lifecycle<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "start_session" => {
            let req: StartSessionReq = decode(input)?;
            encode(&ops::start_session(state, host, Principal::Owner, req).await?)
        }
        "close_session" => {
            let req: CloseSessionReq = decode(input)?;
            encode(&ops::close_session(state, host, Principal::Owner, req).await?)
        }
        "steer_session" => encode(&ops::steer_session(state, host, decode(input)?).await?),
        "set_session_paused" => {
            encode(&ops::set_session_paused(state, host, decode(input)?).await?)
        }
        _ => Err(HostError::new("unknown_method", format!("unknown method {method}"))),
    }
}

async fn dispatch_link<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let env: LinkEnvelope = decode(input)?;
    verify_open_session(host, &env.room_id, &env.session_id).await?;
    match method {
        "link_tool" => {
            let req: LinkToolPayload = decode(env.payload)?;
            let target = ToolTarget {
                room_id: &env.room_id,
                session_id: &env.session_id,
                tool_name: &req.tool_name,
            };
            encode(&tools::invoke_tool_for_session(state, host, target, req.arguments).await?)
        }
        "link_pre_model" => {
            let mut payload: PreModelPayload = decode(env.payload)?;
            payload.session_id = env.session_id;
            encode(&pre_model::on_pre_model_bridge(state, host, payload).await?)
        }
        "link_tool_defs" => encode(&tools::tool_defs()),
        _ => Err(HostError::new("unknown_method", format!("unknown method {method}"))),
    }
}

async fn verify_open_session<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    let Some(room_tree) = store::get_tree(host, room_id).await? else {
        return Err(HostError::new("unauthorized", "room not found"));
    };
    let Some(sess) = room_tree.sessions.get(session_id) else {
        return Err(HostError::new("unauthorized", "session not found"));
    };
    if sess.state == SessionState::Closed {
        return Err(HostError::new("unauthorized", "session is closed"));
    }
    Ok(())
}

async fn dispatch_notice<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    encode(&ops::post_notice(state, host, decode(input)?).await?)
}

async fn dispatch_execute_approved<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let req: ExecuteApprovedReq = decode(input)?;
    if req.kind == profile::SET_PROFILE_KIND {
        return profile::execute_approved(state, host, req).await;
    }
    ops::execute_approved(state, host, req).await
}

async fn dispatch_satellite<H: Host + ?Sized>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "get_room" => {
            let req: RoomIdReq = decode(input)?;
            encode(&ops::get_room(host, &req.room_id).await?)
        }
        "list_rooms" => encode(&ops::list_rooms(host).await?),
        "list_sessions" => {
            let req: RoomIdReq = decode(input)?;
            encode(&ops::list_sessions(host, &req.room_id).await?)
        }
        "get_session_room" => {
            let req: SessionIdReq = decode(input)?;
            let room_id = store::get_session_room(host, &req.session_id).await?;
            encode(&SessionRoomRes { room_id })
        }
        "get_session" => {
            let req: SessionIdReq = decode(input)?;
            encode(&profile::get_session(host, &req.session_id).await?)
        }
        _ => Err(HostError::new("unknown_method", format!("unknown method {method}"))),
    }
}

pub(crate) async fn run_approved<H, R, T>(
    host: &H,
    action: &str,
    room_id: &str,
    actor: &Principal,
    req: &R,
) -> Result<T, HostError>
where
    H: Host + ?Sized,
    R: serde::Serialize,
    T: serde::de::DeserializeOwned,
{
    decode(check_approval(host, action, room_id, actor, encode(req)?).await?)
}

pub(crate) async fn check_approval<H: Host + ?Sized>(
    host: &H,
    action: &str,
    room_id: &str,
    actor: &Principal,
    args: Value,
) -> Result<Value, HostError> {
    let payload = json!({
        "plugin_id": ID,
        "kind": action,
        "room_id": room_id,
        "actor": actor,
        "args": args,
        "summary": format!("{action} in {room_id}"),
        "class": "delegated",
        "execute_service": SERVICE
    });
    let Ok(value) = host.call(OPS_SERVICE, "op_submit", payload).await else {
        return Err(HostError::new(
            "approval_required",
            format!("action '{action}' requires approval"),
        ));
    };
    let op = value.get("operation");
    let state = op.and_then(|o| o.get("state")).and_then(Value::as_str);
    match state {
        Some("done") => Ok(op
            .and_then(|o| o.get("result"))
            .and_then(|r| r.get("output"))
            .cloned()
            .unwrap_or(Value::Null)),
        Some("pending") => {
            let op_id = op
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            Err(HostError::new(
                "approval_pending",
                format!("approval pending: {op_id}"),
            ))
        }
        Some("failed") => Err(HostError::new(
            "approval_failed",
            op.and_then(|o| o.get("result"))
                .and_then(|r| r.get("summary"))
                .and_then(Value::as_str)
                .unwrap_or("the approved action failed")
                .to_owned(),
        )),
        _ => Err(HostError::new(
            "approval_required",
            format!("action '{action}' requires approval"),
        )),
    }
}
