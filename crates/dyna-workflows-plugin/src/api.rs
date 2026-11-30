use std::sync::Arc;

use dyna_caller::CallerPolicy;
use dyna_room::types::Principal;
use dyna_workflows_core::{
    Lease, LinkEnvelope, NoopMasker, PauseState, RuleError, ServiceEventRow, ServiceKeyCount,
    ServiceRunState, StartContext, StepKind, StepState, WORKER_MEMORY_BYTES, WorkflowEffective,
    WorkflowFeature, WorkflowMergeRecord, WorkflowRunRecord, WorkflowSetting, WorkflowSettings,
    WorkflowState, WorkflowStepRecord, apply_pause_transition, check_can_manage_workflow,
    check_can_start, check_feature_allowed, check_profiles_allowed, check_reload_immutability,
    effective_worker_limit, enqueue_service_event, is_step_paused, mask_status_lines,
    mask_step_output, mask_step_summary, parse_meta, resolve_running_worker, service_key_counts,
    settings_changed, settings_over, validate_settings_change,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine::WorkflowEngine;
use crate::host::{Host, HostError, decode, encode};
use crate::integrations;
use crate::manifest::{ID, LINK_PLUGIN_ID, ROOMS_PLUGIN_ID, SERVICE, SUBS_PLUGIN_ID};
use crate::store;

const OWNER_PLUGINS: &[&str] = &["dyna.owner", "dyna.ui", ID];
const CONTROL_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", ROOMS_PLUGIN_ID, ID];
const READ_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", ROOMS_PLUGIN_ID, "dyna.context", ID];
const DEFAULT_BOX_MEMORY_BYTES: u64 = 4 * WORKER_MEMORY_BYTES;

pub(crate) struct CallMeta<'a> {
    pub caller: Option<&'a str>,
    pub service: &'a str,
    pub method: &'a str,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RunReq {
    pub room_id: String,
    pub script: String,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub actor_session: Option<String>,
    #[serde(default)]
    pub commit_sha: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub resume_of: String,
    #[serde(default)]
    pub subscription_id: String,
    #[serde(default)]
    pub key: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RunRes {
    pub run: WorkflowRunRecord,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct StatusReq {
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub room_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct StatusRes {
    pub run: WorkflowRunRecord,
    pub steps: Vec<WorkflowStepRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge: Option<WorkflowMergeRecord>,
    pub service_keys: Vec<ServiceKeyCount>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct StepReq {
    pub run_id: String,
    pub step_key: String,
    #[serde(default)]
    pub room_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct StepRes {
    pub step: WorkflowStepRecord,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ListReq {
    pub room_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RunListItem {
    pub run: WorkflowRunRecord,
    pub step_count: usize,
    pub running_steps: usize,
    pub failed_steps: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ListRes {
    pub runs: Vec<RunListItem>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ReloadReq {
    pub run_id: String,
    pub script: String,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SteerReq {
    pub run_id: String,
    pub step: String,
    pub text: String,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SteerRes {
    pub run_id: String,
    pub step_key: String,
    pub worker_session_id: String,
    pub steered: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PauseReq {
    pub run_id: String,
    #[serde(default)]
    pub step: Option<String>,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PauseRes {
    pub run_id: String,
    pub paused: bool,
    pub paused_steps: Vec<String>,
    pub released_steps: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SettingsGetReq {
    pub room_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SettingsGetRes {
    pub room: WorkflowSettings,
    pub global: WorkflowSettings,
    pub effective: WorkflowEffective,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SettingsSetReq {
    pub room_id: String,
    #[serde(default)]
    pub set: WorkflowSettings,
    #[serde(default)]
    pub clear: Vec<WorkflowSetting>,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DeliverPostReq {
    #[allow(dead_code)]
    pub room_id: String,
    pub session_id: String,
    pub text: String,
    #[serde(default)]
    pub handler_owner: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DeliverPostRes {
    pub delivered: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SubEventReq {
    pub subscription_id: String,
    #[allow(dead_code)]
    pub room_id: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub event: Value,
    #[serde(default)]
    pub latest: bool,
    #[serde(default)]
    pub deliver_owner: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SubLifecycleReq {
    pub subscription_id: String,
    #[allow(dead_code)]
    pub room_id: String,
    pub action: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub deliver_owner: String,
}

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow_methods(
            &[
                "run",
                "step",
                "reload",
                "steer",
                "pause",
                "unpause",
                "settings_get",
                "settings_set",
            ],
            CONTROL_CALLERS,
        )
        .allow_methods(&["status", "list"], READ_CALLERS)
        .allow("deliver_post", &[ROOMS_PLUGIN_ID])
        .allow_methods(
            &["on_subscription_event", "on_subscription_lifecycle"],
            &[SUBS_PLUGIN_ID],
        )
        .allow("link_workflow", &[LINK_PLUGIN_ID])
}

fn check_caller(caller: Option<&str>, method: &str) -> Result<(), HostError> {
    caller_policy()
        .check(caller, method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))
}

fn resolve_principal(
    caller: Option<&str>,
    actor_session: Option<&str>,
) -> Result<Principal, HostError> {
    if let Some(session) = actor_session.filter(|s| !s.is_empty()) {
        return Ok(Principal::session(session.to_owned()));
    }
    if caller.is_some_and(|c| OWNER_PLUGINS.contains(&c)) {
        return Ok(Principal::Owner);
    }
    Err(HostError::new(
        "forbidden",
        "actor_session is required for non-owner callers",
    ))
}

pub(crate) async fn dispatch(
    engine: &Arc<WorkflowEngine>,
    host: Arc<dyn Host>,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    if meta.service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {}.{}", meta.service, meta.method),
        ));
    }
    check_caller(meta.caller, meta.method)?;
    if meta.method == "link_workflow" {
        return handle_link(engine, host, decode(input)?).await;
    }
    dispatch_method(engine, host, meta.caller, meta.method, input).await
}

async fn dispatch_method(
    engine: &Arc<WorkflowEngine>,
    host: Arc<dyn Host>,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "run" => encode(&handle_run(engine, host, caller, decode(input)?).await?),
        "status" => encode(&handle_status(&*host, decode(input)?).await?),
        "step" => encode(&handle_step(&*host, decode(input)?).await?),
        "list" => encode(&handle_list(&*host, decode(input)?).await?),
        "reload" => encode(&handle_reload(engine, host, caller, decode(input)?).await?),
        "steer" => encode(&handle_steer(&*host, caller, decode(input)?).await?),
        "pause" => encode(&handle_pause(engine, &*host, caller, decode(input)?, true).await?),
        "unpause" => encode(&handle_pause(engine, &*host, caller, decode(input)?, false).await?),
        "settings_get" => encode(&handle_settings_get(&*host, decode(input)?).await?),
        "settings_set" => encode(&handle_settings_set(&*host, caller, decode(input)?).await?),
        "deliver_post" => encode(&handle_deliver_post(&*host, decode(input)?).await?),
        "on_subscription_event" => {
            handle_sub_event(engine, host, decode(input)?).await
        }
        "on_subscription_lifecycle" => {
            handle_sub_lifecycle(engine, &*host, decode(input)?).await
        }
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported method {method}"),
        )),
    }
}

async fn handle_link(
    engine: &Arc<WorkflowEngine>,
    host: Arc<dyn Host>,
    env: LinkEnvelope,
) -> Result<Value, HostError> {
    let mut obj = match env.payload {
        Value::Object(map) => map,
        _ => {
            return Err(HostError::new(
                "invalid_argument",
                "link_workflow payload must be a JSON object",
            ));
        }
    };
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| HostError::new("invalid_argument", "missing 'action' in link payload"))?
        .to_owned();
    obj.insert("room_id".to_owned(), Value::String(env.room_id));
    obj.insert("actor_session".to_owned(), Value::String(env.session_id));
    let payload = Value::Object(obj);
    match action.as_str() {
        "run" | "status" | "step" | "list" | "reload" | "steer" | "pause" | "unpause" => {
            dispatch_method(engine, host, Some(ROOMS_PLUGIN_ID), &action, payload).await
        }
        other => Err(HostError::new(
            "invalid_argument",
            format!("unsupported link_workflow action '{other}'"),
        )),
    }
}

async fn fail_started_run(
    host: &dyn Host,
    run: &dyna_workflows_core::WorkflowRunRecord,
    session_id: &str,
    err: &HostError,
) {
    let now = host.now_ms();
    let _ = store::update_run(host, &run.id, |r| {
        r.state = WorkflowState::Failed;
        r.error = err.message.clone();
        r.ended_at_ms = Some(now);
        Ok(())
    })
    .await;
    let _ = integrations::close_session(host, &run.room_id, session_id).await;
}

async fn handle_run(
    engine: &Arc<WorkflowEngine>,
    host: Arc<dyn Host>,
    caller: Option<&str>,
    req: RunReq,
) -> Result<RunRes, HostError> {
    let principal = resolve_principal(caller, req.actor_session.as_deref())?;
    let meta = parse_meta(&req.script).map_err(|err| HostError::new("invalid_meta", err.to_string()))?;
    let effective = load_effective_settings(&*host, &req.room_id).await?;
    let tree_info = integrations::load_room_tree(&*host, &req.room_id).await?;
    let start_ctx = build_start_context(&principal, &tree_info);
    check_can_start(&principal, &tree_info.tree, start_ctx, &effective).map_err(rule_err)?;
    check_profiles_allowed(&effective, &meta.profiles).map_err(rule_err)?;
    let (commit_sha, copied_steps) = resolve_resume(&*host, &req, &meta.repo, &effective).await?;
    let run_id = store::generate_id("wf")?;
    let run_name = format!("{}-{}", meta.name, store::short_run_suffix(&run_id));
    let starter = principal.session_id().unwrap_or_default().to_owned();
    let parent = (!starter.is_empty()).then_some(starter.as_str());
    let primary_profile = meta.profiles.first().map(String::as_str).unwrap_or_default();
    let mut run = build_new_run(
        NewRunIds {
            run_id: &run_id,
            session_id: "",
            starter: &starter,
            commit_sha,
        },
        &req,
        &meta,
        host.now_ms(),
    );
    run.lease.take(engine.owner(), host.now_ms());
    store::create_run(&*host, &run, effective.max_runs).await?;
    let session_id = match integrations::start_run_session(
        &*host,
        &req.room_id,
        &run_name,
        parent,
        primary_profile,
    )
    .await
    {
        Ok(id) => id,
        Err(err) => {
            let now = host.now_ms();
            let _ = store::update_run(&*host, &run.id, |r| {
                r.state = WorkflowState::Failed;
                r.error = err.message.clone();
                r.ended_at_ms = Some(now);
                Ok(())
            })
            .await;
            return Err(err);
        }
    };
    let run = register_started_run(&*host, &run, session_id, copied_steps, &starter).await?;
    let max_workers = effective_worker_limit(DEFAULT_BOX_MEMORY_BYTES, &effective) as usize;
    let boot_id = store::generate_id("boot")?;
    engine.start_run_task(host, run.clone(), max_workers, boot_id);
    Ok(RunRes { run })
}

async fn register_started_run(
    host: &dyn Host,
    run: &WorkflowRunRecord,
    session_id: String,
    copied_steps: Vec<WorkflowStepRecord>,
    starter: &str,
) -> Result<WorkflowRunRecord, HostError> {
    let attached = store::update_run(host, &run.id, |r| {
        r.session_id = session_id.clone();
        Ok(())
    })
    .await;
    let run = match attached {
        Ok(run) => run,
        Err(err) => {
            fail_started_run(host, run, &session_id, &err).await;
            return Err(err);
        }
    };
    if let Err(err) = store::put_session_index(host, &session_id, &run.id).await {
        fail_started_run(host, &run, &session_id, &err).await;
        return Err(err);
    }
    for step in copied_steps {
        if let Err(err) = store::put_step(host, &run.id, &step).await {
            fail_started_run(host, &run, &session_id, &err).await;
            return Err(err);
        }
    }
    integrations::hold_workflow(host, starter, &run.id, &run.name).await;
    Ok(run)
}

fn build_start_context(
    principal: &Principal,
    tree_info: &integrations::RoomTreeInfo,
) -> StartContext {
    let Some(sid) = principal.session_id() else {
        return StartContext::default();
    };
    let is_workflow_session = tree_info
        .sessions
        .get(sid)
        .is_some_and(|s| s.session.parent_only_messaging);
    let has_children = tree_info
        .sessions
        .values()
        .any(|s| s.session.parent.as_deref() == Some(sid));
    StartContext {
        is_workflow_session,
        has_children,
    }
}

async fn resolve_resume(
    host: &dyn Host,
    req: &RunReq,
    meta_repo: &str,
    effective: &WorkflowEffective,
) -> Result<(String, Vec<WorkflowStepRecord>), HostError> {
    if req.resume_of.is_empty() {
        return Ok((req.commit_sha.clone(), Vec::new()));
    }
    check_feature_allowed(effective, WorkflowFeature::Resume).map_err(rule_err)?;
    let target = store::get_run(host, &req.resume_of)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("resume run '{}' not found", req.resume_of)))?;
    if target.state == WorkflowState::Running {
        return Err(HostError::new("invalid_state", "cannot resume a running workflow"));
    }
    if target.room_id != req.room_id {
        return Err(HostError::new("forbidden", "resume target belongs to another room"));
    }
    if !target.repo.is_empty() && !meta_repo.is_empty() && target.repo != meta_repo {
        return Err(HostError::new("invalid_argument", "resume target has a different repo"));
    }
    let steps = store::list_run_steps(host, &target.id).await?;
    let copied = steps
        .into_iter()
        .filter(|s| s.state == StepState::Done && s.kind != StepKind::Workflow)
        .collect();
    let commit = if target.commit_sha.is_empty() {
        req.commit_sha.clone()
    } else {
        target.commit_sha
    };
    Ok((commit, copied))
}

struct NewRunIds<'a> {
    run_id: &'a str,
    session_id: &'a str,
    starter: &'a str,
    commit_sha: String,
}

fn build_new_run(
    ids: NewRunIds<'_>,
    req: &RunReq,
    meta: &dyna_workflows_core::WorkflowMeta,
    now_ms: i64,
) -> WorkflowRunRecord {
    let mut rec = WorkflowRunRecord {
        id: ids.run_id.to_owned(),
        room_id: req.room_id.clone(),
        session_id: ids.session_id.to_owned(),
        starter: ids.starter.to_owned(),
        subscription_id: req.subscription_id.clone(),
        key: req.key.clone(),
        name: meta.name.clone(),
        description: meta.description.clone(),
        script: req.script.clone(),
        args: req.args.clone(),
        profiles: meta.profiles.clone(),
        repo: meta.repo.clone(),
        commit_sha: ids.commit_sha,
        branch: req.branch.clone(),
        state: WorkflowState::Running,
        version: 1,
        resume_of: req.resume_of.clone(),
        started_at_ms: now_ms,
        ..Default::default()
    };
    if !req.subscription_id.is_empty() {
        rec.served.state = ServiceRunState::Starting;
    }
    rec
}

async fn handle_status(host: &dyn Host, req: StatusReq) -> Result<StatusRes, HostError> {
    let run_id = if !req.run_id.is_empty() {
        req.run_id
    } else if !req.session_id.is_empty() {
        store::get_run_by_session(host, &req.session_id)
            .await?
            .ok_or_else(|| HostError::new("not_found", "no workflow run for session"))?
    } else {
        return Err(HostError::new("invalid_argument", "run_id or session_id is required"));
    };
    let mut run = store::get_run(host, &run_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("workflow run '{run_id}' not found")))?;
    if let Some(ref expected_room) = req.room_id
        && !expected_room.is_empty()
        && run.room_id != *expected_room
    {
        return Err(HostError::new(
            "forbidden",
            "workflow run belongs to another room",
        ));
    }
    let masker = NoopMasker;
    run.status_lines = mask_status_lines(&run.status_lines, &masker);
    let mut steps = store::list_run_steps(host, &run_id).await?;
    for step in &mut steps {
        mask_step_summary(step, &masker);
    }
    let merge = store::get_merge(host, &run_id).await?;
    let service_keys = if run.subscription_id.is_empty() {
        Vec::new()
    } else {
        let q = store::get_service_queue(host, &run.subscription_id).await?;
        service_key_counts(&q.rows)
    };
    Ok(StatusRes {
        run,
        steps,
        merge,
        service_keys,
    })
}

async fn handle_step(host: &dyn Host, req: StepReq) -> Result<StepRes, HostError> {
    let run = store::get_run(host, &req.run_id)
        .await?
        .ok_or_else(|| {
            HostError::new("not_found", format!("workflow run '{}' not found", req.run_id))
        })?;
    if let Some(ref expected_room) = req.room_id
        && !expected_room.is_empty()
        && run.room_id != *expected_room
    {
        return Err(HostError::new(
            "forbidden",
            "workflow run belongs to another room",
        ));
    }
    let mut step = store::get_step(host, &req.run_id, &req.step_key)
        .await?
        .ok_or_else(|| HostError::new("not_found", "workflow step not found"))?;
    let (detail, result, raw_text) =
        mask_step_output(&step.detail, &step.result, &step.raw_text, &NoopMasker);
    step.detail = detail;
    step.result = result;
    step.raw_text = raw_text;
    Ok(StepRes { step })
}

async fn handle_list(host: &dyn Host, req: ListReq) -> Result<ListRes, HostError> {
    let ids = store::list_room_run_ids(host, &req.room_id).await?;
    let mut runs = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(run_v) = store::get_run(host, &id).await? else {
            continue;
        };
        let steps = store::list_run_steps(host, &id).await.unwrap_or_default();
        let running_steps = steps.iter().filter(|s| s.state == StepState::Running).count();
        let failed_steps = steps.iter().filter(|s| s.state == StepState::Failed).count();
        runs.push(RunListItem {
            run: run_v,
            step_count: steps.len(),
            running_steps,
            failed_steps,
        });
    }
    Ok(ListRes { runs })
}

async fn handle_reload(
    engine: &Arc<WorkflowEngine>,
    host: Arc<dyn Host>,
    caller: Option<&str>,
    req: ReloadReq,
) -> Result<RunRes, HostError> {
    let principal = resolve_principal(caller, req.actor_session.as_deref())?;
    let run = load_managed_run(&*host, &principal, &req.run_id).await?;
    if !run.subscription_id.is_empty() {
        return Err(HostError::new(
            "invalid_state",
            "workflow services are updated via their subscription, not reload",
        ));
    }
    let old_meta =
        parse_meta(&run.script).map_err(|err| HostError::new("invalid_meta", err.to_string()))?;
    let new_meta =
        parse_meta(&req.script).map_err(|err| HostError::new("invalid_meta", err.to_string()))?;
    check_reload_immutability(&old_meta, &run.repo, &new_meta, &new_meta.repo)
        .map_err(|err| HostError::new("invalid_reload", err.to_string()))?;
    let effective = load_effective_settings(&*host, &run.room_id).await?;
    check_profiles_allowed(&effective, &new_meta.profiles).map_err(rule_err)?;
    let updated = store::update_run(&*host, &run.id, |r| {
        r.version = r.version.saturating_add(1);
        r.script = req.script.clone();
        r.description = new_meta.description.clone();
        r.profiles = new_meta.profiles.clone();
        Ok(())
    })
    .await?;
    let max_workers = effective_worker_limit(DEFAULT_BOX_MEMORY_BYTES, &effective) as usize;
    engine.reload_run_task(host, updated.clone(), max_workers);
    Ok(RunRes { run: updated })
}

async fn handle_steer(
    host: &dyn Host,
    caller: Option<&str>,
    req: SteerReq,
) -> Result<SteerRes, HostError> {
    let principal = resolve_principal(caller, req.actor_session.as_deref())?;
    let run = load_managed_run(host, &principal, &req.run_id).await?;
    let steps = store::list_run_steps(host, &run.id).await?;
    let step_key = resolve_running_worker(&steps, &req.step).map_err(rule_err)?;
    let worker_id = steps
        .iter()
        .find(|s| s.key == step_key)
        .map(|s| s.worker_session_id.clone())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostError::new("not_found", "worker session not found"))?;
    integrations::steer_session(host, &run.room_id, &worker_id, &req.text).await?;
    Ok(SteerRes {
        run_id: run.id,
        step_key,
        worker_session_id: worker_id,
        steered: true,
    })
}

async fn handle_pause(
    engine: &Arc<WorkflowEngine>,
    host: &dyn Host,
    caller: Option<&str>,
    req: PauseReq,
    want_paused: bool,
) -> Result<PauseRes, HostError> {
    let principal = resolve_principal(caller, req.actor_session.as_deref())?;
    let run = load_managed_run(host, &principal, &req.run_id).await?;
    let steps = store::list_run_steps(host, &run.id).await?;
    let target_key = match req.step.as_deref().filter(|s| !s.is_empty()) {
        Some(step_name) => Some(resolve_running_worker(&steps, step_name).map_err(rule_err)?),
        None => None,
    };
    let updated = store::update_run(host, &run.id, |r| {
        let mut p = PauseState {
            paused: r.paused,
            paused_steps: r.paused_steps.clone(),
            released_steps: r.released_steps.clone(),
        };
        apply_pause_transition(&mut p, target_key.as_deref(), want_paused);
        r.paused = p.paused;
        r.paused_steps = p.paused_steps;
        r.released_steps = p.released_steps;
        Ok(())
    })
    .await?;
    let state = PauseState {
        paused: updated.paused,
        paused_steps: updated.paused_steps.clone(),
        released_steps: updated.released_steps.clone(),
    };
    for step in &steps {
        if step.kind == StepKind::Agent
            && step.state == StepState::Running
            && !step.worker_session_id.is_empty()
        {
            let paused = is_step_paused(&state, &step.key);
            let _ = integrations::set_session_paused(
                host,
                &updated.room_id,
                &step.worker_session_id,
                paused,
            )
            .await;
        }
    }
    engine.notify_pause_changed();
    Ok(PauseRes {
        run_id: updated.id,
        paused: updated.paused,
        paused_steps: updated.paused_steps,
        released_steps: updated.released_steps,
    })
}

async fn handle_settings_get(
    host: &dyn Host,
    req: SettingsGetReq,
) -> Result<SettingsGetRes, HostError> {
    let global = store::get_global_settings(host).await?;
    let room = store::get_room_settings(host, &req.room_id).await?;
    let base = settings_over(&global, &WorkflowEffective::default());
    let effective = settings_over(&room, &base);
    Ok(SettingsGetRes {
        room,
        global,
        effective,
    })
}

async fn handle_settings_set(
    host: &dyn Host,
    caller: Option<&str>,
    req: SettingsSetReq,
) -> Result<SettingsGetRes, HostError> {
    let principal = resolve_principal(caller, req.actor_session.as_deref())?;
    if let Principal::Session { ref session } = principal {
        let tree_info = integrations::load_room_tree(host, &req.room_id).await?;
        if tree_info.tree.root() != Some(session.as_str()) {
            return Err(HostError::new(
                "forbidden",
                "only the owner or room root may change workflow settings",
            ));
        }
    }
    validate_settings_change(&req.set, &req.clear, &[], &[]).map_err(rule_err)?;
    {
        let _hold = host.gate().hold().await;
        let current = store::get_room_settings(host, &req.room_id).await?;
        let next = settings_changed(&current, &req.set, &req.clear);
        store::put_room_settings(host, &req.room_id, &next).await?;
    }
    handle_settings_get(host, SettingsGetReq { room_id: req.room_id }).await
}

async fn handle_deliver_post(
    host: &dyn Host,
    req: DeliverPostReq,
) -> Result<DeliverPostRes, HostError> {
    if req.handler_owner.as_deref() != Some(ID) {
        return Err(HostError::new(
            "forbidden",
            "deliver_post requires handler_owner == 'dyna.workflows'",
        ));
    }
    let Some(run_id) = store::get_run_by_session(host, &req.session_id).await? else {
        return Ok(DeliverPostRes { delivered: false });
    };
    let Some(run_v) = store::get_run(host, &run_id).await? else {
        return Ok(DeliverPostRes { delivered: false });
    };
    if run_v.state != WorkflowState::Running {
        return Ok(DeliverPostRes { delivered: false });
    }
    let steps = store::list_run_steps(host, &run_id).await?;
    let mut delivered = false;
    for step in steps {
        if step.kind == StepKind::Agent
            && step.state == StepState::Running
            && !step.worker_session_id.is_empty()
            && integrations::steer_session(
                host,
                &run_v.room_id,
                &step.worker_session_id,
                &req.text,
            )
            .await
            .is_ok()
        {
            delivered = true;
        }
    }
    Ok(DeliverPostRes { delivered })
}

async fn handle_sub_event(
    engine: &Arc<WorkflowEngine>,
    host: Arc<dyn Host>,
    req: SubEventReq,
) -> Result<Value, HostError> {
    if req.deliver_owner != ID {
        return Err(HostError::new(
            "forbidden",
            "on_subscription_event requires deliver_owner == 'dyna.workflows'",
        ));
    }
    let now = host.now_ms();
    let key = if req.key.is_empty() {
        "default".to_owned()
    } else {
        req.key
    };
    let row_id = store::update_service_queue(&*host, &req.subscription_id, |q| {
        q.next_row_id = q.next_row_id.saturating_add(1);
        let id = q.next_row_id;
        let row = ServiceEventRow {
            row_id: id,
            key: key.clone(),
            event: req.event.clone(),
            attempts: 0,
            lease: Lease::default(),
            created_at_ms: now,
        };
        let _ = enqueue_service_event(&mut q.rows, row, req.latest);
        id
    })
    .await?;
    engine.pump_service_queue(host, &req.subscription_id).await;
    Ok(json!({ "enqueued": true, "row_id": row_id }))
}

async fn handle_sub_lifecycle(
    engine: &Arc<WorkflowEngine>,
    host: &dyn Host,
    req: SubLifecycleReq,
) -> Result<Value, HostError> {
    if req.deliver_owner != ID {
        return Err(HostError::new(
            "forbidden",
            "on_subscription_lifecycle requires deliver_owner == 'dyna.workflows'",
        ));
    }
    if (req.action == "remove" || !req.enabled)
        && let Some(run_id) = store::get_run_by_sub(host, &req.subscription_id).await?
    {
        engine.stop_run(host, &run_id, true).await?;
    }
    Ok(json!({ "handled": true }))
}

async fn load_managed_run(
    host: &dyn Host,
    principal: &Principal,
    run_id: &str,
) -> Result<WorkflowRunRecord, HostError> {
    let run = store::get_run(host, run_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("workflow run '{run_id}' not found")))?;
    let tree_info = integrations::load_room_tree(host, &run.room_id).await?;
    check_can_manage_workflow(&tree_info.tree, principal, &run).map_err(rule_err)?;
    Ok(run)
}

async fn load_effective_settings(
    host: &dyn Host,
    room_id: &str,
) -> Result<WorkflowEffective, HostError> {
    let global = store::get_global_settings(host).await?;
    let room = store::get_room_settings(host, room_id).await?;
    let base = settings_over(&global, &WorkflowEffective::default());
    Ok(settings_over(&room, &base))
}

fn rule_err(err: RuleError) -> HostError {
    let code = match err {
        RuleError::Forbidden(_) => "forbidden",
        RuleError::RunEnded { .. } => "run_ended",
        RuleError::RefusedBySetting { .. } => "refused_by_setting",
        RuleError::Invalid(_) => "invalid_argument",
        RuleError::NoRunningWorker | RuleError::AmbiguousOrUnknownWorker { .. } => {
            "invalid_worker"
        }
    };
    HostError::new(code, err.to_string())
}
