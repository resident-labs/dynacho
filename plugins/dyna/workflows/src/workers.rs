use std::sync::Arc;

use dyna_room::types::TurnOutcome;
use dyna_workflows_core::{
    CancelFlag, MAX_STATE_BYTES, MAX_STEP_RESULT_BYTES, ScriptCall, ScriptReply, StepKind,
    StepState, StepUsage, WorkflowFeature, WorkflowRunRecord, WorkflowStepRecord,
    check_step_result_size, extract_json_candidates, normalize_lane, step_display_name,
    truncate_raw_text, truncate_step_detail, unwrap_structured_output_result,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::engine::WorkflowEngine;
use crate::host::Host;
use crate::integrations::{self, WorkerSessionSpec};
use crate::schema::validate_json_schema;
use crate::store::{self, WorkerBinding};

const MAX_SCHEMA_TURNS: usize = 3;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TurnSettledEvent {
    #[allow(dead_code)]
    pub room_id: String,
    pub session_id: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub turn_id: String,
    pub outcome: TurnOutcome,
    #[serde(default)]
    pub continuation_committed: bool,
    #[serde(default)]
    pub final_text: String,
    #[serde(default)]
    pub error: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub usage: StepUsage,
}

enum WorkerResult {
    Reply(ScriptReply),
    Stopped,
}

pub(crate) struct StepExecCtx {
    pub engine: Arc<WorkflowEngine>,
    pub host: Arc<dyn Host>,
    pub run_id: String,
    pub step_key: String,
    pub profile: String,
    pub cancel: CancelFlag,
    pub service_key: String,
}

pub(crate) async fn execute_agent_step(ctx: &StepExecCtx, call: &ScriptCall) -> ScriptReply {
    let Ok(Some(run_v)) = store::get_run(&*ctx.host, &ctx.run_id).await else {
        return fail_reply(&ctx.step_key, "workflow run not found", "");
    };
    let run = run_v;
    if ctx
        .engine
        .wait_while_paused(&*ctx.host, &ctx.run_id, &ctx.step_key, &ctx.cancel)
        .await
    {
        return fail_reply(&ctx.step_key, "workflow cancelled", "");
    }
    let Some(sem) = ctx.engine.worker_semaphore(&ctx.run_id) else {
        return fail_reply(&ctx.step_key, "workflow run is not active", "");
    };
    let Ok(_permit) = sem.acquire_owned().await else {
        return fail_reply(&ctx.step_key, "worker semaphore closed", "");
    };
    run_agent_with_permit(ctx, &run, call).await
}

pub(crate) async fn reattach_agent_step(
    ctx: StepExecCtx,
    run: WorkflowRunRecord,
    rec: WorkflowStepRecord,
) -> ScriptReply {
    let worker_id = rec.worker_session_id.clone();
    let mut rx = ctx.engine.register_worker_waiter(&worker_id);
    let result = collect_worker_result(&ctx, &run, &worker_id, None, &mut rx).await;
    finish_agent_step(&ctx, &run, &worker_id, rec, result).await
}

async fn run_agent_with_permit(
    ctx: &StepExecCtx,
    run: &WorkflowRunRecord,
    call: &ScriptCall,
) -> ScriptReply {
    let prompt = call.payload.as_str().unwrap_or_default().to_owned();
    let label = step_label(StepKind::Agent, call, &prompt);
    let worker_name = make_worker_name(&run.id, &ctx.step_key);
    let worker_id = match integrations::start_worker_session(
        &*ctx.host,
        WorkerSessionSpec {
            room_id: &run.room_id,
            name: &worker_name,
            parent_session_id: &run.session_id,
            profile: &ctx.profile,
            brief: &prompt,
        },
    )
    .await
    {
        Ok(id) => id,
        Err(err) => return fail_reply(&ctx.step_key, &err.message, ""),
    };
    let mut rx = ctx.engine.register_worker_waiter(&worker_id);
    let mut rec = new_step_record(ctx, run, call, StepKind::Agent, (&label, &prompt));
    rec.worker_session_id = worker_id.clone();
    let _ = store::put_step(&*ctx.host, &run.id, &rec).await;
    let _ = store::put_worker_binding(
        &*ctx.host,
        &worker_id,
        &WorkerBinding {
            run_id: run.id.clone(),
            step_key: ctx.step_key.clone(),
            room_id: run.room_id.clone(),
        },
    )
    .await;
    integrations::progress_workflow(&*ctx.host, &run.starter, &run.id).await;
    let schema = call.opts.get("schema").filter(|v| !v.is_null()).cloned();
    let result = collect_worker_result(ctx, run, &worker_id, schema.as_ref(), &mut rx).await;
    finish_agent_step(ctx, run, &worker_id, rec, result).await
}

async fn collect_worker_result(
    ctx: &StepExecCtx,
    run: &WorkflowRunRecord,
    worker_id: &str,
    schema: Option<&Value>,
    rx: &mut mpsc::UnboundedReceiver<TurnSettledEvent>,
) -> WorkerResult {
    let max_turns = if schema.is_some() {
        MAX_SCHEMA_TURNS
    } else {
        1
    };
    let mut last_raw = String::new();
    let mut last_err = String::new();
    for attempt in 1..=max_turns {
        let Some(settled) = wait_turn_settled(rx, &ctx.cancel).await else {
            return WorkerResult::Reply(fail_reply(&ctx.step_key, "workflow cancelled", &last_raw));
        };
        match settled.outcome {
            TurnOutcome::Stopped => return WorkerResult::Stopped,
            TurnOutcome::Failed => {
                let reason = if settled.error.is_empty() {
                    "worker turn failed"
                } else {
                    &settled.error
                };
                return WorkerResult::Reply(fail_reply(&ctx.step_key, reason, &settled.final_text));
            }
            TurnOutcome::Completed => {}
        }
        last_raw = settled.final_text.clone();
        match validate_worker_output(&settled.final_text, schema) {
            Ok(val) => return WorkerResult::Reply(ok_reply(val)),
            Err(err) => {
                last_err = err;
                if attempt < max_turns {
                    let nudge = format!(
                        "You ended without returning a valid JSON result matching the schema ({last_err}). Return only valid JSON matching the requested schema."
                    );
                    integrations::post_notice(&*ctx.host, &run.room_id, Some(worker_id), &nudge)
                        .await;
                }
            }
        }
    }
    WorkerResult::Reply(fail_reply(&ctx.step_key, &last_err, &last_raw))
}

async fn wait_turn_settled(
    rx: &mut mpsc::UnboundedReceiver<TurnSettledEvent>,
    cancel: &CancelFlag,
) -> Option<TurnSettledEvent> {
    loop {
        if cancel.is_cancelled() {
            return None;
        }
        tokio::select! {
            item = rx.recv() => match item {
                Some(event) if event.outcome == TurnOutcome::Failed && event.continuation_committed => {}
                _ => return item,
            },
            _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
        }
    }
}

fn validate_worker_output(final_text: &str, schema: Option<&Value>) -> Result<Value, String> {
    let Some(schema_val) = schema else {
        check_step_result_size(final_text.len())?;
        return Ok(Value::String(final_text.to_owned()));
    };
    let candidates = extract_json_candidates(final_text);
    if candidates.is_empty() {
        return Err("no JSON value found in worker response".to_owned());
    }
    let mut last_err = "worker output did not match schema".to_owned();
    for raw in candidates {
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        match unwrap_structured_output_result(&parsed, |v| validate_json_schema(schema_val, v)) {
            Ok(value) => {
                let encoded = serde_json::to_string(&value).unwrap_or_default();
                if encoded.len() > MAX_STEP_RESULT_BYTES {
                    return Err(format!("result exceeds {MAX_STEP_RESULT_BYTES} bytes"));
                }
                return Ok(value);
            }
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

async fn finish_agent_step(
    ctx: &StepExecCtx,
    run: &WorkflowRunRecord,
    worker_id: &str,
    mut rec: WorkflowStepRecord,
    result: WorkerResult,
) -> ScriptReply {
    ctx.engine.unregister_worker_waiter(worker_id);
    let _ = store::delete_worker_binding(&*ctx.host, worker_id).await;
    let _ = integrations::close_session(&*ctx.host, &run.room_id, worker_id).await;
    if let Ok(Some(latest)) = store::get_step(&*ctx.host, &run.id, &ctx.step_key).await {
        rec.tool_calls = latest.tool_calls;
        rec.usage = latest.usage;
        rec.last_activity_ms = latest.last_activity_ms;
    }
    let reply = match result {
        WorkerResult::Reply(reply) => {
            apply_reply_to_step(&mut rec, &reply, ctx.host.now_ms());
            reply
        }
        WorkerResult::Stopped => {
            let now = ctx.host.now_ms();
            rec.state = StepState::Stopped;
            rec.reason = "worker turn stopped".to_owned();
            rec.ended_at_ms = Some(now);
            rec.last_activity_ms = Some(now);
            fail_reply(&ctx.step_key, &rec.reason, "")
        }
    };
    let _ = store::put_step(&*ctx.host, &run.id, &rec).await;
    integrations::progress_workflow(&*ctx.host, &run.starter, &run.id).await;
    reply
}

pub(crate) async fn execute_post_step(ctx: &StepExecCtx, call: &ScriptCall) -> ScriptReply {
    let Ok(Some(run_v)) = store::get_run(&*ctx.host, &ctx.run_id).await else {
        return fail_reply(&ctx.step_key, "workflow run not found", "");
    };
    let run = run_v;
    if !ctx
        .engine
        .feature_allowed(&*ctx.host, &run.room_id, WorkflowFeature::Post)
        .await
    {
        return fail_reply(&ctx.step_key, "post() is disabled by room workflow settings", "");
    }
    let to = call.payload.get("to").and_then(Value::as_str).unwrap_or_default();
    let text = call.payload.get("text").and_then(Value::as_str).unwrap_or_default();
    if to != "parent" && to != run.starter {
        return fail_reply(&ctx.step_key, "post() may only target 'parent'", "");
    }
    let target = (!run.starter.is_empty()).then_some(run.starter.as_str());
    integrations::post_notice(&*ctx.host, &run.room_id, target, text).await;
    let label = step_label(StepKind::Post, call, text);
    let mut rec = new_step_record(ctx, &run, call, StepKind::Post, (&label, text));
    let reply = ok_reply(Value::Null);
    apply_reply_to_step(&mut rec, &reply, ctx.host.now_ms());
    let _ = store::put_step(&*ctx.host, &run.id, &rec).await;
    integrations::progress_workflow(&*ctx.host, &run.starter, &run.id).await;
    reply
}

pub(crate) async fn execute_state_step(ctx: &StepExecCtx, call: &ScriptCall) -> ScriptReply {
    let Ok(Some(run_v)) = store::get_run(&*ctx.host, &ctx.run_id).await else {
        return fail_reply(&ctx.step_key, "workflow run not found", "");
    };
    let run = run_v;
    if run.subscription_id.is_empty() {
        return fail_reply(&ctx.step_key, "state requires a workflow service subscription", "");
    }
    let key = if !ctx.service_key.is_empty() {
        ctx.service_key.as_str()
    } else if !run.key.is_empty() {
        run.key.as_str()
    } else {
        "default"
    };
    if call.op == "state_get" {
        return match integrations::sub_state_get(&*ctx.host, &run.subscription_id, key).await {
            Ok(val) => ok_reply(val),
            Err(err) => fail_reply(&ctx.step_key, &err.message, ""),
        };
    }
    let serialized = serde_json::to_string(&call.payload).unwrap_or_default();
    if serialized.len() > MAX_STATE_BYTES {
        return fail_reply(&ctx.step_key, "state value exceeds 64 KiB limit", "");
    }
    match integrations::sub_state_set(&*ctx.host, &run.subscription_id, key, call.payload.clone())
        .await
    {
        Ok(()) => ok_reply(Value::Null),
        Err(err) => fail_reply(&ctx.step_key, &err.message, ""),
    }
}

fn new_step_record(
    ctx: &StepExecCtx,
    run: &WorkflowRunRecord,
    call: &ScriptCall,
    kind: StepKind,
    text: (&str, &str),
) -> WorkflowStepRecord {
    let (label, detail) = text;
    let now = ctx.host.now_ms();
    WorkflowStepRecord {
        key: ctx.step_key.clone(),
        parent: call.parent.clone(),
        kind,
        name: label.to_owned(),
        phase: call.phase.clone(),
        lane: normalize_lane(&call.lane),
        profile: ctx.profile.clone(),
        detail: truncate_step_detail(detail).to_owned(),
        version: run.version,
        state: StepState::Running,
        worker_session_id: String::new(),
        result: String::new(),
        reason: String::new(),
        raw_text: String::new(),
        tool_calls: 0,
        usage: StepUsage::default(),
        started_at_ms: now,
        ended_at_ms: None,
        last_activity_ms: Some(now),
    }
}

fn apply_reply_to_step(rec: &mut WorkflowStepRecord, reply: &ScriptReply, now: i64) {
    rec.ended_at_ms = Some(now);
    rec.last_activity_ms = Some(now);
    if let Some(err) = &reply.error {
        rec.state = StepState::Failed;
        rec.reason = err.clone();
        if let Some(raw) = &reply.raw_text {
            rec.raw_text = truncate_raw_text(raw).to_owned();
        }
    } else {
        rec.state = StepState::Done;
        rec.result = reply
            .value
            .as_ref()
            .and_then(|v| serde_json::to_string(v).ok())
            .unwrap_or_else(|| "null".to_owned());
    }
}

fn step_label(kind: StepKind, call: &ScriptCall, fallback: &str) -> String {
    let explicit = call.opts.get("name").and_then(Value::as_str).unwrap_or("");
    step_display_name(kind, explicit, fallback)
}

fn make_worker_name(run_id: &str, step_key: &str) -> String {
    let r = store::short_run_suffix(run_id);
    let s: String = step_key.chars().take(8).collect();
    format!("w-{r}-{s}")
}

pub(crate) fn ok_reply(value: Value) -> ScriptReply {
    ScriptReply {
        value: Some(value),
        ..Default::default()
    }
}

pub(crate) fn fail_reply(step: &str, error: &str, raw_text: &str) -> ScriptReply {
    ScriptReply {
        value: None,
        error: Some(error.to_owned()),
        step: Some(step.to_owned()),
        raw_text: (!raw_text.is_empty()).then(|| truncate_raw_text(raw_text).to_owned()),
    }
}
