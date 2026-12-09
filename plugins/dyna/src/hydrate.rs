use std::fmt;
use std::future::Future;
use std::pin::Pin;

use dyna_room::repo::split_repo;
use dyna_room::types::SessionState;
use dyna_session_contracts::ComputeReady;
use nacho_contracts::accounts::{AccountCredentialReq, AccountCredentialRes};
use nacho_contracts::github::GithubStatusRes;
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::RoomsState;
use crate::host::{Host, HostError, call_json};
use crate::store;

pub const NS_PUSH_BINDING: &str = "dyna_rooms_push_binding";
pub const NS_PUSH_INFLIGHT: &str = "dyna_rooms_push_inflight";
const MAX_BRANCH_BYTES: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputeHydrateError {
    pub code: String,
    pub message: String,
}

impl ComputeHydrateError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl From<ComputeHydrateError> for HostError {
    fn from(err: ComputeHydrateError) -> Self {
        Self::new(err.code, err.message)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct HydrateComputeRepoReq {
    pub session_id: String,
    pub provider_id: String,
    pub service: String,
    pub owner: String,
    pub repo: String,
    pub repo_subpath: String,
    pub branch: String,
    pub base_commit: String,
    pub expected_tree_sha: String,
    pub expected_generation: String,
    pub expected_workspace_id: String,
    pub github_api_base: String,
    pub github_auth_scheme: String,
    pub github_token: String,
    pub git_user_name: Option<String>,
    pub git_user_email: Option<String>,
}

impl fmt::Debug for HydrateComputeRepoReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HydrateComputeRepoReq")
            .field("session_id", &self.session_id)
            .field("provider_id", &self.provider_id)
            .field("service", &self.service)
            .field("owner", &self.owner)
            .field("repo", &self.repo)
            .field("repo_subpath", &self.repo_subpath)
            .field("branch", &self.branch)
            .field("base_commit", &self.base_commit)
            .field("expected_tree_sha", &self.expected_tree_sha)
            .field("expected_generation", &self.expected_generation)
            .field("expected_workspace_id", &self.expected_workspace_id)
            .field("github_api_base", &self.github_api_base)
            .field("github_auth_scheme", &self.github_auth_scheme)
            .field("github_token", &"[REDACTED]")
            .field("git_user_name", &self.git_user_name)
            .field("git_user_email", &self.git_user_email)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputeHydrateStatus {
    Hydrated,
    AlreadyPresent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HydrateComputeRepoRes {
    pub status: ComputeHydrateStatus,
    pub generation: String,
    pub workspace_id: String,
    pub repo_subpath: String,
    pub branch: String,
    pub head_sha: String,
    pub tree_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeComputeRepoReq {
    pub session_id: String,
    pub provider_id: String,
    pub service: String,
    pub repo_subpath: String,
    pub expected_base_tree_sha: String,
    pub expected_generation: String,
    pub expected_workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ComputeCheckoutProbeState {
    Absent,
    PlainCheckout {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_sha: Option<String>,
        has_expected_tree: bool,
    },
    Unsupported {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeComputeRepoRes {
    pub generation: String,
    pub workspace_id: String,
    pub state: ComputeCheckoutProbeState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveComputeRepoReq {
    pub session_id: String,
    pub provider_id: String,
    pub service: String,
    pub repo_subpath: String,
    pub expected_generation: String,
    pub expected_workspace_id: String,
}

pub type RemoveFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), ComputeHydrateError>> + Send + 'a>>;

pub type HydrateFuture<'a> = Pin<
    Box<dyn Future<Output = Result<HydrateComputeRepoRes, ComputeHydrateError>> + Send + 'a>,
>;

pub type ProbeFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ProbeComputeRepoRes, ComputeHydrateError>> + Send + 'a>>;

pub trait ComputeHydrateTransfer: Send + Sync {
    fn hydrate_repo<'a>(&'a self, req: HydrateComputeRepoReq) -> HydrateFuture<'a>;
    fn probe_repo<'a>(&'a self, req: ProbeComputeRepoReq) -> ProbeFuture<'a>;
    fn remove_repo<'a>(&'a self, req: RemoveComputeRepoReq) -> RemoveFuture<'a>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CheckoutBindingState {
    Hydrating {
        planned_commit: String,
        planned_tree: String,
    },
    Ready {
        github_parent_sha: String,
        expected_base_tree_sha: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_head_sha: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutBinding {
    pub session_id: String,
    pub workspace_id: String,
    pub repo_subpath: String,
    pub repo: String,
    pub branch: String,
    #[serde(flatten)]
    pub state: CheckoutBindingState,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ReadBranchRes {
    pub exists: bool,
    pub branch: String,
    #[serde(default)]
    pub commit_sha: Option<String>,
    #[serde(default)]
    pub tree_sha: Option<String>,
    #[serde(default)]
    pub parents: Vec<String>,
}

struct PlannedRepo {
    owner: String,
    name: String,
    branch: String,
    commit_sha: String,
    tree_sha: String,
}

struct GithubArchiveAuth {
    api_base: String,
    scheme: String,
    token: String,
}

pub fn push_binding_key(session_id: &str, repo: &str) -> String {
    format!("{session_id}:{}", repo.to_ascii_lowercase())
}

pub(crate) fn checkout_gate_key(session_id: &str, repo: &str) -> String {
    format!("hydrate:{session_id}:{}", repo.to_ascii_lowercase())
}

pub(crate) fn is_valid_git_branch(raw: &str) -> bool {
    let invalid_char = |ch: char| {
        ch.is_control()
            || matches!(
                ch,
                ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '\x7f'
            )
    };
    !raw.is_empty()
        && raw.len() <= MAX_BRANCH_BYTES
        && raw.bytes().all(|b| (0x20..=0x7e).contains(&b))
        && raw.trim() == raw
        && raw != "HEAD"
        && raw != "@"
        && !raw.starts_with('/')
        && !raw.ends_with('/')
        && !raw.starts_with('.')
        && !raw.ends_with('.')
        && !raw.contains("..")
        && !raw.contains("//")
        && !raw.contains("@{")
        && !raw.chars().any(invalid_char)
        && !raw
            .split('/')
            .any(|seg| seg.is_empty() || seg.starts_with('.') || seg.ends_with(".lock"))
}

pub(crate) fn derive_target_branch(
    session_name: &str,
    session_id: &str,
    default_branch: &str,
) -> String {
    let candidate = session_name.trim();
    if is_valid_git_branch(candidate) && candidate != default_branch {
        return candidate.to_owned();
    }
    let fallback = format!("dyna/{session_id}");
    if fallback != default_branch && is_valid_git_branch(&fallback) {
        return fallback;
    }
    format!("dyna/{session_id}-work")
}

struct HydrateEnv<'a> {
    state: &'a RoomsState,
    transfer: &'a dyn ComputeHydrateTransfer,
    ready: &'a ComputeReady,
    room_id: &'a str,
}

struct HydrateExecution {
    binding: CheckoutBinding,
    plan: PlannedRepo,
    allow_already_present: bool,
}

pub(crate) async fn on_compute_ready<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ready: &ComputeReady,
) -> Result<(), HostError> {
    let Some(room_id) = store::get_session_room(host, &ready.session_id).await? else {
        return Ok(());
    };
    let Some(meta) = store::get_meta(host, &room_id).await? else {
        return Ok(());
    };
    if meta.repos.is_empty() {
        return Ok(());
    }
    let mut repos: Vec<String> = meta.repos.into_iter().map(|entry| entry.repo).collect();
    repos.sort_by_key(|repo| repo.to_ascii_lowercase());
    for repo in repos {
        hydrate_room_repo(state, host, ready, &room_id, &repo).await?;
    }
    Ok(())
}

pub(crate) async fn on_sessions_closed<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    closed: &[String],
) -> Vec<String> {
    let mut failed = Vec::new();
    for sid in closed {
        let mut sid_failed = !reconcile_closed_session_bindings(state, host, sid).await;
        if crate::push::sweep_session_branch_states(host, sid)
            .await
            .is_err()
        {
            sid_failed = true;
        }
        state.drop_gates_with_prefix(&format!("hydrate:{sid}:"));
        if sid_failed {
            failed.push(sid.clone());
        }
    }
    failed
}

async fn reconcile_closed_session_bindings<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    sid: &str,
) -> bool {
    let req = KvListReq {
        namespace: NS_PUSH_BINDING.to_owned(),
        prefix: format!("{sid}:"),
    };
    let Ok(list) = call_json::<_, _, KvListRes>(host, services::STORAGE, "kv_list", &req).await
    else {
        return false;
    };
    let mut all_ok = true;
    for entry in list.entries {
        let gate_key = format!("hydrate:{}", entry.key);
        let _guard = state.gate(&gate_key).hold_owned().await;
        match crate::push::reconcile_inflight_under_gate(state, host, &entry.key).await {
            Ok(crate::push::IntentSettlement::None) => {
                if store::del_kv(host, NS_PUSH_BINDING, &entry.key).await.is_err() {
                    all_ok = false;
                }
            }
            Ok(crate::push::IntentSettlement::Settled) => {}
            Err(_) => {
                all_ok = false;
            }
        }
    }
    all_ok
}

pub(crate) async fn write_binding_if_open<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, session_id): (&str, &str),
    key: &str,
    binding: &CheckoutBinding,
) -> Result<(), HostError> {
    let _room = state.gate(&store::room_key(room_id)).hold_owned().await;
    require_session_open(host, room_id, session_id).await?;
    store::put_kv(host, NS_PUSH_BINDING, key, binding).await
}

pub(crate) async fn session_is_open<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<bool, HostError> {
    let Some(tree) = store::get_stored_tree(host, room_id).await? else {
        return Ok(false);
    };
    Ok(tree
        .sessions
        .get(session_id)
        .is_some_and(|sess| sess.state != SessionState::Closed))
}

async fn require_session_open<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    if session_is_open(host, room_id, session_id).await? {
        return Ok(());
    }
    Err(HostError::new(
        "session_closed",
        format!("session '{session_id}' is closed"),
    ))
}

async fn hydrate_room_repo<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ready: &ComputeReady,
    room_id: &str,
    repo: &str,
) -> Result<(), HostError> {
    let gate_key = checkout_gate_key(&ready.session_id, repo);
    let guard = state.gate(&gate_key).hold_owned().await;
    if !session_is_open(host, room_id, &ready.session_id).await? {
        drop(guard);
        state.drop_gate(&gate_key);
        return Ok(());
    }
    let _guard = guard;
    if !room_authorizes_repo(host, room_id, repo).await? {
        return Ok(());
    }
    let key = push_binding_key(&ready.session_id, repo);
    let existing: Option<CheckoutBinding> = store::get_kv(host, NS_PUSH_BINDING, &key).await?;
    let transfer = hydrate_transfer(state)?;
    let env = HydrateEnv {
        state,
        transfer,
        ready,
        room_id,
    };
    match existing {
        Some(CheckoutBinding {
            workspace_id,
            state: CheckoutBindingState::Ready { .. },
            ..
        }) if workspace_id == ready.workspace_id => Ok(()),
        Some(binding) if matches!(binding.state, CheckoutBindingState::Ready { .. }) => {
            reconcile_ready_restore(&env, host, binding).await
        }
        Some(binding) => retry_hydrating(&env, host, binding).await,
        None => first_hydrate(&env, host, repo).await,
    }
}

async fn room_authorizes_repo<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    repo: &str,
) -> Result<bool, HostError> {
    let Some(meta) = store::get_meta(host, room_id).await? else {
        return Ok(false);
    };
    Ok(meta
        .repos
        .iter()
        .any(|entry| entry.repo.eq_ignore_ascii_case(repo)))
}

async fn require_room_authorizes_repo<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    repo: &str,
) -> Result<(), HostError> {
    if room_authorizes_repo(host, room_id, repo).await? {
        return Ok(());
    }
    Err(HostError::new(
        "repo_not_authorized",
        format!("repository {repo} is no longer authorized for room {room_id}"),
    ))
}

async fn require_authorized_or_clear_unconfirmed<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    repo: &str,
    binding_key: &str,
) -> Result<(), HostError> {
    if room_authorizes_repo(host, room_id, repo).await? {
        return Ok(());
    }
    store::del_kv(host, NS_PUSH_BINDING, binding_key).await?;
    Err(HostError::new(
        "repo_not_authorized",
        format!("repository {repo} is no longer authorized for room {room_id}"),
    ))
}

async fn load_session_name<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<String, HostError> {
    let stored = store::get_stored_tree(host, room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", "room tree not found"))?;
    stored
        .sessions
        .get(session_id)
        .map(|session| session.name.clone())
        .ok_or_else(|| HostError::new("not_found", "session not found"))
}

async fn reconcile_ready_restore<H: Host + ?Sized>(
    env: &HydrateEnv<'_>,
    host: &H,
    mut binding: CheckoutBinding,
) -> Result<(), HostError> {
    let expected_base_tree_sha = match &binding.state {
        CheckoutBindingState::Ready {
            expected_base_tree_sha,
            ..
        } => expected_base_tree_sha.clone(),
        CheckoutBindingState::Hydrating { .. } => {
            return Err(HostError::new(
                "invalid_binding_state",
                "expected ready checkout binding",
            ));
        }
    };
    let probe = probe_checked(
        env.transfer,
        env.ready,
        &binding.repo_subpath,
        &expected_base_tree_sha,
    )
    .await?;
    match probe.state {
        ComputeCheckoutProbeState::PlainCheckout {
            has_expected_tree: true,
            ..
        } => {
            require_room_authorizes_repo(host, env.room_id, &binding.repo).await?;
            binding.workspace_id = env.ready.workspace_id.clone();
            let key = push_binding_key(&env.ready.session_id, &binding.repo);
            write_binding_if_open(
                env.state,
                host,
                (env.room_id, &env.ready.session_id),
                &key,
                &binding,
            )
            .await
        }
        ComputeCheckoutProbeState::Absent => {
            let key = push_binding_key(&env.ready.session_id, &binding.repo);
            crate::push::reconcile_inflight_under_gate(env.state, host, &key).await?;
            crate::push::clear_branch_states(host, &format!("{key}:")).await?;
            require_room_authorizes_repo(host, env.room_id, &binding.repo).await?;
            first_hydrate(env, host, &binding.repo).await
        }
        ComputeCheckoutProbeState::PlainCheckout {
            has_expected_tree: false,
            ..
        } => Err(HostError::new(
            "checkout_conflict",
            format!(
                "existing checkout at {} does not contain expected base tree",
                binding.repo_subpath
            ),
        )),
        ComputeCheckoutProbeState::Unsupported { reason } => Err(HostError::new(
            "checkout_conflict",
            format!("cannot adopt {}: {reason}", binding.repo_subpath),
        )),
    }
}

enum HydratingWorkspaceAction {
    ReusePlan { allow_already_present: bool },
    RehydrateFresh,
}

async fn retry_hydrating<H: Host + ?Sized>(
    env: &HydrateEnv<'_>,
    host: &H,
    mut binding: CheckoutBinding,
) -> Result<(), HostError> {
    let (planned_commit, planned_tree) = match &binding.state {
        CheckoutBindingState::Hydrating {
            planned_commit,
            planned_tree,
        } => (planned_commit.clone(), planned_tree.clone()),
        CheckoutBindingState::Ready { .. } => return Ok(()),
    };
    let allow_already_present = if binding.workspace_id != env.ready.workspace_id {
        match reconcile_hydrating_workspace_change(env, host, &mut binding, &planned_tree).await? {
            HydratingWorkspaceAction::ReusePlan {
                allow_already_present,
            } => allow_already_present,
            HydratingWorkspaceAction::RehydrateFresh => {
                return first_hydrate(env, host, &binding.repo).await;
            }
        }
    } else {
        true
    };
    let (owner, name) = parse_repo_owner_name(&binding.repo)?;
    let plan = PlannedRepo {
        owner,
        name,
        branch: binding.branch.clone(),
        commit_sha: planned_commit,
        tree_sha: planned_tree,
    };
    let exec = HydrateExecution {
        binding,
        plan,
        allow_already_present,
    };
    execute_hydrate_and_finalize(env, host, exec).await
}

async fn reconcile_hydrating_workspace_change<H: Host + ?Sized>(
    env: &HydrateEnv<'_>,
    host: &H,
    binding: &mut CheckoutBinding,
    planned_tree: &str,
) -> Result<HydratingWorkspaceAction, HostError> {
    let key = push_binding_key(&env.ready.session_id, &binding.repo);
    let probe = probe_checked(env.transfer, env.ready, &binding.repo_subpath, planned_tree).await?;
    match probe.state {
        ComputeCheckoutProbeState::PlainCheckout {
            has_expected_tree: true,
            head_sha: Some(_),
        } => {
            binding.workspace_id = env.ready.workspace_id.clone();
            write_binding_if_open(
                env.state,
                host,
                (env.room_id, &env.ready.session_id),
                &key,
                binding,
            )
            .await?;
            Ok(HydratingWorkspaceAction::ReusePlan {
                allow_already_present: true,
            })
        }
        ComputeCheckoutProbeState::Absent => {
            crate::push::reconcile_inflight_under_gate(env.state, host, &key).await?;
            crate::push::clear_branch_states(host, &format!("{key}:")).await?;
            require_room_authorizes_repo(host, env.room_id, &binding.repo).await?;
            Ok(HydratingWorkspaceAction::RehydrateFresh)
        }
        ComputeCheckoutProbeState::PlainCheckout {
            has_expected_tree: true,
            head_sha: None,
        } => Err(HostError::new(
            "checkout_conflict",
            format!(
                "existing checkout at {} has an unresolvable HEAD",
                binding.repo_subpath
            ),
        )),
        ComputeCheckoutProbeState::PlainCheckout {
            has_expected_tree: false,
            ..
        } => Err(HostError::new(
            "checkout_conflict",
            format!(
                "existing checkout at {} does not match planned base tree",
                binding.repo_subpath
            ),
        )),
        ComputeCheckoutProbeState::Unsupported { reason } => Err(HostError::new(
            "checkout_conflict",
            format!("cannot hydrate {}: {reason}", binding.repo_subpath),
        )),
    }
}

async fn first_hydrate<H: Host + ?Sized>(
    env: &HydrateEnv<'_>,
    host: &H,
    repo: &str,
) -> Result<(), HostError> {
    let session_name = load_session_name(host, env.room_id, &env.ready.session_id).await?;
    let plan = resolve_planned_repo(host, env.ready, &session_name, repo).await?;
    let probe = probe_checked(env.transfer, env.ready, repo, &plan.tree_sha).await?;
    match probe.state {
        ComputeCheckoutProbeState::Absent => {}
        ComputeCheckoutProbeState::PlainCheckout { .. } => {
            return Err(HostError::new(
                "checkout_conflict",
                format!("unrecognized checkout already exists at {repo}"),
            ));
        }
        ComputeCheckoutProbeState::Unsupported { reason } => {
            return Err(HostError::new(
                "checkout_conflict",
                format!("cannot hydrate {repo}: {reason}"),
            ));
        }
    }
    let key = push_binding_key(&env.ready.session_id, repo);
    require_room_authorizes_repo(host, env.room_id, repo).await?;
    let binding = CheckoutBinding {
        session_id: env.ready.session_id.clone(),
        workspace_id: env.ready.workspace_id.clone(),
        repo_subpath: repo.to_owned(),
        repo: repo.to_owned(),
        branch: plan.branch.clone(),
        state: CheckoutBindingState::Hydrating {
            planned_commit: plan.commit_sha.clone(),
            planned_tree: plan.tree_sha.clone(),
        },
    };
    write_binding_if_open(
        env.state,
        host,
        (env.room_id, &env.ready.session_id),
        &key,
        &binding,
    )
    .await?;
    let exec = HydrateExecution {
        binding,
        plan,
        allow_already_present: false,
    };
    execute_hydrate_and_finalize(env, host, exec).await
}

async fn execute_hydrate_and_finalize<H: Host + ?Sized>(
    env: &HydrateEnv<'_>,
    host: &H,
    exec: HydrateExecution,
) -> Result<(), HostError> {
    let HydrateExecution {
        mut binding,
        plan,
        allow_already_present,
    } = exec;
    let key = push_binding_key(&env.ready.session_id, &binding.repo);
    let auth = fetch_github_archive_auth(host).await?;
    require_authorized_or_clear_unconfirmed(host, env.room_id, &binding.repo, &key).await?;
    let req = HydrateComputeRepoReq {
        session_id: env.ready.session_id.clone(),
        provider_id: env.ready.provider_id.clone(),
        service: env.ready.service.clone(),
        owner: plan.owner,
        repo: plan.name,
        repo_subpath: binding.repo_subpath.clone(),
        branch: plan.branch,
        base_commit: plan.commit_sha.clone(),
        expected_tree_sha: plan.tree_sha.clone(),
        expected_generation: env.ready.generation.clone(),
        expected_workspace_id: env.ready.workspace_id.clone(),
        github_api_base: auth.api_base,
        github_auth_scheme: auth.scheme,
        github_token: auth.token,
        git_user_name: None,
        git_user_email: None,
    };
    let res = env.transfer.hydrate_repo(req).await?;
    if !allow_already_present && res.status == ComputeHydrateStatus::AlreadyPresent {
        store::del_kv(host, NS_PUSH_BINDING, &key).await?;
        return Err(HostError::new(
            "checkout_conflict",
            "unexpected pre-existing checkout during fresh hydration",
        ));
    }
    verify_hydrate_receipt(&res, env.ready, &binding, &plan.tree_sha)?;
    require_authorized_or_clear_unconfirmed(host, env.room_id, &binding.repo, &key).await?;
    binding.state = CheckoutBindingState::Ready {
        github_parent_sha: plan.commit_sha,
        expected_base_tree_sha: plan.tree_sha,
        last_head_sha: Some(res.head_sha),
    };
    write_binding_if_open(
        env.state,
        host,
        (env.room_id, &env.ready.session_id),
        &key,
        &binding,
    )
    .await
}

fn verify_hydrate_receipt(
    res: &HydrateComputeRepoRes,
    ready: &ComputeReady,
    binding: &CheckoutBinding,
    planned_tree: &str,
) -> Result<(), HostError> {
    if res.generation != ready.generation {
        return Err(HostError::new(
            "sandbox_generation_changed",
            "hydrate response generation did not match live container generation",
        ));
    }
    if res.workspace_id != ready.workspace_id {
        return Err(HostError::new(
            "workspace_mismatch",
            "hydrate response workspace_id did not match live workspace_id",
        ));
    }
    if res.repo_subpath != binding.repo_subpath {
        return Err(HostError::new(
            "hydrate_mismatch",
            "hydrate response repo_subpath did not match requested subpath",
        ));
    }
    if res.branch != binding.branch {
        return Err(HostError::new(
            "checkout_conflict",
            format!(
                "hydrate response branch `{}` did not match planned branch `{}`",
                res.branch, binding.branch
            ),
        ));
    }
    if res.status == ComputeHydrateStatus::Hydrated && res.tree_sha != planned_tree {
        return Err(HostError::new(
            "tree_mismatch",
            "hydrate response tree_sha did not match planned GitHub tree",
        ));
    }
    Ok(())
}

async fn probe_checked(
    transfer: &dyn ComputeHydrateTransfer,
    ready: &ComputeReady,
    repo_subpath: &str,
    expected_base_tree_sha: &str,
) -> Result<ProbeComputeRepoRes, HostError> {
    let res = transfer
        .probe_repo(ProbeComputeRepoReq {
            session_id: ready.session_id.clone(),
            provider_id: ready.provider_id.clone(),
            service: ready.service.clone(),
            repo_subpath: repo_subpath.to_owned(),
            expected_base_tree_sha: expected_base_tree_sha.to_owned(),
            expected_generation: ready.generation.clone(),
            expected_workspace_id: ready.workspace_id.clone(),
        })
        .await?;
    if res.generation != ready.generation {
        return Err(HostError::new(
            "sandbox_generation_changed",
            "probe response generation did not match live container generation",
        ));
    }
    if res.workspace_id != ready.workspace_id {
        return Err(HostError::new(
            "workspace_mismatch",
            "probe response workspace_id did not match live workspace_id",
        ));
    }
    Ok(res)
}

async fn pick_hydrate_tip<H: Host + ?Sized>(
    host: &H,
    (session_id, repo): (&str, &str),
    (owner, name): (&str, &str),
    target_branch: &str,
    default_tip: ReadBranchRes,
) -> Result<ReadBranchRes, HostError> {
    if let Some(last_branch) = crate::push::last_pushed_branch(host, session_id, repo).await?
        && last_branch != target_branch
    {
        let last_tip = read_branch(host, owner, name, Some(&last_branch)).await?;
        if last_tip.exists {
            return Ok(last_tip);
        }
    }
    let target_tip = read_branch(host, owner, name, Some(target_branch)).await?;
    Ok(if target_tip.exists {
        target_tip
    } else {
        default_tip
    })
}

async fn resolve_planned_repo<H: Host + ?Sized>(
    host: &H,
    ready: &ComputeReady,
    session_name: &str,
    repo: &str,
) -> Result<PlannedRepo, HostError> {
    let (owner, name) = parse_repo_owner_name(repo)?;
    let default_tip = read_branch(host, &owner, &name, None).await?;
    if !default_tip.exists {
        return Err(HostError::new(
            "missing_default_branch",
            format!("default branch {} does not exist in {repo}", default_tip.branch),
        ));
    }
    let target_branch = derive_target_branch(session_name, &ready.session_id, &default_tip.branch);
    let chosen = pick_hydrate_tip(
        host,
        (&ready.session_id, repo),
        (&owner, &name),
        &target_branch,
        default_tip,
    )
    .await?;
    let (Some(commit_sha), Some(tree_sha)) = (chosen.commit_sha, chosen.tree_sha) else {
        return Err(HostError::new(
            "missing_branch_tip",
            format!("branch {} in {repo} did not return commit and tree SHAs", chosen.branch),
        ));
    };
    Ok(PlannedRepo {
        owner,
        name,
        branch: target_branch,
        commit_sha,
        tree_sha,
    })
}

pub(crate) async fn read_branch<H: Host + ?Sized>(
    host: &H,
    owner: &str,
    repo: &str,
    branch: Option<&str>,
) -> Result<ReadBranchRes, HostError> {
    let req = match branch {
        Some(branch) => json!({ "owner": owner, "repo": repo, "branch": branch }),
        None => json!({ "owner": owner, "repo": repo }),
    };
    call_json(host, services::GITHUB, "read_branch", &req).await
}

async fn fetch_github_archive_auth<H: Host + ?Sized>(
    host: &H,
) -> Result<GithubArchiveAuth, HostError> {
    let status: GithubStatusRes = call_json(host, services::GITHUB, "status", &json!({})).await?;
    if !status.connected {
        return Err(HostError::new(
            "github_unconfigured",
            "GitHub is not connected",
        ));
    }
    let api_base = status.api_base.trim().trim_end_matches('/').to_owned();
    let api_host = extract_url_host(&api_base).ok_or_else(|| {
        HostError::new("invalid_github_api_base", "GitHub api_base has no valid host")
    })?;
    let cred: AccountCredentialRes = call_json(
        host,
        services::GITHUB,
        "get_credential",
        &AccountCredentialReq {
            host: api_host,
            scopes: Vec::new(),
        },
    )
    .await?;
    let token = cred.token.trim().to_owned();
    if token.is_empty() {
        return Err(HostError::new(
            "github_unconfigured",
            "GitHub credential token is empty",
        ));
    }
    let scheme = if cred.scheme.trim().is_empty() {
        "Bearer".to_owned()
    } else {
        cred.scheme.trim().to_owned()
    };
    Ok(GithubArchiveAuth {
        api_base,
        scheme,
        token,
    })
}

fn parse_repo_owner_name(repo: &str) -> Result<(String, String), HostError> {
    let (owner, name) = split_repo(repo)
        .ok_or_else(|| HostError::new("invalid_repo", format!("invalid repository `{repo}`")))?;
    Ok((owner.to_owned(), name.to_owned()))
}

fn extract_url_host(url: &str) -> Option<String> {
    let without_scheme = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))?;
    let authority = without_scheme.split('/').next()?;
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() { None } else { Some(host) }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckoutToolReq {
    pub repo: String,
    pub branch: String,
}

async fn authorize_checkout<'a, H: Host + ?Sized>(
    state: &'a RoomsState,
    host: &H,
    (room_id, session_id): (&str, &str),
    req: &CheckoutToolReq,
) -> Result<(CheckoutBinding, crate::push_store::LiveComputeSession<'a>), HostError> {
    let key = push_binding_key(session_id, &req.repo);
    let Some(binding) = store::get_kv::<_, CheckoutBinding>(host, NS_PUSH_BINDING, &key).await?
    else {
        return Err(HostError::new(
            "checkout_unbound",
            format!("no host checkout binding for '{}' in this session", req.repo),
        ));
    };
    if !crate::push_store::caller_may_push_branch(
        host,
        (room_id, session_id),
        &binding.branch,
        (&req.repo, &req.branch),
    )
    .await?
    {
        return Err(HostError::new(
            "branch_not_allowed",
            format!("branch '{}' is not allowed for this session", req.branch),
        ));
    }
    if crate::push_store::has_any_inflight(host, session_id, &req.repo).await? {
        return Err(HostError::new(
            "published_unreconciled",
            "an earlier push intent is still unsettled",
        ));
    }
    let live = crate::push::resolve_live_compute(state, host, session_id).await?;
    if binding.workspace_id != live.workspace_id {
        return Err(HostError::new(
            "checkout_unbound",
            "host checkout binding did not match the live workspace",
        ));
    }
    if let CheckoutBindingState::Ready {
        expected_base_tree_sha,
        last_head_sha,
        ..
    } = &binding.state
    {
        let exported = crate::push::export_changes(
            &live,
            session_id,
            &binding.repo_subpath,
            expected_base_tree_sha,
            last_head_sha.as_deref(),
        )
        .await?;
        if !exported.entries.is_empty() {
            return Err(HostError::new(
                "workspace_dirty",
                "push or discard workspace changes before checking out another branch",
            ));
        }
    }
    Ok((binding, live))
}

fn ready_from_live(session_id: &str, live: &crate::push_store::LiveComputeSession<'_>) -> ComputeReady {
    ComputeReady {
        session_id: session_id.to_owned(),
        provider_id: live.provider_id.clone(),
        service: live.service.clone(),
        generation: live.generation.clone(),
        workspace_id: live.workspace_id.clone(),
    }
}

fn hydrate_transfer(state: &RoomsState) -> Result<&dyn ComputeHydrateTransfer, HostError> {
    state.compute_hydrate.as_deref().ok_or_else(|| {
        HostError::new(
            "compute_unavailable",
            "workspace repository hydration is not configured on this host",
        )
    })
}

async fn read_checkout_target<H: Host + ?Sized>(
    host: &H,
    binding: &CheckoutBinding,
    branch: &str,
) -> Result<PlannedRepo, HostError> {
    let (owner, name) = parse_repo_owner_name(&binding.repo)?;
    let tip = read_branch(host, &owner, &name, Some(branch)).await?;
    let (true, Some(commit_sha), Some(tree_sha)) = (tip.exists, tip.commit_sha, tip.tree_sha)
    else {
        return Err(HostError::new(
            "branch_not_found",
            format!("branch '{branch}' does not exist in {}", binding.repo),
        ));
    };
    Ok(PlannedRepo {
        owner,
        name,
        branch: binding.branch.clone(),
        commit_sha,
        tree_sha,
    })
}

pub(crate) async fn checkout_tool<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, session_id): (&str, &str),
    req: CheckoutToolReq,
) -> Result<serde_json::Value, HostError> {
    crate::push::validate_repo(&req.repo)?;
    crate::push::validate_branch(&req.branch)?;
    crate::push::require_room_repo(host, room_id, &req.repo).await?;
    let _hold = state
        .gate(&checkout_gate_key(session_id, &req.repo))
        .hold_owned()
        .await;
    if !session_is_open(host, room_id, session_id).await? {
        return Err(HostError::new("session_closed", "session is closed"));
    }
    let (binding, live) = authorize_checkout(state, host, (room_id, session_id), &req).await?;
    let plan = read_checkout_target(host, &binding, &req.branch).await?;
    let ready = ready_from_live(session_id, &live);
    let transfer = hydrate_transfer(state)?;
    let key = push_binding_key(session_id, &req.repo);
    let binding = CheckoutBinding {
        state: CheckoutBindingState::Hydrating {
            planned_commit: plan.commit_sha.clone(),
            planned_tree: plan.tree_sha.clone(),
        },
        ..binding
    };
    write_binding_if_open(state, host, (room_id, session_id), &key, &binding).await?;
    crate::push::clear_branch_states(host, &format!("{key}:")).await?;
    let remove = RemoveComputeRepoReq {
        session_id: session_id.to_owned(),
        provider_id: ready.provider_id.clone(),
        service: ready.service.clone(),
        repo_subpath: binding.repo_subpath.clone(),
        expected_generation: ready.generation.clone(),
        expected_workspace_id: ready.workspace_id.clone(),
    };
    transfer.remove_repo(remove).await?;
    let env = HydrateEnv {
        state,
        transfer,
        ready: &ready,
        room_id,
    };
    let (commit_sha, tree_sha) = (plan.commit_sha.clone(), plan.tree_sha.clone());
    let exec = HydrateExecution {
        binding,
        plan,
        allow_already_present: false,
    };
    execute_hydrate_and_finalize(&env, host, exec).await?;
    Ok(json!({
        "ok": true,
        "status": "checked_out",
        "repo": req.repo,
        "branch": req.branch,
        "commit_sha": commit_sha,
        "tree_sha": tree_sha,
    }))
}
