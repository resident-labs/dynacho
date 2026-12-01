use dyna_room::types::TurnOutcome;
use nacho_contracts::services;
use nacho_contracts::session::{GetEventsReq, GetEventsRes};

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::host::{Host, call_json};

const PAGE: usize = 500;

pub(crate) async fn completed<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str),
    loop_turn_id: u64,
    answer: String,
) -> (TurnOutcome, String, String) {
    if cancelled_this_turn(state, host, ids, loop_turn_id).await {
        (TurnOutcome::Stopped, String::new(), String::new())
    } else {
        (TurnOutcome::Completed, answer, String::new())
    }
}

async fn cancelled_this_turn<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str),
    loop_turn_id: u64,
) -> bool {
    let (room_id, session_id) = ids;
    let Ok(mut rt) = load_session(state, host, room_id, session_id).await else {
        return false;
    };
    let mut cursor = rt.value.last_log_seq;
    let mut cancelled = false;
    loop {
        let req = GetEventsReq {
            session_id: session_id.to_owned(),
            after_seq: cursor,
            limit: Some(PAGE),
        };
        let Ok(res) =
            call_json::<_, _, GetEventsRes>(host, services::SESSION, "get_events", &req).await
        else {
            return cancelled;
        };
        cancelled |= res
            .events
            .iter()
            .any(|e| e.kind == "cancelled" && e.payload["turn_id"] == loop_turn_id);
        let Some(last) = res.events.iter().map(|e| e.seq).max() else {
            break;
        };
        cursor = cursor.max(last);
        if res.events.len() < PAGE {
            break;
        }
    }
    if cursor > rt.value.last_log_seq {
        rt.value.last_log_seq = cursor;
        let _ = rt.save(host).await;
    }
    cancelled
}
