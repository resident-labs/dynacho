use serde::Deserialize;
use serde_json::Value;

use crate::host::{Host, HostError, decode};
use crate::host_job;
use crate::manage::session_closed;
use crate::manifest::{POLL_FIRST_MS, SERVICE, TOPIC_LINK_READY, TOPIC_POLL, TOPIC_SESSION_CLOSED};
use crate::poll::{poll, schedule};
use crate::state::JobsState;
use crate::tools::invoke_tool;

#[derive(Deserialize)]
struct PollPayload {
    job_id: String,
}

pub(crate) async fn dispatch(
    state: &JobsState,
    host: &dyn Host,
    target: (&str, &str),
    input: Value,
) -> Result<Value, HostError> {
    match target {
        (SERVICE, "invoke_tool") => invoke_tool(state, host, input).await,
        (SERVICE, "execute_approved") => host_job::execute_approved(state, host, input).await,
        (SERVICE, "link_host_job") => host_job::link_host_job(host, input).await,
        (SERVICE, "link_host_manage") => host_job::link_host_manage(host, input).await,
        (SERVICE, method) => Err(HostError::new(
            "unknown_method",
            format!("unknown method '{method}'"),
        )),
        (service, _) => Err(HostError::new(
            "unknown_service",
            format!("unknown service '{service}'"),
        )),
    }
}

pub(crate) async fn on_event(host: &dyn Host, topic: &str, payload: Value) {
    match topic {
        TOPIC_POLL => {
            let Ok(event) = decode::<PollPayload>(payload) else {
                return;
            };
            if poll(host, &event.job_id).await.is_err() {
                schedule(host, &event.job_id, POLL_FIRST_MS).await;
            }
        }
        TOPIC_SESSION_CLOSED => {
            let _ = session_closed(host, payload).await;
        }
        TOPIC_LINK_READY => host_job::register_allowlist(host).await,
        _ => {}
    }
}
