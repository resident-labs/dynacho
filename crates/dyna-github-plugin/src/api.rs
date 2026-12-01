use std::sync::Arc;

use nacho_contracts::topics;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::integrations::{handle_transferred, schedule_tick};
use crate::link;
use crate::manifest::{SERVICE, TICK_INTERVAL_MS, TOPIC_LINK_READY, TOPIC_TICK, TOPIC_TRANSFERRED};
use crate::open_gate;
use crate::ops::{self, PluginState, Principal};
use crate::ops_open::{self, ExecuteApprovedReq};
use crate::tools;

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
        "execute_approved" => encode(
            &ops_open::execute_open(state, host, decode::<ExecuteApprovedReq>(input)?).await?,
        ),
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
        "pr_open" => encode(&open_gate::pr_open(host, principal, decode(input)?).await?),
        "pr_track" => encode(&ops::pr_track(state, host, principal, decode(input)?).await?),
        "pr_untrack" => {
            ops::pr_untrack(host.as_ref(), principal, decode(input)?).await?;
            Ok(json!({ "ok": true }))
        }
        "pr_status" => encode(&ops::pr_status(state, host.as_ref(), principal, decode(input)?).await?),
        "pr_list" => encode(&ops::pr_list(state, host.as_ref(), principal, decode(input)?).await?),
        "issue_track" => encode(&ops::issue_track(state, host, principal, decode(input)?).await?),
        "issue_untrack" => {
            ops::issue_untrack(host.as_ref(), principal, decode(input)?).await?;
            Ok(json!({ "ok": true }))
        }
        "issue_status" => {
            encode(&ops::issue_status(state, host.as_ref(), principal, decode(input)?).await?)
        }
        "issue_list" => {
            encode(&ops::issue_list(state, host.as_ref(), principal, decode(input)?).await?)
        }
        "register_repo" => {
            ops::register_repo(host.as_ref(), decode(input)?).await?;
            Ok(json!({ "ok": true }))
        }
        "unregister_repo" => {
            ops::unregister_repo(host.as_ref(), decode(input)?).await?;
            Ok(json!({ "ok": true }))
        }
        "poll" => {
            ops::poll(state, host).await?;
            Ok(json!({ "ok": true }))
        }
        "poll_status" => encode(&ops::poll_status(host.as_ref()).await?),
        other => Err(HostError::new(
            "unknown_method",
            format!("unknown method '{other}'"),
        )),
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
    } else if topic == TOPIC_LINK_READY {
        link::register_allowlist(host.as_ref()).await;
    } else if topic == TOPIC_TRANSFERRED {
        handle_transferred(host.as_ref(), payload).await?;
    } else if topic == TOPIC_TICK {
        let _ = ops::poll(state, Arc::clone(&host)).await;
        schedule_tick(host.as_ref(), TICK_INTERVAL_MS).await;
    }
    Ok(())
}
