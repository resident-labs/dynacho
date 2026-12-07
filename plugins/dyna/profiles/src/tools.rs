use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::edit::{apply_edit, decode_create_profile, require};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::models::{Edit, Profile};
use crate::store;

pub(crate) const TOOL_NAME: &str = "profile";
const ACTIONS: [&str; 5] = ["list", "get", "create", "update", "remove"];

const DESCRIPTION: &str = "Read and edit the agent profiles. Profiles are shared by every room: a change applies to all of them. A profile is a name that decides which model a session runs on and how: provider (an account provider from Settings > Accounts such as claude-code, openai or opencode-go), model, thinking (off, low, medium, high or extra), a description, ratings from 0 to 10 for taste, diagnostics, intelligence and cost, max_concurrent and an optional context_budget in tokens. list and get read them. create and update take a whole profile; start an update from get so unchanged settings carry over. remove takes name, and refuses while an open session runs on that profile, naming them.";

#[derive(Deserialize)]
pub(crate) struct ToolArgs {
    pub action: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub profile: Option<Value>,
}

pub(crate) fn tool_def() -> ToolDef {
    ToolDef {
        name: TOOL_NAME.to_owned(),
        description: DESCRIPTION.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ACTIONS },
                "name": { "type": "string", "description": "get and remove: the profile's name" },
                "profile": {
                    "type": "object",
                    "description": "create and update: the whole profile",
                    "properties": {
                        "name": { "type": "string" },
                        "provider": { "type": "string" },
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
                        "max_concurrent": { "type": "integer", "minimum": 0, "description": "Caps concurrent sessions; 0 means unset" },
                        "context_budget": { "type": "integer", "minimum": 0, "description": "Caps the resolved context window in tokens; 0 means unset" },
                        "codemode_only": { "type": "boolean", "description": "Default true on supported providers (native API and CliCodemodeOnly runtimes), false on unsupported runtimes. Expose only code_exec through Dyna on native turns and supported CLI profiles; turns fail closed when no supported Linux session box is available. Keep the current value from get when editing another field." }
                    },
                    "required": ["name", "provider", "model"]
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
    verify_open_session(host, &req.session_id).await?;
    Ok(run_tool(host, &req.tool_name, req.arguments).await)
}

async fn verify_open_session<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    if session_id.is_empty() || session_id.trim() != session_id {
        return Err(HostError::new(
            "invalid_input",
            "the profile tool needs the calling session's id",
        ));
    }
    let node: SessionTreeNode = call_json(
        host,
        SESSION_TREE,
        METHOD_GET_NODE,
        &GetNodeReq {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    if !node.active || node.scope_id.trim().is_empty() {
        return Err(HostError::new(
            "session_closed",
            "calling session is not an active room session",
        ));
    }
    Ok(())
}

async fn run_tool<H: Host + ?Sized>(
    host: &H,
    tool_name: &str,
    arguments: Value,
) -> InvokeToolRes {
    let outcome = match tool_name {
        TOOL_NAME => run_action(host, arguments).await,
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
    arguments: Value,
) -> Result<(String, Value), HostError> {
    let args: ToolArgs = decode(arguments)?;
    let action = args.action.clone();
    let output = match action.as_str() {
        "list" => json!({ "profiles": store::list_profiles(host).await? }),
        "get" => encode(&require(host, &needed_name(args.name.as_deref())?).await?)?,
        "create" | "update" | "remove" => {
            let edit = parse_edit(host, args).await?;
            apply_edit(host, edit).await?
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
    Ok((action, output))
}

pub(crate) async fn parse_edit<H: Host + ?Sized>(
    host: &H,
    args: ToolArgs,
) -> Result<Edit, HostError> {
    match args.action.as_str() {
        "create" => {
            let raw = args
                .profile
                .ok_or_else(|| HostError::new("invalid_input", "this action needs profile"))?;
            let profile = normalize_limits(decode_create_profile(host, raw).await?);
            Ok(Edit::Create { profile })
        }
        "update" => {
            let raw = args
                .profile
                .ok_or_else(|| HostError::new("invalid_input", "this action needs profile"))?;
            let profile = normalize_limits(decode(raw)?);
            Ok(Edit::Update { profile })
        }
        "remove" => Ok(Edit::Remove {
            name: needed_name(args.name.as_deref())?,
        }),
        other => Err(HostError::new(
            "unknown_action",
            format!("unknown action '{other}'; use one of {}", ACTIONS.join(", ")),
        )),
    }
}

fn needed_name(name: Option<&str>) -> Result<String, HostError> {
    name.map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| HostError::new("invalid_input", "this action needs name"))
}

fn normalize_limits(mut profile: Profile) -> Profile {
    profile.max_concurrent = profile.max_concurrent.filter(|&cap| cap != 0);
    profile.context_budget = profile.context_budget.filter(|&budget| budget != 0);
    profile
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
        run_id: None,
        images: Vec::new(),
        exit_code: None,
    }
}
