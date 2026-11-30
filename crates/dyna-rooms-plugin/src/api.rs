use dyna_room::types::{Principal, Surface};
use nacho_contracts::tools::InvokeToolReq;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ID, SERVICE, TOPIC_APPROVAL_CHECK};
use crate::models::RoomsConfig;
use crate::ops::{
    self, CloseSessionReq, MoveSessionReq, PostInput, PostReq, StartSessionReq,
};
use crate::store;
use crate::tools::{self, ToolTarget};

pub(crate) struct RoomsState {
    pub write_lock: Mutex<()>,
    pub config: RoomsConfig,
}

impl RoomsState {
    pub(crate) fn new(config: RoomsConfig) -> Self {
        Self {
            write_lock: Mutex::new(()),
            config,
        }
    }
}

#[derive(Deserialize)]
struct RoomIdReq {
    room_id: String,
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
        "invoke_tool" => dispatch_tool(state, host, meta.caller, input).await,
        "report_hold" | "clear_hold" | "get_room" | "list_sessions" => {
            dispatch_satellite(state, host, meta.caller, meta.method, input).await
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
    ensure_owner_caller(caller)?;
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
        "owner_set_paused" => encode(&ops::set_paused(state, host, decode(input)?).await?),
        "read_feed" => encode(&ops::read_feed(host, decode(input)?).await?),
        "mint_bridge_token" => encode(&ops::mint_bridge_token(state, host, decode(input)?).await?),
        "revoke_bridge_token" => {
            ops::revoke_bridge_token(state, host, decode(input)?).await?;
            Ok(Value::Null)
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
    ensure_tool_caller(caller)?;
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

async fn dispatch_satellite<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    ensure_satellite_caller(caller)?;
    match method {
        "report_hold" => {
            let count = ops::report_hold(state, host, decode(input)?).await?;
            Ok(json!({ "holds": count }))
        }
        "clear_hold" => {
            let count = ops::clear_hold(state, host, decode(input)?).await?;
            Ok(json!({ "holds": count }))
        }
        "get_room" => {
            let req: RoomIdReq = decode(input)?;
            encode(&ops::get_room(host, &req.room_id).await?)
        }
        "list_sessions" => {
            let req: RoomIdReq = decode(input)?;
            encode(&ops::list_sessions(host, &req.room_id).await?)
        }
        _ => Err(HostError::new("unknown_method", format!("unknown method {method}"))),
    }
}

pub(crate) async fn check_approval<H: Host + ?Sized>(
    host: &H,
    action: &str,
    room_id: &str,
    actor: &Principal,
    details: Value,
) -> Result<(), HostError> {
    let payload = json!({
        "action": action,
        "room_id": room_id,
        "actor": actor,
        "details": details,
        "approved": false
    });
    let response = host
        .emit_intercept(TOPIC_APPROVAL_CHECK, payload)
        .await
        .ok()
        .flatten();
    if let Some(value) = response {
        if value.get("approved").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        if let Some(op_id) = value.get("pending_op_id").and_then(Value::as_str) {
            return Err(HostError::new(
                "approval_pending",
                format!("approval pending: {op_id}"),
            ));
        }
    }
    Err(HostError::new(
        "approval_required",
        format!("action '{action}' requires approval"),
    ))
}

fn ensure_owner_caller(caller: Option<&str>) -> Result<(), HostError> {
    match caller {
        None | Some("dyna.owner") | Some("dyna.ui") | Some(ID) => Ok(()),
        Some(other) => Err(HostError::new(
            "forbidden",
            format!("caller '{other}' is not authorized for owner entrypoint"),
        )),
    }
}

fn ensure_tool_caller(caller: Option<&str>) -> Result<(), HostError> {
    match caller {
        Some("nacho.tools-core") | Some("nacho.durable-loop") => Ok(()),
        Some(other) => Err(HostError::new(
            "forbidden",
            format!("caller '{other}' is not authorized for invoke_tool"),
        )),
        None => Err(HostError::new(
            "forbidden",
            "invoke_tool requires a trusted kernel tool caller",
        )),
    }
}

fn ensure_satellite_caller(caller: Option<&str>) -> Result<(), HostError> {
    match caller {
        None => Ok(()),
        Some(id) if id.starts_with("dyna.") => Ok(()),
        Some(other) => Err(HostError::new(
            "forbidden",
            format!("caller '{other}' is not authorized for satellite entrypoint"),
        )),
    }
}
