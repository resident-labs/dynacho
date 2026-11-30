use dyna_caller::CallerPolicy;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
use nacho_contracts::llm::ToolDef;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
use nacho_contracts::services;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
use nacho_contracts::tools::RegisterToolReq;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{
    ID, SERVICE, SERVICE_MODEL_POOL, SERVICE_RESPONSIBILITIES, SERVICE_ROOMS,
    SYSTEM_PROMPT_PRIORITY, TOOL_CONTEXT_SHOW,
};
use crate::models::{
    ContextConfig, HoldListRes, PoolAccountView, RenderedSection, RoomListSessionsRes,
    RoomSessionRecord, SessionRoomRes, SetProfilesReq, SetProfilesRes, ShowReq, ShowRes,
    SystemPromptPayload, SystemPromptSection,
};
use crate::render;
use crate::store;

const ADMIN_CALLERS: &[&str] = &["nacho.host", "dyna.owner", "dyna.rooms"];
const SHOW_CALLERS: &[&str] = &[
    "nacho.host",
    "nacho.tools.core",
    "nacho.durable-loop",
    "dyna.rooms",
    "dyna.context",
];
const TOOL_CALLERS: &[&str] = &["nacho.tools.core", "nacho.durable-loop"];

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow_methods(&["set_profiles", "set_config"], ADMIN_CALLERS)
        .allow("show", SHOW_CALLERS)
        .allow("invoke_tool", TOOL_CALLERS)
}

#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub(crate) async fn register_tools<H: Host + ?Sized>(host: &H) {
    let req = RegisterToolReq {
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        def: ToolDef {
            name: TOOL_CONTEXT_SHOW.to_owned(),
            description: "Show full untruncated Dyna context sections (dyna_children, dyna_holds, dyna_profiles, dyna_usage, dyna_time).".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "section": {
                        "type": "string",
                        "description": "Optional section key to inspect in full."
                    }
                }
            }),
        },
    };
    let _ = call_json::<_, _, Value>(host, services::TOOLS, "register_tool", &req).await;
}

#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub(crate) async fn unregister_tools<H: Host + ?Sized>(host: &H) {
    let _ = host
        .call(
            services::TOOLS,
            "unregister_plugin",
            json!({ "plugin_id": ID }),
        )
        .await;
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {service}.{method}"),
        ));
    }
    caller_policy()
        .check(caller, method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))?;
    match method {
        "set_profiles" => {
            let req: SetProfilesReq = decode(input)?;
            store::save_profiles(host, &req.profiles).await?;
            encode(&SetProfilesRes {
                count: req.profiles.len(),
            })
        }
        "set_config" => {
            let config: ContextConfig = decode(input)?;
            store::save_config(host, &config).await?;
            encode(&config)
        }
        "show" => {
            let req: ShowReq = decode(input)?;
            let sections = build_sections(host, &req.session_id, false, req.section.as_deref()).await;
            encode(&ShowRes { sections })
        }
        "invoke_tool" => dispatch_tool(host, decode(input)?).await,
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported method {SERVICE}.{other}"),
        )),
    }
}

async fn dispatch_tool<H: Host + ?Sized>(
    host: &H,
    req: InvokeToolReq,
) -> Result<Value, HostError> {
    if req.tool_name != TOOL_CONTEXT_SHOW {
        return Err(HostError::new(
            "unknown_tool",
            format!("unsupported tool '{}'", req.tool_name),
        ));
    }
    let section = req
        .arguments
        .get("section")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let sections = build_sections(host, &req.session_id, false, section).await;
    let output = sections
        .iter()
        .map(|s| render::wrap_tag(&s.key, &s.content))
        .collect::<Vec<_>>()
        .join("\n");
    let res = InvokeToolRes {
        ok: true,
        summary: format!("{} context section(s)", sections.len()),
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    };
    encode(&res)
}

pub(crate) async fn on_system_prompt<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let mut payload: SystemPromptPayload = decode(input)?;
    let sections = build_sections(host, &payload.session_id, true, None).await;
    let rendered = sections
        .iter()
        .map(|s| render::wrap_tag(&s.key, &s.content))
        .collect::<Vec<_>>()
        .join("\n");
    if !rendered.is_empty() {
        payload.sections.push(SystemPromptSection {
            id: ID.to_owned(),
            priority: SYSTEM_PROMPT_PRIORITY,
            content: rendered,
        });
    }
    encode(&payload)
}

async fn build_sections<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    truncate: bool,
    filter: Option<&str>,
) -> Vec<RenderedSection> {
    let mut out = Vec::new();
    let (children, depth) = fetch_room_info(host, session_id).await;
    let config = store::load_config(host).await;

    if wants(filter, "dyna_children")
        && let Some(text) = render::render_children(&children, truncate)
    {
        out.push(RenderedSection {
            key: "dyna_children".to_owned(),
            content: text,
        });
    }
    if wants(filter, "dyna_holds") {
        let holds = fetch_holds(host, session_id).await;
        if let Some(text) = render::render_holds(&holds, truncate) {
            out.push(RenderedSection {
                key: "dyna_holds".to_owned(),
                content: text,
            });
        }
    }
    if wants(filter, "dyna_profiles") {
        let profiles = store::load_profiles(host).await;
        if let Some(text) = render::render_profiles(&profiles, depth, config.max_depth, truncate) {
            out.push(RenderedSection {
                key: "dyna_profiles".to_owned(),
                content: text,
            });
        }
    }
    if wants(filter, "dyna_usage") {
        let accounts = fetch_accounts(host).await;
        if let Some(text) = render::render_usage(&accounts, truncate) {
            out.push(RenderedSection {
                key: "dyna_usage".to_owned(),
                content: text,
            });
        }
    }
    if wants(filter, "dyna_time") {
        out.push(RenderedSection {
            key: "dyna_time".to_owned(),
            content: render::render_time(host.now_secs(), &config),
        });
    }
    out
}

fn wants(filter: Option<&str>, key: &str) -> bool {
    filter.is_none_or(|wanted| wanted == key)
}

async fn fetch_room_info<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> (Vec<RoomSessionRecord>, usize) {
    let room_req = json!({ "session_id": session_id });
    let Ok(room_res) =
        call_json::<_, _, SessionRoomRes>(host, SERVICE_ROOMS, "get_session_room", &room_req).await
    else {
        return (Vec::new(), 0);
    };
    let Some(room_id) = room_res.room_id else {
        return (Vec::new(), 0);
    };
    let list_req = json!({ "room_id": room_id });
    let Ok(list_res) =
        call_json::<_, _, RoomListSessionsRes>(host, SERVICE_ROOMS, "list_sessions", &list_req)
            .await
    else {
        return (Vec::new(), 0);
    };
    let mut depth = 0usize;
    let mut children = Vec::new();
    for item in list_res.sessions {
        if item.session.id == session_id {
            depth = item.depth;
        }
        if item.session.parent.as_deref() == Some(session_id) {
            children.push(item.session);
        }
    }
    (children, depth)
}

async fn fetch_holds<H: Host + ?Sized>(host: &H, session_id: &str) -> Vec<crate::models::HoldItem> {
    let req = json!({ "session_id": session_id });
    call_json::<_, _, HoldListRes>(host, SERVICE_RESPONSIBILITIES, "list", &req)
        .await
        .map(|res| res.holds)
        .unwrap_or_default()
}

async fn fetch_accounts<H: Host + ?Sized>(host: &H) -> Vec<PoolAccountView> {
    call_json::<_, _, Vec<PoolAccountView>>(host, SERVICE_MODEL_POOL, "list_accounts", &json!({}))
        .await
        .unwrap_or_default()
}
