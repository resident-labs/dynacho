use dyna_room::types::AttachmentRef;
use nacho_contracts::agent::{ResumeReq, RunTurnReq, TurnRes};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::services;

use crate::handoff_log;
use crate::host::{Host, HostError, call_json};
use crate::profile::{self, TurnModel};

pub(crate) enum WakeAction {
    Start {
        turn_id: String,
        prompt: String,
        images: Vec<ImageAttachment>,
        attachments: Vec<AttachmentRef>,
        step_budget: Option<u32>,
    },
    Resume {
        turn_id: String,
        step_budget: Option<u32>,
    },
}
pub(crate) async fn run_initial_slice<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    action: WakeAction,
) -> (String, Option<u32>, Result<TurnRes, HostError>) {
    match action {
        WakeAction::Start {
            turn_id,
            prompt,
            images,
            attachments,
            step_budget,
        } => {
            let res = match prepared_model(host, session_id).await {
                Ok(model) => {
                    let req = RunTurnReq {
                        session_id: session_id.to_owned(),
                        prompt,
                        images,
                        attachments,
                        model_config: model.model_config,
                        max_steps: dyna_session_contracts::UNBOUNDED_TURN_MAX_STEPS,
                        step_budget,
                        supports_vision: model.supports_vision,
                        context_window: model.context_window,
                    };
                    let result = execute_run_turn(host, &req).await;
                    let _ = handoff_log::reconcile(host, session_id).await;
                    result
                }
                Err(err) => Err(err),
            };
            (turn_id, step_budget, res)
        }
        WakeAction::Resume {
            turn_id,
            step_budget,
        } => {
            let req = ResumeReq {
                session_id: session_id.to_owned(),
                step_budget,
            };
            let res = execute_resume_turn(host, &req).await;
            (turn_id, step_budget, res)
        }
    }
}

async fn prepared_model<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<TurnModel, HostError> {
    handoff_log::reconcile(host, session_id).await?;
    profile::turn_model(host, session_id).await
}

async fn execute_run_turn<H: Host + ?Sized>(
    host: &H,
    req: &RunTurnReq,
) -> Result<TurnRes, HostError> {
    match call_json::<_, _, TurnRes>(host, services::RUNTIMES, "run_turn", req).await {
        Ok(res) => Ok(res),
        Err(err) if err.code == "service_not_found" => {
            call_json::<_, _, TurnRes>(host, services::LOOP, "run_turn", req).await
        }
        Err(err) => Err(err),
    }
}

pub(crate) async fn execute_resume_turn<H: Host + ?Sized>(
    host: &H,
    req: &ResumeReq,
) -> Result<TurnRes, HostError> {
    match call_json::<_, _, TurnRes>(host, services::RUNTIMES, "resume", req).await {
        Ok(res) => Ok(res),
        Err(err) if err.code == "service_not_found" => {
            call_json::<_, _, TurnRes>(host, services::LOOP, "resume", req).await
        }
        Err(err) => Err(err),
    }
}
