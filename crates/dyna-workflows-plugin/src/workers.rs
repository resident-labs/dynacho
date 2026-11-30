use std::sync::Arc;

use dyna_workflows_core::{
    CancelFlag, MAX_COMMAND_OUTPUT_BYTES, MAX_STATE_BYTES, MAX_STEP_RESULT_BYTES, ScriptCall,
    ScriptReply, StepKind, StepState, StepUsage, WorkflowFeature, WorkflowMergeRecord,
    WorkflowRunRecord, WorkflowStepRecord, check_step_result_size, extract_json_candidates,
    normalize_lane, step_display_name, truncate_raw_text, truncate_step_detail,
    truncate_utf8_bytes, unwrap_structured_output_result,
};
use serde::Deserialize;
use serde_json::{Value, json};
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
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub final_text: String,
    #[serde(default)]
    pub error: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub usage: StepUsage,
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
    let run = run_v.value;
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
    let reply = collect_worker_result(&ctx, &run, &worker_id, None, &mut rx).await;
    finish_agent_step(&ctx, &run, &worker_id, rec, &reply).await;
    reply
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
    let reply = collect_worker_result(ctx, run, &worker_id, schema.as_ref(), &mut rx).await;
    finish_agent_step(ctx, run, &worker_id, rec, &reply).await;
    reply
}

async fn collect_worker_result(
    ctx: &StepExecCtx,
    run: &WorkflowRunRecord,
    worker_id: &str,
    schema: Option<&Value>,
    rx: &mut mpsc::UnboundedReceiver<TurnSettledEvent>,
) -> ScriptReply {
    let max_turns = if schema.is_some() { MAX_SCHEMA_TURNS } else { 1 };
    let mut last_raw = String::new();
    let mut last_err = String::new();
    for attempt in 1..=max_turns {
        let Some(settled) = wait_turn_settled(rx, &ctx.cancel).await else {
            return fail_reply(&ctx.step_key, "workflow cancelled", &last_raw);
        };
        if settled.outcome == "failed" {
            let reason = if settled.error.is_empty() {
                "worker turn failed".to_owned()
            } else {
                settled.error
            };
            return fail_reply(&ctx.step_key, &reason, &settled.final_text);
        }
        last_raw = settled.final_text.clone();
        match validate_worker_output(&settled.final_text, schema) {
            Ok(val) => return ok_reply(val),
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
    fail_reply(&ctx.step_key, &last_err, &last_raw)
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
            item = rx.recv() => return item,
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
    reply: &ScriptReply,
) {
    ctx.engine.unregister_worker_waiter(worker_id);
    let _ = store::delete_worker_binding(&*ctx.host, worker_id).await;
    let _ = integrations::close_session(&*ctx.host, &run.room_id, worker_id).await;
    if let Ok(Some(latest)) = store::get_step(&*ctx.host, &run.id, &ctx.step_key).await {
        rec.tool_calls = latest.value.tool_calls;
        rec.usage = latest.value.usage;
        rec.last_activity_ms = latest.value.last_activity_ms;
    }
    apply_reply_to_step(&mut rec, reply, ctx.host.now_ms());
    let _ = store::put_step(&*ctx.host, &run.id, &rec).await;
    integrations::progress_workflow(&*ctx.host, &run.starter, &run.id).await;
}

pub(crate) async fn execute_command_step(ctx: &StepExecCtx, call: &ScriptCall) -> ScriptReply {
    let Ok(Some(run_v)) = store::get_run(&*ctx.host, &ctx.run_id).await else {
        return fail_reply(&ctx.step_key, "workflow run not found", "");
    };
    let run = run_v.value;
    if !ctx
        .engine
        .feature_allowed(&*ctx.host, &run.room_id, WorkflowFeature::Run)
        .await
    {
        return fail_reply(&ctx.step_key, "run() is disabled by room workflow settings", "");
    }
    if ctx
        .engine
        .wait_while_paused(&*ctx.host, &ctx.run_id, &ctx.step_key, &ctx.cancel)
        .await
    {
        return fail_reply(&ctx.step_key, "workflow cancelled", "");
    }
    let Some(lock) = ctx.engine.build_lock(&ctx.run_id) else {
        return fail_reply(&ctx.step_key, "workflow run is not active", "");
    };
    let _guard = lock.lock().await;
    let cmd = command_text(&call.payload);
    let cwd = call.opts.get("cwd").and_then(Value::as_str);
    let label = step_label(StepKind::Command, call, &cmd);
    let mut rec = new_step_record(ctx, &run, call, StepKind::Command, (&label, &cmd));
    let _ = store::put_step(&*ctx.host, &run.id, &rec).await;
    let reply = run_shell_command(&*ctx.host, &run.session_id, &ctx.step_key, &cmd, cwd).await;
    apply_reply_to_step(&mut rec, &reply, ctx.host.now_ms());
    let _ = store::put_step(&*ctx.host, &run.id, &rec).await;
    integrations::progress_workflow(&*ctx.host, &run.starter, &run.id).await;
    reply
}

async fn run_shell_command(
    host: &dyn Host,
    session_id: &str,
    step_key: &str,
    cmd: &str,
    cwd: Option<&str>,
) -> ScriptReply {
    match integrations::exec_workspace_command(host, session_id, cmd, cwd).await {
        Ok(out) => {
            let stdout = truncate_utf8_bytes(&out.stdout, MAX_COMMAND_OUTPUT_BYTES).to_owned();
            let stderr = truncate_utf8_bytes(&out.stderr, MAX_COMMAND_OUTPUT_BYTES).to_owned();
            if out.exit_code == 0 {
                ok_reply(json!({ "exitCode": out.exit_code, "stdout": stdout, "stderr": stderr }))
            } else {
                let reason = format!("command exited with code {}", out.exit_code);
                fail_reply(step_key, &reason, &stderr)
            }
        }
        Err(err) => fail_reply(step_key, &err.message, ""),
    }
}

pub(crate) async fn execute_merge_step(ctx: &StepExecCtx, call: &ScriptCall) -> ScriptReply {
    let Ok(Some(run_v)) = store::get_run(&*ctx.host, &ctx.run_id).await else {
        return fail_reply(&ctx.step_key, "workflow run not found", "");
    };
    let run = run_v.value;
    if !ctx
        .engine
        .feature_allowed(&*ctx.host, &run.room_id, WorkflowFeature::Merge)
        .await
    {
        return fail_reply(&ctx.step_key, "merge() is disabled by room workflow settings", "");
    }
    let branch = call
        .opts
        .get("branch")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}-merge", run.name));
    if !is_safe_git_ref(&branch) {
        return fail_reply(&ctx.step_key, &format!("invalid merge branch '{branch}'"), "");
    }
    if ctx
        .engine
        .wait_while_paused(&*ctx.host, &ctx.run_id, &ctx.step_key, &ctx.cancel)
        .await
    {
        return fail_reply(&ctx.step_key, "workflow cancelled", "");
    }
    let Some(lock) = ctx.engine.build_lock(&ctx.run_id) else {
        return fail_reply(&ctx.step_key, "workflow run is not active", "");
    };
    let _guard = lock.lock().await;
    run_merge_locked(ctx, &run, call, &branch).await
}

async fn run_merge_locked(
    ctx: &StepExecCtx,
    run: &WorkflowRunRecord,
    call: &ScriptCall,
    branch: &str,
) -> ScriptReply {
    let cmd = format!("git merge --no-edit -- {branch}");
    let label = step_label(StepKind::Command, call, &format!("merge {branch}"));
    let mut rec = new_step_record(ctx, run, call, StepKind::Command, (&label, &cmd));
    let _ = store::put_step(&*ctx.host, &run.id, &rec).await;
    let now = ctx.host.now_ms();
    let reply = match integrations::exec_workspace_command(&*ctx.host, &run.session_id, &cmd, None)
        .await
    {
        Ok(out) if out.exit_code == 0 => {
            let commit = out.stdout.trim().to_owned();
            let merge_rec = WorkflowMergeRecord {
                branch: branch.to_owned(),
                commit: commit.clone(),
                merged: Vec::new(),
                conflicts: Vec::new(),
                at_ms: now,
            };
            let _ = store::put_merge(&*ctx.host, &run.id, &merge_rec).await;
            ok_reply(json!({ "branch": branch, "commit": commit, "merged": [], "conflicts": [] }))
        }
        Ok(out) => fail_reply(&ctx.step_key, &format!("merge failed: {}", out.stderr), &out.stderr),
        Err(err) => fail_reply(&ctx.step_key, &err.message, ""),
    };
    apply_reply_to_step(&mut rec, &reply, ctx.host.now_ms());
    let _ = store::put_step(&*ctx.host, &run.id, &rec).await;
    integrations::progress_workflow(&*ctx.host, &run.starter, &run.id).await;
    reply
}

pub(crate) fn is_safe_git_ref(branch: &str) -> bool {
    if branch.is_empty()
        || branch.len() > 128
        || branch.starts_with('-')
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.ends_with('.')
        || branch.contains("..")
        || branch.contains("@{")
        || branch.contains("//")
    {
        return false;
    }
    branch
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

pub(crate) async fn execute_post_step(ctx: &StepExecCtx, call: &ScriptCall) -> ScriptReply {
    let Ok(Some(run_v)) = store::get_run(&*ctx.host, &ctx.run_id).await else {
        return fail_reply(&ctx.step_key, "workflow run not found", "");
    };
    let run = run_v.value;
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
    let run = run_v.value;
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

fn command_text(payload: &Value) -> String {
    if let Some(s) = payload.as_str() {
        return s.to_owned();
    }
    if let Some(arr) = payload.as_array() {
        return arr
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
    }
    payload.to_string()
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
