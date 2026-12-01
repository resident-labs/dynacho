use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::approval::{Caller, submit_edit};
use crate::edit::require;
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, ROOMS_SERVICE, SERVICE};
use crate::models::{Edit, LinkEnvelope, Profile, SessionRoomRes};
use crate::store;

const TOOL_NAME: &str = "profile";
const ACTIONS: [&str; 7] = [
    "list",
    "get",
    "create",
    "update",
    "remove",
    "set_room_default",
    "set_host_default",
];

const DESCRIPTION: &str = "Read and edit the agent profiles. Profiles are shared by every room: a change applies to all of them. A profile is a name that decides which model a session runs on and how: provider (a models.dev id such as anthropic, openai or openrouter), route (accounts runs on the Claude or ChatGPT accounts signed in under Settings > Accounts and takes provider anthropic or openai; api_key runs on that provider's API key from Settings > Accounts > API providers), model, thinking (off, low, medium, high or extra), a description, ratings from 0 to 10 for taste, diagnostics, intelligence and cost, and max_concurrent. list and get read them. create and update take a whole profile; remove takes name, and refuses a profile that is the host's or a room's default; set_room_default makes name your own room's default profile, used by sessions the owner starts without one, and clears it when name is omitted; set_host_default makes name the host's default, which every room without its own default uses, and clears it when name is omitted. Edits are requests of kind profiles.edit: the room's root runs them at once, and other sessions' climb the session tree for approval.";

#[derive(Deserialize)]
struct ToolArgs {
    action: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    profile: Option<Profile>,
}

#[derive(Deserialize)]
struct LinkToolPayload {
    tool_name: String,
    #[serde(default)]
    arguments: Value,
}

pub(crate) fn tool_def() -> ToolDef {
    ToolDef {
        name: TOOL_NAME.to_owned(),
        description: DESCRIPTION.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ACTIONS },
                "name": { "type": "string", "description": "get, remove, set_room_default and set_host_default: the profile's name" },
                "profile": {
                    "type": "object",
                    "description": "create and update: the whole profile",
                    "properties": {
                        "name": { "type": "string" },
                        "provider": { "type": "string" },
                        "route": { "type": "string", "enum": ["accounts", "api_key"] },
                        "model": { "type": "string" },
                        "thinking": { "type": "string", "enum": ["off", "low", "medium", "high", "extra"] },
                        "description": { "type": "string" },
                        "ratings": {
                            "type": "object",
                            "properties": {
                                "taste": { "type": "integer" },
                                "diagnostics": { "type": "integer" },
                                "intelligence": { "type": "integer" },
                                "cost": { "type": "integer" }
                            }
                        },
                        "max_concurrent": { "type": "integer" }
                    },
                    "required": ["name", "provider", "route", "model"]
                }
            },
            "required": ["action"]
        }),
    }
}

pub(crate) async fn register_tools<H: Host + ?Sized>(host: &H) {
    let req = RegisterToolReq {
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        def: tool_def(),
    };
    if let Ok(input) = encode(&req) {
        let _ = host.call(services::TOOLS, "register_tool", input).await;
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

pub(crate) async fn invoke_tool<H: Host + ?Sized>(
    host: &H,
    req: InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    if req.session_id.trim().is_empty() {
        return Err(HostError::new(
            "invalid_input",
            "the profile tool needs the calling session's id",
        ));
    }
    let found: SessionRoomRes = call_json(
        host,
        ROOMS_SERVICE,
        "get_session_room",
        &json!({ "session_id": req.session_id }),
    )
    .await?;
    let room_id = found.room_id.ok_or_else(|| {
        HostError::new(
            "session_not_found",
            format!("session '{}' is not registered in any room", req.session_id),
        )
    })?;
    let caller = Caller {
        session_id: &req.session_id,
        room_id: &room_id,
    };
    Ok(run_tool(host, &caller, &req.tool_name, req.arguments).await)
}

pub(crate) async fn link_tool<H: Host + ?Sized>(
    host: &H,
    env: LinkEnvelope,
) -> Result<InvokeToolRes, HostError> {
    let call: LinkToolPayload = decode(env.payload)?;
    let caller = Caller {
        session_id: &env.session_id,
        room_id: &env.room_id,
    };
    Ok(run_tool(host, &caller, &call.tool_name, call.arguments).await)
}

async fn run_tool<H: Host + ?Sized>(
    host: &H,
    caller: &Caller<'_>,
    tool_name: &str,
    arguments: Value,
) -> InvokeToolRes {
    let outcome = match tool_name {
        TOOL_NAME => run_action(host, caller, arguments).await,
        other => Err(HostError::new(
            "unknown_tool",
            format!("unsupported tool '{other}'"),
        )),
    };
    match outcome {
        Ok((action, output)) => {
            tool_result(true, format!("profile {action} ok"), output.to_string())
        }
        Err(err) => tool_result(false, format!("error [{}]", err.code), err.message),
    }
}

async fn run_action<H: Host + ?Sized>(
    host: &H,
    caller: &Caller<'_>,
    arguments: Value,
) -> Result<(String, Value), HostError> {
    let args: ToolArgs = decode(arguments)?;
    let output = match args.action.as_str() {
        "list" => json!({ "profiles": store::list_profiles(host).await? }),
        "get" => encode(&require(host, &needed_name(args.name.as_deref())?).await?)?,
        "create" => {
            submit_edit(
                host,
                caller,
                &Edit::Create {
                    profile: needed_profile(args.profile)?,
                },
            )
            .await?
        }
        "update" => {
            submit_edit(
                host,
                caller,
                &Edit::Update {
                    profile: needed_profile(args.profile)?,
                },
            )
            .await?
        }
        "remove" => {
            let name = needed_name(args.name.as_deref())?;
            submit_edit(host, caller, &Edit::Remove { name }).await?
        }
        "set_room_default" => {
            submit_edit(host, caller, &Edit::SetRoomDefault { profile: args.name }).await?
        }
        "set_host_default" => {
            submit_edit(host, caller, &Edit::SetHostDefault { profile: args.name }).await?
        }
        other => {
            return Err(HostError::new(
                "unknown_action",
                format!(
                    "unknown action '{other}'; use one of {}",
                    ACTIONS.join(", ")
                ),
            ));
        }
    };
    Ok((args.action, output))
}

fn needed_name(name: Option<&str>) -> Result<String, HostError> {
    name.map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| HostError::new("invalid_input", "this action needs name"))
}

fn needed_profile(profile: Option<Profile>) -> Result<Profile, HostError> {
    profile.ok_or_else(|| HostError::new("invalid_input", "this action needs profile"))
}

fn tool_result(ok: bool, summary: String, output: String) -> InvokeToolRes {
    InvokeToolRes {
        ok,
        summary,
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}
