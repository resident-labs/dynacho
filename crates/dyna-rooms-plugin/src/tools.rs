use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolRes, RegisterToolReq};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::ops::{
    self, CloseSessionReq, MoveSessionReq, PostInput, PostReq, StartSessionReq,
};
use dyna_room::types::{Principal, Surface};

pub(crate) struct ToolTarget<'a> {
    pub room_id: &'a str,
    pub session_id: &'a str,
    pub tool_name: &'a str,
}

pub(crate) fn tool_defs() -> Vec<ToolDef> {
    vec![post_tool_def(), session_tool_def()]
}

fn post_tool_def() -> ToolDef {
    ToolDef {
        name: "post".to_owned(),
        description: "Post a message to the room feed or mention sessions (@name, @parent, @children, @siblings, @root).".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "text": { "type": "string" },
                "mentions": { "type": "array", "items": { "type": "string" } },
                "reply_to": { "type": "string" },
                "end_turn": { "type": "boolean" }
            },
            "required": ["text"]
        }),
    }
}

fn session_tool_def() -> ToolDef {
    ToolDef {
        name: "session".to_owned(),
        description: "Manage sessions in the room tree: start, close, move, or list.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["start", "close", "move", "list"] },
                "name": { "type": "string" },
                "parent": { "type": "string" },
                "session": { "type": "string" },
                "new_parent": { "type": "string" },
                "goal": { "type": "string" },
                "done_when": { "type": "string" },
                "brief": { "type": "string" },
                "profile": { "type": "string" },
                "host": { "type": "string" }
            },
            "required": ["action"]
        }),
    }
}

pub(crate) async fn register_tools<H: Host + ?Sized>(host: &H) {
    for def in tool_defs() {
        let req = RegisterToolReq {
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            def,
        };
        let _ = call_void(host, services::TOOLS, "register_tool", &req).await;
    }
}

pub(crate) async fn unregister_tools<H: Host + ?Sized>(host: &H) {
    let _ = host
        .call(
            services::TOOLS,
            "unregister_plugin",
            json!({ "plugin_id": ID }),
        )
        .await;
}

#[derive(Deserialize)]
struct SessionToolArgs {
    action: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    new_parent: Option<String>,
    #[serde(default)]
    goal: Option<String>,
    #[serde(default)]
    done_when: Option<String>,
    #[serde(default)]
    brief: Option<String>,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    require_approval: bool,
}

pub(crate) async fn invoke_tool_for_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    target: ToolTarget<'_>,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let caller = Principal::session(target.session_id);
    match target.tool_name {
        "post" => {
            let req: PostReq = decode(arguments)?;
            let input = PostInput {
                room_id: target.room_id.to_owned(),
                from: caller,
                surface: Surface::Feed,
                req,
            };
            match ops::post_message(state, host, input).await {
                Ok(res) => Ok(ok_tool("post sent", serde_json::to_string(&res).unwrap_or_default())),
                Err(err) => Ok(err_tool(&err.code, &err.message)),
            }
        }
        "session" => run_session_tool(state, host, target.room_id, caller, decode(arguments)?).await,
        other => Err(HostError::new(
            "unknown_tool",
            format!("unsupported tool '{other}'"),
        )),
    }
}

async fn run_session_tool<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    caller: Principal,
    args: SessionToolArgs,
) -> Result<InvokeToolRes, HostError> {
    let action = args.action.clone();
    let outcome = dispatch_session_action(state, host, room_id, caller, args).await;
    match outcome {
        Ok(value) => Ok(ok_tool(&format!("session.{action} ok"), value.to_string())),
        Err(err) => Ok(err_tool(&err.code, &err.message)),
    }
}

async fn dispatch_session_action<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    caller: Principal,
    args: SessionToolArgs,
) -> Result<Value, HostError> {
    match args.action.as_str() {
        "start" => {
            let name = args
                .name
                .ok_or_else(|| HostError::new("invalid_args", "session.start requires name"))?;
            let req = StartSessionReq {
                room_id: room_id.to_owned(),
                name,
                parent: args.parent,
                host: args.host.unwrap_or_default(),
                profile: args.profile.unwrap_or_default(),
                goal: args.goal.unwrap_or_default(),
                done_when: args.done_when.unwrap_or_default(),
                brief: args.brief.unwrap_or_default(),
                is_workflow: false,
                require_approval: args.require_approval,
            };
            encode(&ops::start_session(state, host, caller, req).await?)
        }
        "close" => {
            let session_id = args
                .session
                .ok_or_else(|| HostError::new("invalid_args", "session.close requires session"))?;
            let req = CloseSessionReq {
                room_id: room_id.to_owned(),
                session_id,
                require_approval: args.require_approval,
            };
            encode(&ops::close_session(state, host, caller, req).await?)
        }
        "move" => {
            let session_id = args
                .session
                .ok_or_else(|| HostError::new("invalid_args", "session.move requires session"))?;
            let new_parent = args.new_parent.ok_or_else(|| {
                HostError::new("invalid_args", "session.move requires new_parent")
            })?;
            let req = MoveSessionReq {
                room_id: room_id.to_owned(),
                session_id,
                new_parent,
                require_approval: args.require_approval,
            };
            encode(&ops::move_session(state, host, caller, req).await?)
        }
        "list" => encode(&ops::list_sessions(host, room_id).await?),
        other => Err(HostError::new(
            "invalid_args",
            format!("unsupported session action '{other}'"),
        )),
    }
}

fn ok_tool(summary: &str, output: String) -> InvokeToolRes {
    InvokeToolRes {
        ok: true,
        summary: summary.to_owned(),
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}

fn err_tool(code: &str, message: &str) -> InvokeToolRes {
    InvokeToolRes {
        ok: false,
        summary: format!("error [{code}]"),
        output: message.to_owned(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}
