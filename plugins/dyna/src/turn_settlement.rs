use dyna_room::types::{TurnCause, TurnOutcome};
use serde::{Deserialize, Serialize};

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::handoff_state::{self, Delivery};
use crate::host::{Host, HostError};
use crate::wake::{SettleRequest, settle_active_turn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PendingSettlement {
    pub outcome: TurnOutcome,
    pub final_text: String,
    pub error: String,
    pub input_recorded: bool,
}

pub(crate) async fn save<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str, &str),
    pending: PendingSettlement,
) -> Result<bool, HostError> {
    let (room, session, turn) = ids;
    let mut runtime = load_session(state, host, room, session).await?;
    let Some(active) = runtime
        .value
        .active_turn
        .as_mut()
        .filter(|active| active.turn_id == turn)
    else {
        return Ok(false);
    };
    active.settlement = Some(pending);
    runtime.save(host).await?;
    Ok(true)
}

pub(crate) async fn finish<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str, &str),
    pending: PendingSettlement,
) -> Result<(), HostError> {
    let (room, session, turn) = ids;
    let result = confirm(state, host, ids, pending).await;
    if result.is_err() {
        let mut runtime = load_session(state, host, room, session).await?;
        if let Some(active) = runtime
            .value
            .active_turn
            .as_mut()
            .filter(|active| active.turn_id == turn)
        {
            active.parked = true;
            runtime.save(host).await?;
        }
    }
    result
}

async fn confirm<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room, session, turn): (&str, &str, &str),
    mut pending: PendingSettlement,
) -> Result<(), HostError> {
    let delivery = handoff_state::finish(host, session, turn).await?;
    let cause = if pending.outcome == TurnOutcome::Failed
        && (pending.input_recorded
            || handoff_state::may_have_dispatched(host, session, turn).await?)
    {
        TurnCause::InputRecorded
    } else {
        TurnCause::None
    };
    if cause == TurnCause::InputRecorded && delivery == Some(Delivery::Pending) {
        pending
            .error
            .push_str(" Previous delivery could not be confirmed. The request was not resent.");
    }
    settle_active_turn(
        state,
        host,
        SettleRequest {
            room_id: room.to_owned(),
            session_id: session.to_owned(),
            turn_id: turn.to_owned(),
            outcome: pending.outcome,
            cause,
            final_text: pending.final_text,
            error: pending.error,
        },
    )
    .await?;
    Ok(())
}
