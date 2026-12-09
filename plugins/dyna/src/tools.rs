use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolRes, RegisterToolReq};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::forward;
use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::models::SessionBehavior;
use crate::ops::{self, CloseSessionReq, MoveSessionReq, PostInput, PostReq, StartSessionReq};
use crate::profile::{self, SetProfileReq};
use dyna_room::types::{Principal, Surface};

pub(crate) struct ToolTarget<'a> {
    pub room_id: &'a str,
    pub session_id: &'a str,
    pub tool_name: &'a str,
}

pub(crate) fn tool_defs() -> Vec<ToolDef> {
    dyna_room::tools::tool_specs()
        .into_iter()
        .map(|spec| ToolDef {
            name: spec.name.to_owned(),
            description: spec.description.to_owned(),
            parameters: spec.parameters,
        })
        .collect()
}

pub(crate) async fn register_tools<H: Host + ?Sized>(host: &H, github_tool_defs: &[ToolDef]) {
    let mut defs = tool_defs();
    defs.extend(crate::github_tools::filter_tool_defs(github_tool_defs));
    for def in defs {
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
pub(crate) struct SessionToolArgs {
    pub action: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub new_parent: Option<String>,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub done_when: Option<String>,
    #[serde(default)]
    pub brief: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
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
            run_post_tool(
                state,
                host,
                target.room_id,
                target.session_id,
                decode(arguments)?,
            )
            .await
        }
        "session" => {
            run_session_tool(state, host, target.room_id, caller, decode(arguments)?).await
        }
        dyna_room::tools::HISTORY_TOOL => {
            crate::history::read(host, (target.room_id, target.session_id), arguments).await
        }
        dyna_room::tools::PUSH_TOOL => {
            run_push_tool(
                state,
                host,
                target.room_id,
                target.session_id,
                decode(arguments)?,
            )
            .await
        }
        dyna_room::tools::CHECKOUT_TOOL => {
            run_checkout_tool(
                state,
                host,
                (target.room_id, target.session_id),
                decode(arguments)?,
            )
            .await
        }
        other if crate::github_tools::is_github_tool(other) => Ok(
            crate::github_tools::invoke_tool(host, target.room_id, target.session_id, other, arguments)
                .await,
        ),
        other => Err(HostError::new(
            "unknown_tool",
            format!("unsupported tool '{other}'"),
        )),
    }
}

async fn run_checkout_tool<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str),
    req: crate::hydrate::CheckoutToolReq,
) -> Result<InvokeToolRes, HostError> {
    match crate::hydrate::checkout_tool(state, host, ids, req).await {
        Ok(res) => Ok(ok_tool("checkout completed", res.to_string())),
        Err(err) => Ok(err_tool(&err.code, &err.message)),
    }
}

async fn run_push_tool<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    req: crate::push::PushToolReq,
) -> Result<InvokeToolRes, HostError> {
    match crate::push::push_tool(state, host, room_id, session_id, req).await {
        Ok(res) => {
            let summary = match res.get("status").and_then(Value::as_str) {
                Some("nothing_to_push") => "nothing to push",
                _ => "push completed",
            };
            Ok(ok_tool(summary, res.to_string()))
        }
        Err(err) => Ok(err_tool(&err.code, &err.message)),
    }
}

async fn run_post_tool<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    mut req: PostReq,
) -> Result<InvokeToolRes, HostError> {
    let forward_id = req
        .forward
        .take()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty());
    if !req.paths.is_empty()
        && let Err(err) = crate::attachments::validate_paths(&req.paths)
    {
        return Ok(err_tool(&err.code, &err.message));
    }
    if let Some(event_id) = forward_id {
        match forward::quote_for_session(host, room_id, session_id, &event_id, &req.text).await {
            Ok(quoted) => req.text = quoted,
            Err(err) => return Ok(err_tool(&err.code, &err.message)),
        }
    } else if req.text.trim().is_empty() && req.attachments.is_empty() && req.paths.is_empty() {
        return Ok(err_tool(
            "invalid_argument",
            "post text, paths, or a forward is required",
        ));
    }
    let input = PostInput {
        room_id: room_id.to_owned(),
        from: Principal::session(session_id),
        surface: Surface::Feed,
        req,
    };
    match ops::post_message(state, host, input).await {
        Ok(res) => Ok(ok_tool("post sent", serde_json::to_string(&res).unwrap_or_default())),
        Err(err) => Ok(err_tool(&err.code, &err.message)),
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
            encode(&ops::start_session(state, host, caller, start_req(room_id, args)?).await?)
        }
        "set_profile" => {
            let session_id = args.session.ok_or_else(|| {
                HostError::new("invalid_args", "session.set_profile requires session")
            })?;
            let name = args.profile.ok_or_else(|| {
                HostError::new("invalid_args", "session.set_profile requires profile")
            })?;
            let req = SetProfileReq {
                room_id: room_id.to_owned(),
                session_id,
                profile: name,
            };
            encode(&profile::set_profile(state, host, caller, req).await?)
        }
        "close" => {
            let session_id = args
                .session
                .ok_or_else(|| HostError::new("invalid_args", "session.close requires session"))?;
            let req = CloseSessionReq {
                room_id: room_id.to_owned(),
                session_id,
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

pub(crate) fn start_req(room_id: &str, args: SessionToolArgs) -> Result<StartSessionReq, HostError> {
    let name = args
        .name
        .ok_or_else(|| HostError::new("invalid_args", "session.start requires name"))?;
    Ok(StartSessionReq {
        room_id: room_id.to_owned(),
        name,
        parent: args.parent,
        host: args.host.unwrap_or_default(),
        runtime: args.runtime,
        profile: args.profile.unwrap_or_default(),
        goal: args.goal.unwrap_or_default(),
        done_when: args.done_when.unwrap_or_default(),
        brief: args.brief.unwrap_or_default(),
        behavior: SessionBehavior::default(),
        handler_service: None,
        handler_owner: None,
        step_budget: None,
    })
}

pub(crate) fn ok_tool(summary: &str, output: String) -> InvokeToolRes {
    InvokeToolRes {
        ok: true,
        summary: summary.to_owned(),
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        run_id: None,
        images: Vec::new(),
        exit_code: None,
    }
}

pub(crate) fn err_tool(code: &str, message: &str) -> InvokeToolRes {
    InvokeToolRes {
        ok: false,
        summary: format!("error [{code}]"),
        output: message.to_owned(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        run_id: None,
        images: Vec::new(),
        exit_code: None,
    }
}
