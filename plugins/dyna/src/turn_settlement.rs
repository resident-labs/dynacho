use dyna_room::types::{TurnCause, TurnOutcome};
use nacho_contracts::agent::LoopPhase;
use serde::{Deserialize, Serialize};

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::handoff_admission::checkpoint;
use crate::handoff_state::{self, Delivery};
use crate::host::{Host, HostError};
use crate::models::SteerItem;
use crate::wake::{SettleRequest, settle_active_turn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PendingSettlement {
    pub outcome: TurnOutcome,
    pub final_text: String,
    pub error: String,
    pub input_recorded: bool,
    #[serde(default)]
    pub deferred_pre_dispatch: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retry_steers: Vec<SteerItem>,
    #[serde(default)]
    pub log_cursor: Option<u64>,
}

impl PendingSettlement {
    pub(crate) fn failed(error: String) -> Self {
        Self {
            outcome: TurnOutcome::Failed,
            final_text: String::new(),
            error,
            input_recorded: false,
            deferred_pre_dispatch: false,
            retry_steers: Vec::new(),
            log_cursor: None,
        }
    }
}

pub(crate) async fn terminal<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str),
    loop_turn_id: u64,
    phase: LoopPhase,
) -> Result<Option<PendingSettlement>, HostError> {
    let mut result = PendingSettlement::failed(String::new());
    result.input_recorded = true;
    match phase {
        LoopPhase::Completed { answer } => {
            let (cancelled, cursor) =
                crate::stopped::cancelled_this_turn(state, host, ids, loop_turn_id).await?;
            result.log_cursor = Some(cursor);
            if cancelled {
                result.outcome = TurnOutcome::Stopped;
            } else {
                result.outcome = TurnOutcome::Completed;
                result.final_text = answer;
            }
        }
        LoopPhase::Failed { error } => result.error = error,
        LoopPhase::Idle => result.outcome = TurnOutcome::Stopped,
        LoopPhase::PendingModel
        | LoopPhase::PendingExec { .. }
        | LoopPhase::PendingExternal { .. } => return Ok(None),
    }
    Ok(Some(result))
}

pub(crate) async fn recover<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room, session, turn): (&str, &str, &str),
) -> Result<Option<PendingSettlement>, HostError> {
    let Some(admitted) = handoff_state::read(host, session)
        .await?
        .filter(|entry| entry.room_turn_id == turn)
    else {
        return Ok(None);
    };
    let Some(cp) = checkpoint(host, session)
        .await?
        .filter(|cp| admitted.checkpoint_matches(cp))
    else {
        return Ok(None);
    };
    terminal(state, host, (room, session), cp.turn_id, cp.phase).await
}

pub(crate) async fn settle<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str, &str),
    pending: PendingSettlement,
) -> Result<(), HostError> {
    if save(state, host, ids, pending.clone()).await? {
        finish(state, host, ids, pending).await?;
    }
    Ok(())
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
    if let Some(cursor) = pending.log_cursor {
        runtime.value.last_log_seq = cursor;
    }
    active.settlement = Some(pending);
    runtime.save(host).await?;
    Ok(true)
}

pub(crate) async fn finish<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room, session, turn): (&str, &str, &str),
    mut pending: PendingSettlement,
) -> Result<(), HostError> {
    let delivery = handoff_state::finish(host, session, turn).await?;
    let cause = if pending.deferred_pre_dispatch {
        TurnCause::InputUnsent
    } else if pending.outcome == TurnOutcome::Failed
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
