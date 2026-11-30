use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use dyna_caller::CallerPolicy;
use dyna_room::types::{Principal, SessionState, Surface};
use nacho_contracts::agent::PreModelPayload;
use nacho_contracts::tools::InvokeToolReq;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Gate, Host, HostError, decode, encode};
use crate::link::{self, LinkEnvelope};
use crate::manifest::{ID, OPS_SERVICE, SERVICE};
use crate::models::RoomsConfig;
use crate::ops::{
    self, CloseSessionReq, MoveSessionReq, PostInput, PostReq, StartSessionReq,
};
use crate::pre_model;
use crate::store;
use crate::tools::{self, ToolTarget};
use crate::ui;

pub(crate) struct RoomsState {
    pub config: RoomsConfig,
    gates: Mutex<HashMap<String, Arc<Gate>>>,
}

impl RoomsState {
    pub(crate) fn new(config: RoomsConfig) -> Self {
        Self {
            config,
            gates: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn gate(&self, key: &str) -> Arc<Gate> {
        let mut gates = self.gates.lock().unwrap_or_else(|err| err.into_inner());
        Arc::clone(gates.entry(key.to_owned()).or_default())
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

#[derive(Deserialize)]
struct OwnerPostReq {
    room_id: String,
    text: String,
    #[serde(default)]
    mentions: Vec<String>,
    #[serde(default)]
    reply_to: String,
}

pub(crate) struct CallMeta<'a> {
    pub caller: Option<&'a str>,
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
        | "owner_set_paused"
        | "read_feed"
        | "mint_bridge_token"
        | "revoke_bridge_token" => dispatch_owner(state, host, meta.caller, meta.method, input).await,
        "start_session" | "close_session" | "steer_session" | "set_session_paused" => {
            dispatch_session_lifecycle(state, host, meta.caller, meta.method, input).await
        }
        "invoke_tool" => dispatch_tool(state, host, meta.caller, input).await,
        "link_tool" | "link_pre_model" => {
            dispatch_link(state, host, meta.caller, meta.method, input).await
        }
        "post_notice" => dispatch_notice(state, host, meta.caller, input).await,
        "execute_approved" => dispatch_execute_approved(state, host, meta.caller, input).await,
        "get_room" | "list_rooms" | "list_sessions" | "get_session_room" => {
            dispatch_satellite(host, meta.caller, meta.method, input).await
        }
        "customize_box" => {
            check_caller(meta.caller, "customize_box")?;
            encode(&ops::customize_box(host, decode(input)?).await?)
        }
        "ui_action" => {
            check_caller(meta.caller, "ui_action")?;
            encode(&ui::handle_action(state, host, decode(input)?).await)
        }
        "render_ui" => {
            check_caller(meta.caller, "render_ui")?;
            encode(&ui::render_ui(host, decode(input)?).await?)
        }
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {}.{}", meta.service, meta.method),
        )),
    }
}

async fn dispatch_owner<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    check_caller(caller, method)?;
    match method {
        "create_room" => encode(&ops::create_room(state, host, decode(input)?).await?),
        "owner_post" => {
            let req: OwnerPostReq = decode(input)?;
            let post_input = PostInput {
                room_id: req.room_id,
                from: Principal::Owner,
                surface: Surface::Feed,
                req: PostReq {
                    text: req.text,
                    mentions: req.mentions,
                    reply_to: req.reply_to,
                    end_turn: false,
                },
            };
            encode(&ops::post_message(state, host, post_input).await?)
        }
        "owner_start_session" => {
            let req: StartSessionReq = decode(input)?;
            encode(&ops::start_session(state, host, Principal::Owner, caller, req).await?)
        }
        "owner_close_session" => {
            let req: CloseSessionReq = decode(input)?;
            encode(&ops::close_session(state, host, Principal::Owner, req).await?)
        }
        "owner_move_session" => {
            let req: MoveSessionReq = decode(input)?;
            encode(&ops::move_session(state, host, Principal::Owner, req).await?)
        }
        "owner_set_paused" => encode(&ops::set_paused(state, host, decode(input)?).await?),
        "read_feed" => encode(&ops::read_feed(host, decode(input)?).await?),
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
    caller: Option<&str>,
    input: Value,
) -> Result<Value, HostError> {
    check_caller(caller, "invoke_tool")?;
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

const OWNER_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", ID];
const SESSION_LIFECYCLE_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", "dyna.workflows", ID];
const SATELLITE_CALLERS: &[&str] = &[
    "dyna.checkins",
    "dyna.context",
    "dyna.goals",
    "dyna.github",
    "dyna.ops",
    "dyna.owner",
    "dyna.subscriptions",
    "dyna.ui",
    "dyna.workflows",
    ID,
];

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow("link_tool", &[link::PLUGIN_ID])
        .allow("link_pre_model", &[link::PLUGIN_ID])
        .allow(
            "post_notice",
            &[
                "dyna.checkins",
                "dyna.github",
                "dyna.ops",
                "dyna.subscriptions",
                "dyna.workflows",
            ],
        )
        .allow("execute_approved", &["dyna.ops"])
        .allow("customize_box", &["dyna.runtime-podman", ID])
        .allow("render_ui", &["nacho.ui.shell", ID])
        .allow("ui_action", &["nacho.ui-registry"])
        .allow("invoke_tool", &["nacho.tools.core", "nacho.durable-loop"])
        .allow_methods(
            &["get_room", "list_rooms", "list_sessions", "get_session_room"],
            SATELLITE_CALLERS,
        )
        .allow_methods(
            &[
                "start_session",
                "close_session",
                "steer_session",
                "set_session_paused",
            ],
            SESSION_LIFECYCLE_CALLERS,
        )
        .allow_methods(
            &[
                "create_room",
                "owner_post",
                "owner_start_session",
                "owner_close_session",
                "owner_move_session",
                "owner_set_paused",
                "read_feed",
                "mint_bridge_token",
                "revoke_bridge_token",
            ],
            OWNER_CALLERS,
        )
}

async fn dispatch_session_lifecycle<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    check_caller(caller, method)?;
    match method {
        "start_session" => {
            let req: StartSessionReq = decode(input)?;
            encode(&ops::start_session(state, host, Principal::Owner, caller, req).await?)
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

fn check_caller(caller: Option<&str>, method: &str) -> Result<(), HostError> {
    caller_policy()
        .check(caller, method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))
}

async fn dispatch_link<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    check_caller(caller, method)?;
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
        _ => Err(HostError::new("unknown_method", format!("unknown method {method}"))),
    }
}

async fn verify_open_session<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    let Some(tree_v) = store::get_tree(host, room_id).await? else {
        return Err(HostError::new("unauthorized", "room not found"));
    };
    let Some(sess) = tree_v.value.sessions.get(session_id) else {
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
    caller: Option<&str>,
    input: Value,
) -> Result<Value, HostError> {
    check_caller(caller, "post_notice")?;
    encode(&ops::post_notice(state, host, decode(input)?).await?)
}

async fn dispatch_execute_approved<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Option<&str>,
    input: Value,
) -> Result<Value, HostError> {
    check_caller(caller, "execute_approved")?;
    ops::execute_approved(state, host, decode(input)?).await
}

async fn dispatch_satellite<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    check_caller(caller, method)?;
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
        _ => Err(HostError::new("unknown_method", format!("unknown method {method}"))),
    }
}

pub(crate) async fn check_approval<H: Host + ?Sized>(
    host: &H,
    action: &str,
    room_id: &str,
    actor: &Principal,
    args: Value,
) -> Result<(), HostError> {
    let payload = json!({
        "kind": action,
        "room_id": room_id,
        "actor": actor,
        "args": args,
        "summary": format!("{action} in {room_id}"),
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
        Some("done") => Ok(()),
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
        _ => Err(HostError::new(
            "approval_required",
            format!("action '{action}' requires approval"),
        )),
    }
}
