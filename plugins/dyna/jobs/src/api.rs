use nacho_contracts::tools::CancelTurnReq;
use nacho_contracts::topics::AGENT_CANCEL_REQUESTED;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode};
use crate::manage::{cancel_foreground, session_closed};
use crate::manifest::{POLL_LOCAL_MS, SERVICE, TOPIC_POLL, TOPIC_SESSION_CLOSED};
use crate::poll::{poll, schedule};
use crate::state::JobsState;
use crate::store::pending_background_count;
use crate::tools::invoke_tool;

#[derive(Deserialize)]
struct PollPayload {
    job_id: String,
}

#[derive(Deserialize)]
struct PendingBackgroundReq {
    session_id: String,
}

pub(crate) async fn dispatch(
    state: &JobsState,
    host: &dyn Host,
    target: (&str, &str),
    input: Value,
) -> Result<Value, HostError> {
    match target {
        (SERVICE, "invoke_tool") => invoke_tool(state, host, input).await,
        (SERVICE, "has_pending_background") => {
            let req: PendingBackgroundReq = decode(input)?;
            let count = pending_background_count(host, &req.session_id).await?;
            Ok(json!({ "pending": count > 0, "count": count }))
        }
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
                schedule(host, &event.job_id, POLL_LOCAL_MS).await;
            }
        }
        AGENT_CANCEL_REQUESTED => {
            if let Ok(event) = decode::<CancelTurnReq>(payload) {
                let _ = cancel_foreground(host, &event.session_id).await;
            }
        }
        TOPIC_SESSION_CLOSED => {
            let _ = session_closed(host, payload).await;
        }
        _ => {}
    }
}
