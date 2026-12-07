use dyna_session_contracts::{BoxedRequestStatus, RequestOutcome};

use crate::domain::{is_expired, is_one_shot_tool_grant};
use crate::host::{Host, HostError, encode};
use crate::models::{OpState, QuestionState};
use crate::question_climb::{QUESTION_PREFIX, get_question, room_of};
use crate::store::get_operation;

pub(crate) async fn status<H: Host + ?Sized>(
    host: &H,
    mut request: BoxedRequestStatus,
) -> Result<BoxedRequestStatus, HostError> {
    let denied = || HostError::new("not_found", "No such request for this session.");
    let id = &request.id;
    let outcome = if id.starts_with(QUESTION_PREFIX) {
        let room_id = room_of(host, id).await?;
        let question = get_question(host, &room_id, id).await?;
        if question.session_id != request.session_id {
            return Err(denied());
        }
        match question.state {
            QuestionState::Pending => RequestOutcome::Pending,
            QuestionState::Answered => RequestOutcome::Answered {
                answer: question.answer,
            },
            QuestionState::Withdrawn => RequestOutcome::Withdrawn,
        }
    } else {
        let (_, op) = get_operation(host, id).await?;
        if op.actor.session_id() != Some(request.session_id.as_str()) {
            return Err(denied());
        }
        match op.state {
            OpState::Pending if is_expired(&op, host.now_ms()) => RequestOutcome::Expired,
            OpState::Approved if is_one_shot_tool_grant(&op) => {
                if is_expired(&op, host.now_ms()) {
                    RequestOutcome::Expired
                } else {
                    let message = format!(
                        "approved, call `{}` again with the same arguments",
                        op.tool_name
                    );
                    RequestOutcome::Approved {
                        tool_name: op.tool_name,
                        message,
                    }
                }
            }
            OpState::Pending | OpState::Approved | OpState::Running => RequestOutcome::Pending,
            OpState::Done => RequestOutcome::Allowed {
                result: encode(&op.result)?,
            },
            OpState::Failed => RequestOutcome::Failed {
                result: encode(&op.result)?,
            },
            OpState::Denied => RequestOutcome::Denied {
                reason: op.decision_reason,
            },
            OpState::Withdrawn => RequestOutcome::Withdrawn,
            OpState::Expired => RequestOutcome::Expired,
        }
    };
    request.outcome = Some(outcome);
    Ok(request)
}
