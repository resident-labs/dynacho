use std::sync::Arc;

use nacho_contracts::topics;
use serde::Deserialize;
use serde_json::Value;

use crate::api_unit;
use crate::gate;
use crate::git_auth;
use crate::host::{Host, HostError, decode, encode};
use crate::integrations::{handle_transferred, schedule_tick};
use crate::manifest::{
    SERVICE, TICK_INTERVAL_MS, TOPIC_ROOM_DELETED, TOPIC_SESSION_CLOSED, TOPIC_SYSTEM_PROMPT,
    TOPIC_TICK, TOPIC_TRANSFERRED, TOPIC_WORKSPACE_PREPARE,
};
use crate::open_gate;
use crate::ops::{self, PluginState, Principal};
use crate::ops_api;
use crate::ops_open::ExecuteApprovedReq;
use crate::repo_registry;
use crate::tools;
use crate::typed;
use crate::workspace;

#[derive(Debug, Clone, Deserialize)]
struct LinkEnvelope {
    session_id: String,
    room_id: String,
    #[serde(default)]
    payload: Value,
}

pub(crate) async fn dispatch(
    state: &PluginState,
    host: Arc<dyn Host>,
    target: (&str, &str),
    input: Value,
) -> Result<Value, HostError> {
    let (service, method) = target;
    if service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unknown service '{service}'"),
        ));
    }
    if let Some(inner) = method.strip_prefix("link_") {
        let mut env: LinkEnvelope = decode(input)?;
        strip_privileged_link_fields(&mut env.payload);
        let principal = Principal::Session {
            session_id: env.session_id,
            room_id: env.room_id,
        };
        return match inner {
            "tool" => tools::link_tool(state, host, &principal, env.payload).await,
            "tool_defs" => encode(&tools::tool_defs()),
            _ => dispatch_method(state, host, &principal, inner, env.payload).await,
        };
    }
    match method {
        "invoke_tool" => tools::invoke_tool(state, host, input).await,
        "execute_approved" => {
            ops_api::execute_approved(state, host, decode::<ExecuteApprovedReq>(input)?).await
        }
        _ => dispatch_method(state, host, &Principal::Owner, method, input).await,
    }
}

fn strip_privileged_link_fields(payload: &mut Value) {
    if let Some(map) = payload.as_object_mut() {
        map.remove("managed_sessions");
    }
}

pub(crate) async fn dispatch_method(
    state: &PluginState,
    host: Arc<dyn Host>,
    principal: &Principal,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "github_api" => gate::github_api(state, host, principal, decode(input)?).await,
        "pr_open" => encode(&open_gate::pr_open(host, principal, decode(input)?).await?),
        "pr_track" => encode(&ops::pr_track(state, host, principal, decode(input)?).await?),
        "pr_untrack"
        | "issue_untrack"
        | "register_repo"
        | "unregister_repo"
        | "set_repo_pr_events"
        | "poll" => api_unit::unit_method(state, host, principal, (method, input)).await,
        "pr_status" => encode(&ops::pr_status(state, host.as_ref(), principal, decode(input)?).await?),
        "pr_list" => encode(&ops::pr_list(state, host.as_ref(), principal, decode(input)?).await?),
        "issue_track" => encode(&ops::issue_track(state, host, principal, decode(input)?).await?),
        "issue_status" => {
            encode(&ops::issue_status(state, host.as_ref(), principal, decode(input)?).await?)
        }
        "issue_list" => {
            encode(&ops::issue_list(state, host.as_ref(), principal, decode(input)?).await?)
        }
        "list_repos" => {
            encode(&repo_registry::list_repos(host.as_ref(), principal, decode(input)?).await?)
        }
        "authorize_git_http" => {
            if principal.is_session() {
                return Err(HostError::new("forbidden", "owner-only method"));
            }
            encode(&git_auth::authorize_git_http(state, host, decode(input)?).await?)
        }
        "poll_status" => encode(&ops::poll_status(host.as_ref()).await?),
        other => typed::run(state, host, principal, (other, input)).await,
    }
}

pub(crate) async fn on_event(
    state: &PluginState,
    host: Arc<dyn Host>,
    topic: &str,
    payload: Value,
) -> Result<(), HostError> {
    if topic == topics::GITHUB_UPDATED {
        state.clear_token();
    } else if topic == TOPIC_TRANSFERRED {
        handle_transferred(host.as_ref(), payload).await?;
    } else if topic == TOPIC_SESSION_CLOSED {
        if let Some(ids) = payload.get("closed").and_then(Value::as_array) {
            let closed: Vec<String> = ids
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            git_auth::revoke_session_tokens(host.as_ref(), &closed).await;
        }
    } else if topic == TOPIC_ROOM_DELETED {
        if let Some(room_id) = payload.get("room_id").and_then(Value::as_str) {
            git_auth::revoke_room_tokens(host.as_ref(), room_id).await;
        }
    } else if topic == TOPIC_TICK {
        let _ = ops::poll(state, Arc::clone(&host)).await;
        schedule_tick(host.as_ref(), TICK_INTERVAL_MS).await;
    }
    Ok(())
}

pub(crate) async fn on_intercept(
    state: &PluginState,
    host: Arc<dyn Host>,
    topic: &str,
    payload: Value,
) -> Result<Value, HostError> {
    if topic == TOPIC_WORKSPACE_PREPARE {
        return workspace::on_workspace_prepare(state, host, payload).await;
    }
    if topic == TOPIC_SYSTEM_PROMPT {
        return workspace::on_system_prompt(host.as_ref(), payload).await;
    }
    Ok(payload)
}
