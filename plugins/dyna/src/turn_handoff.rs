use dyna_room::types::AttachmentRef;
use nacho_contracts::agent::{ResumeReq, RunTurnReq, TurnRes};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use serde_json::json;

use crate::host::{Host, HostError, call_json, call_void};
use crate::input_provenance::{self, ExpectedInput, InitialProvenance};
use crate::models::SteerItem;
use crate::profile;
use crate::{handoff_log, handoff_prepare};

pub(crate) enum WakeAction {
    Start {
        turn_id: String,
        prompt: String,
        direct_steers: Vec<SteerItem>,
        images: Vec<ImageAttachment>,
        attachments: Vec<AttachmentRef>,
        step_budget: Option<u32>,
        provenance: Option<InitialProvenance>,
    },
    Resume {
        turn_id: String,
        step_budget: Option<u32>,
    },
}
pub(crate) struct PreparedTurn {
    pub step_budget: Option<u32>,
    pub deferred_pre_dispatch: bool,
    request: Option<Result<(RunTurnReq, Option<ExpectedInput>), HostError>>,
}

pub(crate) async fn prepare_turn<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    action: WakeAction,
    has_box: bool,
) -> PreparedTurn {
    match action {
        WakeAction::Start {
            turn_id,
            prompt,
            images,
            attachments,
            step_budget,
            provenance,
            ..
        } => {
            let request = prepare_input(
                host,
                session_id,
                &turn_id,
                TurnInput {
                    prompt,
                    images,
                    attachments,
                    step_budget,
                    has_box,
                    provenance,
                },
            )
            .await;
            let deferred_pre_dispatch = request
                .as_ref()
                .is_err_and(|error| error.code == "account_switch");
            PreparedTurn {
                step_budget,
                deferred_pre_dispatch,
                request: Some(request),
            }
        }
        WakeAction::Resume { step_budget, .. } => PreparedTurn {
            step_budget,
            deferred_pre_dispatch: false,
            request: None,
        },
    }
}

impl PreparedTurn {
    pub(crate) async fn run<H: Host + ?Sized>(
        self,
        host: &H,
        session_id: &str,
    ) -> Result<TurnRes, HostError> {
        let Some(request) = self.request else {
            let req = ResumeReq {
                session_id: session_id.to_owned(),
                step_budget: self.step_budget,
            };
            return execute_resume_turn(host, &req).await;
        };
        let (request, expected) = request?;
        let result = execute_run_turn(host, &request).await;
        let _ = handoff_log::reconcile(host, session_id).await;
        if let Some(expected) = expected {
            input_provenance::record_if_matched(host, session_id, &expected).await;
        }
        result
    }
}

struct TurnInput {
    prompt: String,
    images: Vec<ImageAttachment>,
    attachments: Vec<AttachmentRef>,
    step_budget: Option<u32>,
    has_box: bool,
    provenance: Option<InitialProvenance>,
}

async fn prepare_input<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn_id: &str,
    input: TurnInput,
) -> Result<(RunTurnReq, Option<ExpectedInput>), HostError> {
    handoff_log::reconcile(host, session_id).await?;
    let mut model = profile::turn_model(host, session_id).await?;
    if let Some(binding) = model.api_binding.as_mut() {
        binding.codemode_only &= input.has_box;
    }
    model.acp_codemode_only &= input.has_box;
    let mut request = RunTurnReq {
        session_id: session_id.to_owned(),
        prompt: input.prompt,
        images: input.images,
        attachments: input.attachments,
        model_config: model.model_config.clone(),
        max_steps: dyna_session_contracts::UNBOUNDED_TURN_MAX_STEPS,
        step_budget: input.step_budget,
        supports_vision: model.supports_vision,
        context_window: model.context_window,
    };
    let prefix_bytes = match handoff_prepare::prepare(host, session_id, turn_id, model, &mut request)
        .await
    {
        Ok(prefix_bytes) => prefix_bytes,
        Err(error) => {
            let notice = AppendEventReq {
                session_id: session_id.to_owned(),
                kind: "error".to_owned(),
                payload: json!({"role":"system", "content": error.message}),
            };
            let _ = call_void(host, services::SESSION, "append_event", &notice).await;
            return Err(error);
        }
    };
    let expected = input
        .provenance
        .map(|initial| input_provenance::build_expected(initial, prefix_bytes, &request.prompt));
    Ok((request, expected))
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
