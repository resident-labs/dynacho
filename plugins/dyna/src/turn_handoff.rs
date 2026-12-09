use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dyna_room::types::AttachmentRef;
use dyna_session_contracts::{METHOD_VERIFY_STAGED_TURN, PROFILES_SERVICE, VerifyStagedTurnReq};
use nacho_contracts::agent::{ResumeReq, RunTurnReq, TurnRes};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use serde_json::json;

use crate::host::{Host, HostError, call_json, call_void};
use crate::input_provenance::{self, ExpectedInput, InitialProvenance};
use crate::models::SteerItem;
use crate::profile::TurnModel;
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
        model: Result<Box<TurnModel>, HostError>,
    },
    Resume {
        turn_id: String,
        step_budget: Option<u32>,
    },
}
pub(crate) struct StartMarker {
    session_id: String,
    room_turn_id: String,
    armed: AtomicBool,
}

impl StartMarker {
    pub(crate) fn new(session_id: &str, room_turn_id: &str) -> Arc<Self> {
        Arc::new(Self {
            session_id: session_id.to_owned(),
            room_turn_id: room_turn_id.to_owned(),
            armed: AtomicBool::new(true),
        })
    }
}

tokio::task_local! {
    pub(crate) static START_MARKER: Arc<StartMarker>;
}

pub(crate) fn take_start_marker(session_id: &str) -> Option<String> {
    START_MARKER
        .try_with(|marker| {
            (marker.session_id == session_id && marker.armed.swap(false, Ordering::AcqRel))
                .then(|| marker.room_turn_id.clone())
        })
        .ok()
        .flatten()
}

pub(crate) struct PreparedTurn {
    pub step_budget: Option<u32>,
    pub deferred_pre_dispatch: bool,
    room_turn_id: Option<String>,
    request: Option<Result<(RunTurnReq, Option<ExpectedInput>), HostError>>,
}

pub(crate) async fn prepare_turn<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    action: WakeAction,
) -> PreparedTurn {
    match action {
        WakeAction::Start {
            turn_id,
            prompt,
            images,
            attachments,
            step_budget,
            provenance,
            model,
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
                    provenance,
                    model,
                },
            )
            .await;
            let deferred_pre_dispatch = request
                .as_ref()
                .is_err_and(|error| error.code == "account_switch");
            PreparedTurn {
                step_budget,
                deferred_pre_dispatch,
                room_turn_id: Some(turn_id),
                request: Some(request),
            }
        }
        WakeAction::Resume { step_budget, .. } => PreparedTurn {
            step_budget,
            deferred_pre_dispatch: false,
            room_turn_id: None,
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
            verify_parked_staged_turn(host, session_id).await?;
            let req = ResumeReq {
                session_id: session_id.to_owned(),
                step_budget: self.step_budget,
                expected_runtime_id: None,
            };
            return execute_resume_turn(host, req).await;
        };
        let (request, expected) = request?;
        let result = execute_run_turn(host, request, self.room_turn_id.as_deref()).await;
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
    provenance: Option<InitialProvenance>,
    model: Result<Box<TurnModel>, HostError>,
}

async fn prepare_input<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn_id: &str,
    input: TurnInput,
) -> Result<(RunTurnReq, Option<ExpectedInput>), HostError> {
    handoff_log::reconcile(host, session_id).await?;
    let model = *input.model?;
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
        expected_runtime_id: None,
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
    mut req: RunTurnReq,
    room_turn_id: Option<&str>,
) -> Result<TurnRes, HostError> {
    let assignment = crate::runtime_route::resolve_session_assignment(host, &req.session_id).await?;
    req.expected_runtime_id = Some(assignment.runtime_id);
    let call = call_json::<_, _, TurnRes>(host, services::RUNTIMES, "run_turn", &req);
    match room_turn_id {
        Some(turn) => START_MARKER.scope(StartMarker::new(&req.session_id, turn), call).await,
        None => call.await,
    }
}

async fn verify_parked_staged_turn<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    let Some(cp) = crate::handoff_admission::checkpoint(host, session_id).await? else {
        return Ok(());
    };
    if cp.model_config.provider.trim() == PROFILES_SERVICE
        && cp.model_config.model.trim().starts_with("turn:")
    {
        call_void(
            host,
            PROFILES_SERVICE,
            METHOD_VERIFY_STAGED_TURN,
            &VerifyStagedTurnReq {
                session_id: session_id.to_owned(),
                model_config: cp.model_config,
            },
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn execute_resume_turn<H: Host + ?Sized>(
    host: &H,
    mut req: ResumeReq,
) -> Result<TurnRes, HostError> {
    let assignment = crate::runtime_route::resolve_session_assignment(host, &req.session_id).await?;
    req.expected_runtime_id = Some(assignment.runtime_id);
    call_json::<_, _, TurnRes>(host, services::RUNTIMES, "resume", &req).await
}
