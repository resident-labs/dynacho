use nacho_contracts::services;
use nacho_contracts::session::{GetEventsReq, GetEventsRes};

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::host::{Host, HostError, call_json};

const PAGE: usize = 500;

pub(crate) async fn cancelled_this_turn<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, session_id): (&str, &str),
    loop_turn_id: u64,
) -> Result<(bool, u64), HostError> {
    let mut cursor = load_session(state, host, room_id, session_id)
        .await?
        .value
        .last_log_seq;
    let mut cancelled = false;
    loop {
        let req = GetEventsReq {
            session_id: session_id.to_owned(),
            after_seq: cursor,
            limit: Some(PAGE),
        };
        let res: GetEventsRes = call_json(host, services::SESSION, "get_events", &req).await?;
        cancelled |= res
            .events
            .iter()
            .any(|e| e.kind == "cancelled" && e.payload["turn_id"] == loop_turn_id);
        if let Some(last) = res.events.last() {
            cursor = last.seq;
        }
        if res.events.len() < PAGE {
            return Ok((cancelled, cursor));
        }
    }
}
