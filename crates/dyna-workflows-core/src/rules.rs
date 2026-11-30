use std::collections::{BTreeMap, BTreeSet};

use dyna_room::tree::Tree;
use dyna_room::types::Principal;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::models::{
    DEFAULT_WORKFLOW_TIMEOUT_SECS, MAX_WORKFLOW_COUNT, MAX_WORKFLOW_TIMEOUT_SECS,
    MIN_WORKFLOW_COUNT, MIN_WORKFLOW_TIMEOUT_SECS, SERVICE_BACKOFF_SECS, SERVICE_MAX_HANDOVERS,
    STEP_BRANCH_RETENTION_MS, ServiceEventRow, ServiceKeyCount, StepKind, StepState,
    WORKER_MEMORY_BYTES, WorkflowEffective, WorkflowFeature, WorkflowRunRecord, WorkflowSetting,
    WorkflowSettings, WorkflowStarters, WorkflowState, WorkflowStepRecord,
};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RuleError {
    #[error(
        "run {run_id} has ended ({}); workflow status shows its result, and workflow run with resume starts a new one from it",
        state.as_str()
    )]
    RunEnded {
        run_id: String,
        state: WorkflowState,
    },
    #[error("{0}")]
    Forbidden(String),
    #[error("{message} (workflow setting {})", setting.as_str())]
    RefusedBySetting {
        setting: WorkflowSetting,
        message: String,
    },
    #[error("{0}")]
    Invalid(String),
    #[error("no worker is running in that run")]
    NoRunningWorker,
    #[error("step must name one running worker; running workers: {}", running.join(", "))]
    AmbiguousOrUnknownWorker { running: Vec<String> },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StartContext {
    pub is_workflow_session: bool,
    pub has_children: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseState {
    pub paused: bool,
    #[serde(default)]
    pub paused_steps: Vec<String>,
    #[serde(default)]
    pub released_steps: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueOutcome {
    Appended,
    Replaced { previous_row_id: i64 },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimOutcome {
    pub claimed: Vec<ServiceEventRow>,
    pub poisoned: Vec<ServiceEventRow>,
    pub retry_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepBranchCandidate {
    pub room_id: String,
    pub repo: String,
    pub branch: String,
    pub commit: String,
    pub run_state: WorkflowState,
    pub run_ended_at_ms: Option<i64>,
    pub step_key: String,
    pub step_kind: StepKind,
    pub session_branch: String,
    pub unpublished: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredStepBranch {
    pub room_id: String,
    pub repo: String,
    pub branch: String,
    pub commit: String,
}

#[derive(Debug, Clone)]
pub struct StepBranchExpiryInput<'a> {
    pub candidates: &'a [StepBranchCandidate],
    pub session_branches: &'a [(String, String)],
    pub open_pr_heads: &'a [(String, String)],
    pub expiry_enabled_repos: &'a [(String, String)],
    pub now_ms: i64,
}

pub fn can_manage_workflow(tree: &Tree, caller: &Principal, run_session: &str) -> bool {
    tree.can_manage(caller, run_session)
}

pub fn check_can_manage_workflow(
    tree: &Tree,
    caller: &Principal,
    run: &WorkflowRunRecord,
) -> Result<(), RuleError> {
    if run.state != WorkflowState::Running {
        return Err(RuleError::RunEnded {
            run_id: run.id.clone(),
            state: run.state,
        });
    }
    if !can_manage_workflow(tree, caller, &run.session_id) {
        return Err(RuleError::Forbidden(
            "only the owner, the session that started a workflow or a session above it manages it"
                .to_owned(),
        ));
    }
    Ok(())
}

pub fn resolve_running_worker(
    steps: &[WorkflowStepRecord],
    step: &str,
) -> Result<String, RuleError> {
    let mut labels = Vec::new();
    let mut matches = Vec::new();
    for worker in steps {
        if worker.kind != StepKind::Agent || worker.state != StepState::Running {
            continue;
        }
        labels.push(format!("{} ({})", worker.name, worker.key));
        if !step.is_empty() && (worker.name == step || worker.key.starts_with(step)) {
            matches.push(worker.key.clone());
        }
    }
    if labels.is_empty() {
        return Err(RuleError::NoRunningWorker);
    }
    if matches.len() != 1 {
        return Err(RuleError::AmbiguousOrUnknownWorker { running: labels });
    }
    Ok(matches.swap_remove(0))
}

pub fn settings_over(
    settings: &WorkflowSettings,
    base: &WorkflowEffective,
) -> WorkflowEffective {
    let mut out = base.clone();
    if let Some(start) = settings.start {
        out.start = start;
    }
    if let Some(max_runs) = settings.max_runs {
        out.max_runs = max_runs;
    }
    if let Some(max_workers) = settings.max_workers {
        out.max_workers = max_workers;
    }
    if !settings.profiles.is_empty() {
        out.profiles = settings.profiles.clone();
    }
    if let Some(ref size) = settings.size
        && !size.is_empty()
    {
        out.size = size.clone();
    }
    if let Some(timeout) = settings.timeout {
        out.timeout = timeout;
    }
    apply_feature_overrides(settings, &mut out);
    out
}

fn apply_feature_overrides(settings: &WorkflowSettings, target: &mut WorkflowEffective) {
    let pairs = [
        (WorkflowFeature::Worktree, settings.worktree),
        (WorkflowFeature::Merge, settings.merge),
        (WorkflowFeature::Run, settings.run),
        (WorkflowFeature::Workflow, settings.workflow),
        (WorkflowFeature::Post, settings.post),
        (WorkflowFeature::Resume, settings.resume),
    ];
    for (feature, value) in pairs {
        if let Some(on) = value {
            target.set_feature(feature, on);
        }
    }
}

pub fn settings_named(settings: &WorkflowSettings) -> Vec<WorkflowSetting> {
    let checks = [
        (WorkflowSetting::Start, settings.start.is_some()),
        (WorkflowSetting::MaxRuns, settings.max_runs.is_some()),
        (WorkflowSetting::MaxWorkers, settings.max_workers.is_some()),
        (WorkflowSetting::Profiles, !settings.profiles.is_empty()),
        (
            WorkflowSetting::Size,
            settings.size.as_deref().is_some_and(|s| !s.is_empty()),
        ),
        (WorkflowSetting::Timeout, settings.timeout.is_some()),
        (WorkflowSetting::Worktree, settings.worktree.is_some()),
        (WorkflowSetting::Merge, settings.merge.is_some()),
        (WorkflowSetting::Run, settings.run.is_some()),
        (WorkflowSetting::Workflow, settings.workflow.is_some()),
        (WorkflowSetting::Post, settings.post.is_some()),
        (WorkflowSetting::Resume, settings.resume.is_some()),
    ];
    checks
        .into_iter()
        .filter_map(|(setting, is_set)| is_set.then_some(setting))
        .collect()
}

pub fn settings_changed(
    current: &WorkflowSettings,
    change: &WorkflowSettings,
    clear: &[WorkflowSetting],
) -> WorkflowSettings {
    let mut next = current.clone();
    apply_settings_patch(&mut next, change);
    for setting in clear {
        clear_one_setting(&mut next, *setting);
    }
    next
}

fn apply_settings_patch(target: &mut WorkflowSettings, change: &WorkflowSettings) {
    if change.start.is_some() {
        target.start = change.start;
    }
    if change.max_runs.is_some() {
        target.max_runs = change.max_runs;
    }
    if change.max_workers.is_some() {
        target.max_workers = change.max_workers;
    }
    if !change.profiles.is_empty() {
        target.profiles = change.profiles.clone();
    }
    if change.size.as_deref().is_some_and(|s| !s.is_empty()) {
        target.size = change.size.clone();
    }
    if change.timeout.is_some() {
        target.timeout = change.timeout;
    }
    if change.worktree.is_some() {
        target.worktree = change.worktree;
    }
    if change.merge.is_some() {
        target.merge = change.merge;
    }
    if change.run.is_some() {
        target.run = change.run;
    }
    if change.workflow.is_some() {
        target.workflow = change.workflow;
    }
    if change.post.is_some() {
        target.post = change.post;
    }
    if change.resume.is_some() {
        target.resume = change.resume;
    }
}

fn clear_one_setting(target: &mut WorkflowSettings, setting: WorkflowSetting) {
    match setting {
        WorkflowSetting::Start => target.start = None,
        WorkflowSetting::MaxRuns => target.max_runs = None,
        WorkflowSetting::MaxWorkers => target.max_workers = None,
        WorkflowSetting::Profiles => target.profiles.clear(),
        WorkflowSetting::Size => target.size = None,
        WorkflowSetting::Timeout => target.timeout = None,
        WorkflowSetting::Worktree => target.worktree = None,
        WorkflowSetting::Merge => target.merge = None,
        WorkflowSetting::Run => target.run = None,
        WorkflowSetting::Workflow => target.workflow = None,
        WorkflowSetting::Post => target.post = None,
        WorkflowSetting::Resume => target.resume = None,
    }
}

pub fn validate_settings_change(
    set: &WorkflowSettings,
    clear: &[WorkflowSetting],
    known_sizes: &[&str],
    known_profiles: &[&str],
) -> Result<(), RuleError> {
    let named = settings_named(set);
    if named.is_empty() && clear.is_empty() {
        return Err(RuleError::Invalid(
            "set or clear at least one setting".to_owned(),
        ));
    }
    for setting in clear {
        if named.contains(setting) {
            return Err(RuleError::Invalid(format!(
                "{} is both set and cleared",
                setting.as_str()
            )));
        }
    }
    validate_settings_bounds(set, known_sizes, known_profiles)
}

fn validate_settings_bounds(
    set: &WorkflowSettings,
    known_sizes: &[&str],
    known_profiles: &[&str],
) -> Result<(), RuleError> {
    for (setting, value) in [
        (WorkflowSetting::MaxRuns, set.max_runs),
        (WorkflowSetting::MaxWorkers, set.max_workers),
    ] {
        if let Some(count) = value
            && !(MIN_WORKFLOW_COUNT..=MAX_WORKFLOW_COUNT).contains(&count)
        {
            return Err(RuleError::Invalid(format!(
                "{} is 0 for no limit, or a count up to {MAX_WORKFLOW_COUNT}",
                setting.as_str()
            )));
        }
    }
    if let Some(timeout) = set.timeout
        && !(MIN_WORKFLOW_TIMEOUT_SECS..=MAX_WORKFLOW_TIMEOUT_SECS).contains(&timeout)
    {
        return Err(RuleError::Invalid(format!(
            "timeout is a number of seconds, from {MIN_WORKFLOW_TIMEOUT_SECS} to {MAX_WORKFLOW_TIMEOUT_SECS}"
        )));
    }
    if let Some(ref size) = set.size
        && !size.is_empty()
        && !known_sizes.is_empty()
        && !known_sizes.contains(&size.as_str())
    {
        return Err(RuleError::Invalid(format!(
            "size {size:?} is not a box size"
        )));
    }
    if !known_profiles.is_empty() {
        for profile in &set.profiles {
            if !known_profiles.contains(&profile.as_str()) {
                return Err(RuleError::Invalid(format!("unknown profile {profile}")));
            }
        }
    }
    Ok(())
}

pub fn check_can_start(
    caller: &Principal,
    tree: &Tree,
    ctx: StartContext,
    effective: &WorkflowEffective,
) -> Result<(), RuleError> {
    let Principal::Session { session } = caller else {
        return Ok(());
    };
    if ctx.is_workflow_session {
        return Err(RuleError::Forbidden(
            "a workflow worker starts no workers of its own; a script runs another script with workflow()"
                .to_owned(),
        ));
    }
    let is_root = tree.root() == Some(session.as_str());
    match effective.start {
        WorkflowStarters::Any => Ok(()),
        WorkflowStarters::Root if is_root => Ok(()),
        WorkflowStarters::Root => Err(RuleError::RefusedBySetting {
            setting: WorkflowSetting::Start,
            message: "workflows are started by the room's root only".to_owned(),
        }),
        WorkflowStarters::Leads if is_root || ctx.has_children => Ok(()),
        WorkflowStarters::Leads => Err(RuleError::RefusedBySetting {
            setting: WorkflowSetting::Start,
            message:
                "workflows are started by the room's root and by sessions that have started a child"
                    .to_owned(),
        }),
        WorkflowStarters::Off => Err(RuleError::RefusedBySetting {
            setting: WorkflowSetting::Start,
            message: "no session starts a workflow in this room; the owner does".to_owned(),
        }),
    }
}

pub fn check_profiles_allowed(
    effective: &WorkflowEffective,
    profiles: &[String],
) -> Result<(), RuleError> {
    if effective.profiles.is_empty() {
        return Ok(());
    }
    for name in profiles {
        if !effective.profiles.iter().any(|allowed| allowed == name) {
            return Err(RuleError::RefusedBySetting {
                setting: WorkflowSetting::Profiles,
                message: format!(
                    "profile {name} is not among the profiles this room's workflows may use: {:?}",
                    effective.profiles
                ),
            });
        }
    }
    Ok(())
}

pub fn check_feature_allowed(
    effective: &WorkflowEffective,
    feature: WorkflowFeature,
) -> Result<(), RuleError> {
    if effective.allows(feature) {
        return Ok(());
    }
    let message = if feature == WorkflowFeature::Resume {
        "starting a run with resume is turned off in this room".to_owned()
    } else {
        format!("{} is turned off in this room's workflows", feature.as_str())
    };
    Err(RuleError::RefusedBySetting {
        setting: feature.as_setting(),
        message,
    })
}

pub fn effective_worker_limit(memory_bytes: u64, effective: &WorkflowEffective) -> u32 {
    let by_mem = (memory_bytes / WORKER_MEMORY_BYTES).max(1);
    let capped_u64 = if effective.max_workers > 0 {
        by_mem.min(u64::from(effective.max_workers))
    } else {
        by_mem
    };
    u32::try_from(capped_u64).unwrap_or(u32::MAX)
}

pub fn effective_timeout_secs(requested: Option<u32>, effective: &WorkflowEffective) -> u32 {
    if let Some(secs) = requested.filter(|&s| s > 0) {
        return secs;
    }
    if effective.timeout > 0 {
        effective.timeout
    } else {
        DEFAULT_WORKFLOW_TIMEOUT_SECS
    }
}

pub fn render_workflow_context_section(effective: &WorkflowEffective) -> Option<String> {
    let mut lines = Vec::new();
    match effective.start {
        WorkflowStarters::Any => {}
        WorkflowStarters::Leads => lines.push(
            "Workflows: started by leads (root and sessions that have started a child)".to_owned(),
        ),
        WorkflowStarters::Root => lines.push("Workflows: started by root only".to_owned()),
        WorkflowStarters::Off => lines.push("Workflows: no session starts one".to_owned()),
    }
    let off: Vec<&str> = WorkflowFeature::ALL
        .into_iter()
        .filter(|f| !effective.allows(*f))
        .map(feature_display_name)
        .collect();
    if !off.is_empty() {
        lines.push(format!("Off: {}", off.join(", ")));
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

const fn feature_display_name(feature: WorkflowFeature) -> &'static str {
    match feature {
        WorkflowFeature::Worktree => "worktree",
        WorkflowFeature::Merge => "merge()",
        WorkflowFeature::Run => "run()",
        WorkflowFeature::Workflow => "workflow()",
        WorkflowFeature::Post => "post()",
        WorkflowFeature::Resume => "resume",
    }
}

pub fn is_step_paused(state: &PauseState, step_key: &str) -> bool {
    let run_holds = state.paused && !state.released_steps.iter().any(|k| k == step_key);
    run_holds || state.paused_steps.iter().any(|k| k == step_key)
}

pub fn apply_pause_transition(state: &mut PauseState, step: Option<&str>, want_paused: bool) {
    let Some(key) = step.filter(|s| !s.is_empty()) else {
        state.paused = want_paused;
        state.released_steps.clear();
        return;
    };
    if want_paused {
        state.released_steps.retain(|k| k != key);
        if !state.paused && !state.paused_steps.iter().any(|k| k == key) {
            state.paused_steps.push(key.to_owned());
        }
    } else {
        state.paused_steps.retain(|k| k != key);
        if state.paused && !state.released_steps.iter().any(|k| k == key) {
            state.released_steps.push(key.to_owned());
        }
    }
}

pub fn enqueue_service_event(
    queue: &mut Vec<ServiceEventRow>,
    row: ServiceEventRow,
    latest: bool,
) -> EnqueueOutcome {
    if latest
        && let Some(existing) = queue
            .iter_mut()
            .find(|item| item.key == row.key && !item.lease.is_claimed())
    {
        let previous_row_id = existing.row_id;
        *existing = row;
        return EnqueueOutcome::Replaced { previous_row_id };
    }
    queue.push(row);
    EnqueueOutcome::Appended
}

#[derive(Debug, Clone, Copy)]
pub struct ClaimRequest<'a> {
    pub owner: &'a str,
    pub now_ms: i64,
    pub limit: usize,
}

pub fn claim_service_events(
    queue: &mut Vec<ServiceEventRow>,
    req: &ClaimRequest<'_>,
) -> ClaimOutcome {
    let mut outcome = ClaimOutcome::default();
    let mut active_keys: BTreeSet<String> = queue
        .iter()
        .filter(|row| row.lease.is_live(req.now_ms))
        .map(|row| row.key.clone())
        .collect();
    let poisoned_ids = redeliver_expired(queue, req, &mut active_keys, &mut outcome);
    if !poisoned_ids.is_empty() {
        queue.retain(|row| !poisoned_ids.contains(&row.row_id));
    }
    for row in queue.iter_mut() {
        if outcome.claimed.len() >= req.limit {
            break;
        }
        if !row.lease.is_claimed() && active_keys.insert(row.key.clone()) {
            row.attempts = 1;
            row.lease.take(req.owner, req.now_ms);
            outcome.claimed.push(row.clone());
        }
    }
    outcome.retry_at_ms = queue
        .iter()
        .filter(|row| row.lease.is_live(req.now_ms) && row.lease.claimed_by != req.owner)
        .map(|row| row.lease.lease_until_ms)
        .min();
    outcome
}

fn redeliver_expired(
    queue: &mut [ServiceEventRow],
    req: &ClaimRequest<'_>,
    active_keys: &mut BTreeSet<String>,
    outcome: &mut ClaimOutcome,
) -> Vec<i64> {
    let mut poisoned_ids = Vec::new();
    for row in queue.iter_mut() {
        if !row.lease.is_claimed() || row.lease.is_live(req.now_ms) {
            continue;
        }
        if row.attempts >= SERVICE_MAX_HANDOVERS {
            poisoned_ids.push(row.row_id);
            outcome.poisoned.push(row.clone());
            continue;
        }
        if outcome.claimed.len() < req.limit && active_keys.insert(row.key.clone()) {
            row.attempts += 1;
            row.lease.take(req.owner, req.now_ms);
            outcome.claimed.push(row.clone());
        }
    }
    poisoned_ids
}

pub fn renew_service_lease(
    queue: &mut [ServiceEventRow],
    row_id: i64,
    owner: &str,
    now_ms: i64,
) -> bool {
    queue
        .iter_mut()
        .find(|row| row.row_id == row_id)
        .is_some_and(|row| row.lease.renew(owner, now_ms))
}

pub fn ack_service_event(
    queue: &mut Vec<ServiceEventRow>,
    row_id: i64,
    owner: &str,
) -> Option<ServiceEventRow> {
    let pos = queue
        .iter()
        .position(|row| row.row_id == row_id && row.lease.claimed_by == owner)?;
    Some(queue.remove(pos))
}

pub fn service_key_counts(queue: &[ServiceEventRow]) -> Vec<ServiceKeyCount> {
    let mut counts: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for row in queue {
        let entry = counts.entry(row.key.as_str()).or_insert((0, 0));
        if row.lease.is_claimed() {
            entry.1 += 1;
        } else {
            entry.0 += 1;
        }
    }
    counts
        .into_iter()
        .map(|(key, (waiting, in_flight))| ServiceKeyCount {
            key: key.to_owned(),
            waiting,
            in_flight,
        })
        .collect()
}

pub const fn service_restart_backoff_secs(consecutive_failures: u32) -> u64 {
    match consecutive_failures {
        0 => 0,
        1 => SERVICE_BACKOFF_SECS[0],
        2 => SERVICE_BACKOFF_SECS[1],
        _ => SERVICE_BACKOFF_SECS[2],
    }
}

pub fn is_valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn is_step_branch_name(session_branch: &str, step_key: &str, branch: &str) -> bool {
    if session_branch.is_empty() || step_key.len() < 12 {
        return false;
    }
    let prefix = &step_key[..12];
    branch.len() == session_branch.len() + 1 + 12
        && branch.starts_with(session_branch)
        && branch.as_bytes().get(session_branch.len()) == Some(&b'-')
        && branch.ends_with(prefix)
}

struct BranchRetentionState {
    repo: String,
    commit: String,
    has_owned_step: bool,
    pinned_live: bool,
    latest_ended_ms: Option<i64>,
}

pub fn select_expired_step_branches(input: &StepBranchExpiryInput<'_>) -> Vec<ExpiredStepBranch> {
    let enabled: BTreeSet<(String, String)> = input
        .expiry_enabled_repos
        .iter()
        .map(|(room, repo)| (room.clone(), repo.to_ascii_lowercase()))
        .collect();
    let protected_sessions: BTreeSet<(String, String)> = input
        .session_branches
        .iter()
        .map(|(repo, branch)| (repo.to_ascii_lowercase(), branch.clone()))
        .collect();
    let protected_prs: BTreeSet<(String, String)> = input
        .open_pr_heads
        .iter()
        .map(|(repo, branch)| (repo.to_ascii_lowercase(), branch.clone()))
        .collect();
    let mut grouped: BTreeMap<(String, String, String), BranchRetentionState> = BTreeMap::new();
    for cand in input.candidates {
        if cand.unpublished || cand.branch.is_empty() {
            continue;
        }
        let repo_lower = cand.repo.to_ascii_lowercase();
        let entry = grouped
            .entry((cand.room_id.clone(), repo_lower, cand.branch.clone()))
            .or_insert_with(|| BranchRetentionState {
                repo: String::new(),
                commit: String::new(),
                has_owned_step: false,
                pinned_live: false,
                latest_ended_ms: None,
            });
        record_branch_retention(entry, cand);
        if candidate_eligible(cand, &enabled, &protected_sessions, &protected_prs) {
            entry.has_owned_step = true;
            entry.repo = cand.repo.clone();
            entry.commit = cand.commit.clone();
        }
    }
    let cutoff = input.now_ms - STEP_BRANCH_RETENTION_MS;
    grouped
        .into_iter()
        .filter_map(|((room_id, _, branch), state)| {
            let ended = state.latest_ended_ms?;
            if !state.has_owned_step || state.pinned_live || ended > cutoff {
                return None;
            }
            Some(ExpiredStepBranch {
                room_id,
                repo: state.repo,
                branch,
                commit: state.commit,
            })
        })
        .collect()
}

fn record_branch_retention(entry: &mut BranchRetentionState, cand: &StepBranchCandidate) {
    if cand.run_state == WorkflowState::Running {
        entry.pinned_live = true;
    } else if let Some(ended) = cand.run_ended_at_ms {
        entry.latest_ended_ms = Some(entry.latest_ended_ms.map_or(ended, |prev| prev.max(ended)));
    }
}

fn candidate_eligible(
    cand: &StepBranchCandidate,
    enabled: &BTreeSet<(String, String)>,
    protected_sessions: &BTreeSet<(String, String)>,
    protected_prs: &BTreeSet<(String, String)>,
) -> bool {
    if cand.step_kind != StepKind::Agent || cand.unpublished || !is_valid_oid(&cand.commit) {
        return false;
    }
    if !is_step_branch_name(&cand.session_branch, &cand.step_key, &cand.branch) {
        return false;
    }
    let repo_lower = cand.repo.to_ascii_lowercase();
    if !enabled.contains(&(cand.room_id.clone(), repo_lower.clone())) {
        return false;
    }
    let ref_key = (repo_lower, cand.branch.clone());
    !protected_sessions.contains(&ref_key) && !protected_prs.contains(&ref_key)
}

pub fn filter_deletable_remote_branches(
    expired: &[ExpiredStepBranch],
    remote_tips: &BTreeMap<String, String>,
    open_pr_refs: &BTreeMap<String, bool>,
) -> Vec<ExpiredStepBranch> {
    expired
        .iter()
        .filter(|step| {
            let full_ref = format!("refs/heads/{}", step.branch);
            is_valid_oid(&step.commit)
                && remote_tips.get(&full_ref) == Some(&step.commit)
                && open_pr_refs.get(&full_ref) == Some(&false)
        })
        .cloned()
        .collect()
}
